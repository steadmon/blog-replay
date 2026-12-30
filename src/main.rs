use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use atom_syndication::{Entry, Generator};
use chrono::Utc;
use clap::clap_app;
use sled::transaction::ConflictableTransactionError::Abort as SledTxAbort;
use sled::transaction::{
    ConflictableTransactionResult, TransactionError, Transactional, TransactionalTree,
};

mod blogger;
mod common;
mod substack;
mod wordpress;

use common::*;

static PROG_NAME: &str = env!("CARGO_PKG_NAME");
static VERSION: &str = env!("CARGO_PKG_VERSION");
static USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

fn do_scrape(
    url: &str,
    config: &Config,
    gen: &Generator,
    db_path: &Path,
    range: DateRange,
) -> Result<()> {
    let db = sled::open(db_path)?;
    let client = reqwest::blocking::ClientBuilder::new()
        .user_agent(USER_AGENT)
        .build()?;

    let blog = common::get_blog(config, &client, url)?;
    let mut feed_data = blog.feed_data();
    range.scope_feed(&mut feed_data);

    let meta_tree = db.open_tree("feed_metadata")?;
    if range.bounded() {
        let path = path_from_feed_data(config, &feed_data);
        if let Some(saved) = meta_tree.get(&feed_data.key)? {
            if path.try_exists()? && !db.contains_key(restart_key(&feed_data))? {
                anyhow::ensure!(path.is_file(), "Not a feed file: {}", path.display());
                println!("Replay already exists for {}", feed_data.key);
                return Ok(());
            }
            // The initial write may have failed after the scrape committed.
            let saved = bincode::deserialize(&saved)?;
            generate_feed(config, &saved, gen, &db)?;
            anyhow::ensure!(path.try_exists()?, "No queued entries for {}", saved.key);
            println!("Restored replay at {}.atom", saved.id);
            return Ok(());
        }
        anyhow::ensure!(
            !path.try_exists()?,
            "Feed already exists at {}",
            path.display()
        );
    }
    let entry_tree = db.open_tree(format!("entries_{}", feed_data.key))?;

    let trees = (&meta_tree, &entry_tree, &*db);
    let tx_result = trees.transaction(|(meta_tree, entry_tree, state)| {
        let mut matched = false;
        let blog = dyn_clone::clone_box(&*blog);
        let pb_iter = init_progress_bar(blog.size_hint().0.try_into().unwrap()).wrap_iter(blog);
        for entry in pb_iter {
            let entry = entry.map_err(SledTxAbort)?;
            if !range.includes(entry.published) {
                continue;
            }
            matched = true;
            store_entry(entry_tree, &entry)?;
        }
        if range.bounded() && !matched {
            return Ok(false);
        }
        let serialized_feed_data =
            bincode::serialize(&feed_data).map_err(|e| SledTxAbort(e.into()))?;
        meta_tree.insert(feed_data.key.as_str(), serialized_feed_data)?;
        // Start the generated feed over, so that we don't duplicate entries.
        state.insert(restart_key(&feed_data).as_str(), &[])?;
        Ok(true)
    });

    match tx_result {
        Ok(true) => {}
        Ok(false) => {
            println!("No entries published in the requested date range");
            return Ok(());
        }
        Err(TransactionError::Abort(e)) => return Err(e),
        Err(e) => return Err(anyhow!(e)),
    }

    // Generate this feed and tell us where it's located.
    generate_feed(config, &feed_data, gen, &db)?;
    println!("\nSUCCESS: replay located at {}.atom", feed_data.id);
    Ok(())
}

/// While this key is in the DB, the next feed we generate replaces any existing one.
fn restart_key(feed_data: &FeedData) -> String {
    format!("restart_{}", feed_data.key)
}

fn store_entry(
    entry_tree: &TransactionalTree,
    entry: &Entry,
) -> ConflictableTransactionResult<(), anyhow::Error> {
    let serialized_entry = bincode::serialize(entry).map_err(|e| SledTxAbort(e.into()))?;
    let timestamp = entry.published.unwrap_or(entry.updated).to_rfc3339();
    // Distinct posts can share a timestamp, so add the blog's own post ID. Leave out the rest of
    // the entry ID, since it changes with `feed_url_base`.
    let post_id = entry.id.rsplit('/').next().unwrap_or_default();
    entry_tree.insert(format!("{timestamp}/{post_id}").as_str(), serialized_entry)?;
    // Older versions used only the timestamp as the key. Don't queue the same post twice.
    entry_tree.remove(timestamp.as_str())?;
    Ok(())
}

fn generate_feed(
    config: &Config,
    feed_data: &FeedData,
    gen: &Generator,
    db: &sled::Db,
) -> Result<()> {
    let feed_path = path_from_feed_data(config, feed_data);
    let entry_tree = db.open_tree(format!("entries_{}", feed_data.key))?;
    if let Some((key, val)) = entry_tree.first()? {
        let restart = restart_key(feed_data);
        let mut feed = if db.contains_key(&restart)? {
            feed_from_metadata(gen, feed_data.clone())
        } else {
            read_or_create_feed(&feed_path, gen, feed_data)?
        };
        let mut entry: Entry = bincode::deserialize(&val)?;
        entry.set_updated(Utc::now());
        feed.entries.push(entry);
        if let Some(max_entries) = config.max_entries {
            let len = feed.entries.len();
            if len > max_entries {
                feed.entries.rotate_left(len - max_entries);
                feed.entries.truncate(max_entries);
            }
        }
        feed.set_updated(Utc::now());
        std::fs::create_dir_all(&config.feed_path)
            .with_context(|| format!("Failed to create feed directory {}", config.feed_path))?;
        // Write through existing links and preserve the target's permissions.
        let bytes = feed.write_to(Vec::new())?;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .open(&feed_path)
            .with_context(|| format!("Failed to open {}", feed_path.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("Failed to write {}", feed_path.display()))?;
        file.set_len(bytes.len() as u64)
            .with_context(|| format!("Failed to resize {}", feed_path.display()))?;
        db.remove(restart)?;
        entry_tree.remove(key)?;
    }

    Ok(())
}

fn do_generate(config: &Config, gen: &Generator, db_path: &Path) -> Result<()> {
    let db = sled::open(db_path)?;
    let meta_tree = db.open_tree("feed_metadata")?;
    for (_, meta) in meta_tree.iter().flatten() {
        let feed_data: FeedData = bincode::deserialize(&meta)?;
        generate_feed(config, &feed_data, gen, &db)?;
    }

    Ok(())
}

fn do_ls(db_path: &Path, long: bool, blogs: &HashSet<&str>) -> Result<()> {
    let db = sled::open(db_path)?;
    let meta_tree = db.open_tree("feed_metadata")?;
    for (key, meta) in meta_tree.iter().flatten() {
        let key = String::from_utf8(key.to_vec())?;
        if !blogs.is_empty() && !blogs.contains(key.as_str()) {
            continue;
        }
        let feed_data: FeedData = bincode::deserialize(&meta)?;
        let entry_tree = db.open_tree(format!("entries_{}", feed_data.key))?;
        if long {
            println!(
                "{} \"{}\" ({}): {} posts",
                feed_data.key,
                feed_data.title,
                feed_data.id,
                entry_tree.len()
            );
            for (_, val) in entry_tree.iter().flatten() {
                let entry: Entry = bincode::deserialize(&val)?;
                println!("   {}", entry.title.value);
            }
        } else {
            println!("{}: {} posts", feed_data.key, entry_tree.len());
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let matches = clap_app!((PROG_NAME) =>
        (version: VERSION)
        (author: "Joshua Steadmon <josh@steadmon.net>")
        (about: "Replays blog archives into an Atom feed")
        (@setting VersionlessSubcommands)
        (@subcommand scrape =>
            (about: "loads a blog's archive into the local DB for later replay")
            (@arg START: --("start-date") [DATE] +takes_value "Include entries published on or after YYYY-MM-DD (UTC)")
            (@arg END: --("end-date") [DATE] +takes_value "Include entries published on or before YYYY-MM-DD (UTC)")
            (@arg URL: +required "URL of the blog to scrape")
        )
        (@subcommand generate =>
            (about: "generates a feed for each blog in the local DB")
        )
        (@subcommand ls =>
            (about: "lists blog metadata from the local DB")
            (@arg LONG: -l --long "Also show cached post titles")
            (@arg BLOGS: ... "Limit to the given blog key(s)")
        )
    )
    .get_matches();

    let range = match matches.subcommand_matches("scrape") {
        Some(args) => DateRange::parse(args.value_of("START"), args.value_of("END"))?,
        None => DateRange::default(),
    };
    let config: Config = confy::load(PROG_NAME)?;
    let proj_dirs = directories::ProjectDirs::from("", "", PROG_NAME)
        .ok_or(anyhow!("Can't determine project dirs"))?;
    let db_path = proj_dirs.data_dir().join("sled_db");
    let generator = Generator {
        value: String::from(PROG_NAME),
        uri: None,
        version: Some(String::from(VERSION)),
    };

    match matches.subcommand() {
        ("scrape", Some(sub_match)) => {
            let url_arg = sub_match.value_of("URL");
            do_scrape(
                url_arg.ok_or(anyhow!("missing URL arg"))?,
                &config,
                &generator,
                &db_path,
                range,
            )
        }
        ("generate", Some(_)) => do_generate(&config, &generator, &db_path),
        ("ls", Some(sub_match)) => {
            let blogs = sub_match
                .values_of("BLOGS")
                .map_or_else(HashSet::new, |b| b.collect());
            do_ls(&db_path, sub_match.is_present("LONG"), &blogs)
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, timestamp: &str) -> Entry {
        Entry {
            id: id.into(),
            published: parse_datetime(timestamp),
            ..Entry::default()
        }
    }

    fn store(tree: &sled::Tree, entries: &[Entry]) {
        tree.transaction(|tree| entries.iter().try_for_each(|e| store_entry(tree, e)))
            .unwrap();
    }

    fn queued_ids(tree: &sled::Tree) -> Vec<String> {
        tree.iter()
            .values()
            .map(|val| bincode::deserialize::<Entry>(&val.unwrap()).unwrap().id)
            .collect()
    }

    #[test]
    fn posts_sharing_a_timestamp_are_all_kept() -> Result<()> {
        let db = sled::Config::new().temporary(true).open()?;
        store(
            &db,
            &[
                entry("blog/3", "2024-01-02T00:00:00Z"),
                entry("blog/1", "2024-01-01T00:00:00Z"),
                entry("blog/2", "2024-01-01T00:00:00Z"),
                entry("blog/4", "invalid"),
                entry("blog/5", "invalid"),
            ],
        );
        assert_eq!(
            queued_ids(&db),
            ["blog/4", "blog/5", "blog/1", "blog/2", "blog/3"]
        );
        Ok(())
    }

    #[test]
    fn rescrape_replaces_entries_with_old_keys() -> Result<()> {
        let db = sled::Config::new().temporary(true).open()?;
        let old = [
            entry("blog/1", "2024-01-01T00:00:00Z"),
            entry("blog/3", "2024-01-02T00:00:00Z"),
        ];
        for e in &old {
            let key = e.published.unwrap().to_rfc3339();
            db.insert(key.as_str(), bincode::serialize(e)?)?;
        }

        // Entries that the new scrape doesn't return stay queued, in order.
        let first = entry("blog/1", "2024-01-01T00:00:00Z");
        let second = entry("blog/2", "2024-01-01T00:00:00Z");
        store(&db, &[first, second]);
        assert_eq!(queued_ids(&db), ["blog/1", "blog/2", "blog/3"]);

        // Changing `feed_url_base` must not duplicate entries either.
        store(&db, &[entry("new/blog/1", "2024-01-01T00:00:00Z")]);
        assert_eq!(queued_ids(&db), ["new/blog/1", "blog/2", "blog/3"]);
        Ok(())
    }

    #[test]
    fn failed_feed_write_keeps_entry_for_retry() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("blog-replay-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let db = sled::Config::new().temporary(true).open()?;
        let config = Config {
            feed_path: dir.to_string_lossy().into_owned(),
            ..Config::default()
        };
        // Reading a missing feed succeeds, but writing requires its parent directory.
        let data = FeedData {
            key: "missing/blog".into(),
            id: "https://example.org/blog".into(),
            title: "Blog".into(),
            url: "https://example.org".into(),
        };
        let gen = Generator::default();
        let queue = db.open_tree("entries_missing/blog")?;
        store(&queue, &[entry("blog/1", "2024-01-01T00:00:00Z")]);
        assert!(generate_feed(&config, &data, &gen, &db).is_err());
        assert_eq!(queue.len(), 1);

        std::fs::create_dir(dir.join("missing"))?;
        generate_feed(&config, &data, &gen, &db)?;
        assert!(queue.is_empty());
        let feed = read_or_create_feed(path_from_feed_data(&config, &data), &gen, &data)?;
        assert_eq!(feed.entries.len(), 1);

        // A restart replaces the feed once, and later entries are added to the new one.
        store(
            &queue,
            &[
                entry("blog/1", "2024-01-01T00:00:00Z"),
                entry("blog/2", "2024-01-02T00:00:00Z"),
            ],
        );
        db.insert(restart_key(&data).as_str(), &[])?;
        for expected in [1, 2] {
            generate_feed(&config, &data, &gen, &db)?;
            let feed = read_or_create_feed(path_from_feed_data(&config, &data), &gen, &data)?;
            assert_eq!(feed.entries.len(), expected);
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}

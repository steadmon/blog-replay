use anyhow::Result;
use atom_syndication::Entry;
use chrono::{DateTime, FixedOffset, NaiveDate};
use dyn_clone::DynClone;
use reqwest::blocking::Client;

use super::atom::FeedData;
use super::config::Config;

#[derive(Clone, Copy, Default)]
pub struct DateRange {
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
}

impl DateRange {
    pub fn parse(start: Option<&str>, end: Option<&str>) -> Result<Self> {
        let parse = |s: &str| {
            s.parse::<NaiveDate>()
                .ok()
                .filter(|date| date.to_string() == s && s.len() == 10)
                .ok_or_else(|| anyhow::anyhow!("Invalid date {s}, expected YYYY-MM-DD"))
        };
        let start = start.map(parse).transpose()?;
        let end = end.map(parse).transpose()?;
        if matches!((start, end), (Some(a), Some(b)) if a > b) {
            anyhow::bail!("--start-date must be on or before --end-date");
        }
        Ok(Self { start, end })
    }

    pub fn bounded(self) -> bool {
        self.start.is_some() || self.end.is_some()
    }

    pub fn includes(self, published: Option<DateTime<FixedOffset>>) -> bool {
        let Some(time) = published else {
            return !self.bounded();
        };
        let day = time.naive_utc().date();
        self.start.is_none_or(|start| start <= day) && self.end.is_none_or(|end| day <= end)
    }

    pub fn scope_feed(self, feed: &mut FeedData) {
        if self.bounded() {
            let label = |date: Option<NaiveDate>| date.map(|d| d.to_string()).unwrap_or_default();
            let suffix = format!("@{}_{}", label(self.start), label(self.end));
            feed.key.push_str(&suffix);
            feed.id.push_str(&suffix);
        }
    }
}

pub trait Blog: DynClone + Iterator<Item = Result<Entry>> {
    fn feed_data(&self) -> FeedData;
}

pub fn get_blog<'a>(
    config: &'a Config,
    client: &'a Client,
    url: &str,
) -> Result<Box<dyn Blog + 'a>> {
    crate::blogger::get_blog(config, client, url)
        .or_else(|_| crate::wordpress::get_blog(config, client, url))
        .or_else(|_| crate::substack::get_blog(config, client, url))
        .or_else(|_| anyhow::bail!("Could not determine blog type"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::{parse_assuming_utc, parse_datetime};

    #[test]
    fn whole_utc_day() {
        let day = Some("2024-02-29");
        let range = DateRange::parse(day, day).unwrap();
        assert!(range.includes(parse_assuming_utc("2024-02-29T00:00:00")));
        assert!(range.includes(parse_datetime("2024-03-01T00:59:59.999+01:00")));
        assert!(!range.includes(parse_datetime("2024-02-29T00:59:59+01:00")));
        assert!(!range.includes(parse_datetime("2024-02-29T23:00:00-01:00")));
        assert!(!range.includes(None));
    }

    #[test]
    fn optional_bounds() {
        let day = Some("2024-02-29");
        let before = parse_datetime("2024-02-28T23:59:59Z");
        let after = parse_datetime("2024-03-01T00:00:00Z");
        let from = DateRange::parse(day, None).unwrap();
        let through = DateRange::parse(None, day).unwrap();
        assert!(from.includes(after) && !from.includes(before));
        assert!(through.includes(before) && !through.includes(after));
        let all = DateRange::parse(None, None).unwrap();
        assert!(all.includes(before) && all.includes(after) && all.includes(None));
    }

    #[test]
    fn invalid_ranges() {
        for date in ["2023-02-29", "2024-2-01", "2024-01-01T00:00:00Z", ""] {
            assert!(DateRange::parse(Some(date), None).is_err());
        }
        assert!(DateRange::parse(Some("2024-03-01"), Some("2024-02-29")).is_err());
    }
}

{
  description = "A utility to replay a blog's archive into an Atom feed";
  inputs = {
    rust-overlay.url = "github:oxalica/rust-overlay";
    flake-utils.url = "github:numtide/flake-utils";
    nixpkgs.follows = "rust-overlay/nixpkgs";
    naersk.url = "github:nix-community/naersk";
    naersk.inputs.nixpkgs.follows = "rust-overlay/nixpkgs";
  };

  outputs =
    inputs:
    with inputs;
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        code = pkgs.callPackage ./. { inherit pkgs naersk; };
      in
      rec {
        packages = {
          blog-replay = code.blog-replay;
          default = packages.blog-replay;
        };
        devShells.default = pkgs.mkShell {
          nativeBuildInputs = with pkgs; [
            rustc
            cargo
            pkg-config
          ];
          buildInputs = [ pkgs.openssl ];
        };
        formatter = pkgs.nixfmt-tree;
      }
    );
}

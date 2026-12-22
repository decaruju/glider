{
  description = "Parses one large JSON document on many threads";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { nixpkgs, rust-overlay, ... }:
    let
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
      forEachSystem =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );
    in
    {
      # The newest stable Rust that flake.lock knows of. To move to a newer
      # one: nix flake update rust-overlay
      devShells = forEachSystem (pkgs: {
        default = pkgs.mkShell {
          packages = [
            (pkgs.rust-bin.stable.latest.default.override {
              extensions = [
                "rust-analyzer"
                "rust-src"
              ];
              # On a Mac, Rosetta runs the x86 code:
              # ROSETTA_ADVERTISE_AVX=1 cargo test --target x86_64-apple-darwin
              targets = pkgs.lib.optional pkgs.stdenv.hostPlatform.isDarwin "x86_64-apple-darwin";
            })
            pkgs.python3
            pkgs.maturin
          ];
        };
      });
    };
}

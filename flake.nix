{
  description = "CodeCrafters \"Build your own Shell\" — Rust dev environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { self, nixpkgs, rust-overlay }:
    let
      # Systems we want to support a dev shell on.
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs supportedSystems (
          system:
          f (import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          })
        );
    in
    {
      devShells = forAllSystems (
        pkgs:
        let
          # Toolchain version + components come from rust-toolchain.toml, the
          # single source of truth (also honored by rustup outside of nix).
          rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        in
        {
          default = pkgs.mkShell {
            packages = [
              rust
              pkgs.gcc # provides the `cc` linker cargo needs
              pkgs.codecrafters-cli # `codecrafters test` / `submit` (runs server-side, no local Docker)
            ];

            env.RUST_BACKTRACE = "1";

            shellHook = ''
              echo "Rust dev shell — $(rustc --version)"
            '';
          };
        }
      );
    };
}

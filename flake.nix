{
  description = "miapd — DHCPv6 prefix delegation daemon for Arista EOS";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    # Reads rust-toolchain.toml, so the shell gets exactly the pinned channel
    # and components — one pin for Nix and rustup users alike.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" "x86_64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system:
        f (import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        }));
    in
    {
      # Covers the README's local-development recipes (just build / test /
      # clippy / fmt-check / deny). These build miapd-eos-sys as a stub, so
      # no C++ toolchain or EOS SDK is involved. `just package-swix` still
      # needs podman and the SDK build container (crates/miapd-eos-sys/README.md).
      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [
            (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
            pkgs.just
            pkgs.cargo-deny
          ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt-rfc-style);
    };
}

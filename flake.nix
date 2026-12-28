{ 
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";

    crane.url = "github:ipetkov/crane";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay, flake-utils, crane, ... }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };
        cargoToml = "${self}/Cargo.toml";
        cargoTomlConfig = builtins.fromTOML (builtins.readFile cargoToml);
        # Toolchain CI builds with, parsed from the `env.toolchain` entry in
        # .github/workflows/rust.yml so Nix and CI can never drift apart
        # (e.g. `nightly-2026-03-06` -> rust-bin.nightly."2026-03-06").
        rustToolchain =
          let
            workflow = builtins.readFile "${self}/.github/workflows/rust.yml";
            lines = builtins.filter builtins.isString (builtins.split "\n" workflow);
            # first `toolchain: <channel>` line of the workflow env block
            channel =
              let
                matches = builtins.filter (line: builtins.match "[ ]*toolchain:[ ]*[^ ]+.*" line != null) lines;
              in
              if matches == [] then
                builtins.throw "no `toolchain:` entry in the env block of .github/workflows/rust.yml"
              else
                builtins.head (builtins.match "[ ]*toolchain:[ ]*([^ ]+).*" (builtins.head matches));
            # rustup toolchain name `<channel>-<version>`, e.g. nightly-2026-03-06
            parts = builtins.match "([a-zA-Z]+)-(.+)" channel;
          in
          if parts == null then
            builtins.throw "unexpected toolchain `${channel}` in .github/workflows/rust.yml (expected `<channel>-<version>`, e.g. nightly-2026-03-06)"
          else
            pkgs.rust-bin.${builtins.head parts}.${builtins.elemAt parts 1};
        nativeBuildInputs = with pkgs; [ 
          # free, grep, printf, awk are assuemed installed
          pkg-config
          playerctl
          pulseaudio # pactl
          wayland
          wireplumber # wpctl
          dbus # bluetooth
        ];
      in
      {
        devShells = {
          default = pkgs.mkShell (rec {
            buildInputs = with pkgs; [ 
              libudev-zero
              libxkbcommon
              openssl
              pkg-config
              rustToolchain.minimal
              rustToolchain.clippy
              rustToolchain.rustfmt
              wayland
              dbus
            ];
            inherit nativeBuildInputs;
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath buildInputs;
          });
        };
        packages = let
          buildInputs = with pkgs; [ 
              libudev-zero
              libxkbcommon
              openssl
              pkg-config
              wayland
              dbus
          ];
          craneLib = (crane.mkLib pkgs).overrideToolchain (p: rustToolchain.default);
          doCheck = false;
          src = self;
          version = cargoTomlConfig.package.version;
          warpped-bar-rs = pkgs.writeShellScriptBin "wrapped-bar-rs" ''
            export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath buildInputs}"
            exec ${bar-rs}/bin/bar-rs "$@"
          '';
          bar-rs = craneLib.buildPackage {
            inherit buildInputs cargoToml doCheck nativeBuildInputs src version;
            cargoArtifacts = craneLib.buildDepsOnly {
              inherit buildInputs src;
            };
            pname = "${cargoTomlConfig.package.name}";
          };
        in
        {
          default = warpped-bar-rs;
        };
      }
    );
}

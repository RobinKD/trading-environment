{
  description = "Trading Environment: Rust desktop trading workstation (egui + Interactive Brokers TWS)";

  inputs = {
    # Stable NixOS release branch: system libraries (X11, Wayland, GL), dev tools.
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    # Exact Rust toolchain from the official binary releases, selected by rust-toolchain.toml.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      inherit (nixpkgs) lib;

      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];

      forAllSystems =
        f:
        lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );

      # The same toolchain rustup users get (channel + components from rust-toolchain.toml).
      toolchainFor = pkgs: pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

      # Libraries eframe/winit/glow load at run time with dlopen (not linked), so they have to be
      # findable through LD_LIBRARY_PATH (dev shell) or the binary's RUNPATH (package).
      runtimeLibsFor =
        pkgs: with pkgs; [
          libGL
          libxkbcommon
          wayland
          libx11
          libxcursor
          libxrandr
          libxi
        ];

      # Only the files cargo needs, so editing README.md or flake.nix does not rebuild the package.
      src = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
          ./clippy.toml
          ./crates
        ];
      };
    in
    {
      devShells = forAllSystems (
        pkgs:
        let
          runtimeLibs = runtimeLibsFor pkgs;
        in
        {
          default = pkgs.mkShell {
            packages = [
              (toolchainFor pkgs)
              pkgs.pkg-config
              pkgs.cargo-audit
              pkgs.xvfb-run # headless smoke tests: xvfb-run -a cargo run -p tenv-app -- --mock
              pkgs.sqlite # sqlite3 CLI for inspecting the local database (rusqlite is bundled)
              pkgs.nixfmt
            ];
            buildInputs = runtimeLibs;
            LD_LIBRARY_PATH = lib.makeLibraryPath runtimeLibs;
          };
        }
      );

      packages = forAllSystems (
        pkgs:
        let
          toolchain = toolchainFor pkgs;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };
          runtimeLibs = runtimeLibsFor pkgs;
          trading-environment = rustPlatform.buildRustPackage {
            pname = "trading-environment";
            version = (lib.importTOML ./Cargo.toml).workspace.package.version;
            inherit src;
            cargoLock.lockFile = ./Cargo.lock;

            cargoBuildFlags = [
              "-p"
              "tenv-app"
            ];
            # Run the whole workspace's test suite (needs neither TWS nor a display).
            cargoTestFlags = [ "--workspace" ];

            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = runtimeLibs;

            # Make the dlopen'd libraries (GL, xkbcommon, Wayland, X11) findable without a wrapper.
            postFixup = ''
              patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/trading-environment
            '';

            meta = {
              description = "Desktop trading workstation (charts, watchlists, journal) for Interactive Brokers TWS";
              mainProgram = "trading-environment";
              platforms = systems;
            };
          };
        in
        {
          inherit trading-environment;
          default = trading-environment;
        }
      );

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = lib.getExe self.packages.${pkgs.stdenv.hostPlatform.system}.default;
          meta.description = "Run the Trading Environment desktop app (add -- --mock for simulated data)";
        };
      });

      checks = forAllSystems (pkgs: {
        # Building the package also runs `cargo test --workspace` (checkPhase).
        package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}

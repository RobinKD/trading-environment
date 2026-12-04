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
      # findable through LD_LIBRARY_PATH (cargo runner in the dev shell) or the binary's RUNPATH
      # (package).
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

      # nixpkgs' libGL (libglvnd) finds OpenGL drivers through /run/opengl-driver, which only
      # NixOS provides. Elsewhere (Ubuntu, Fedora, Arch, ... with Nix installed) point it at Nix's
      # Mesa instead: hardware rendering on Intel/AMD and other Mesa drivers, llvmpipe software
      # rendering otherwise (e.g. proprietary NVIDIA, Xvfb). Skipped on NixOS and when the user has
      # already chosen drivers (nixGL or a manual __EGL_VENDOR_LIBRARY_FILENAMES).
      mesaFallbackFor = pkgs: ''
        if [ ! -e /run/opengl-driver ] && [ -z "''${__EGL_VENDOR_LIBRARY_FILENAMES-}" ]; then
          export __EGL_VENDOR_LIBRARY_FILENAMES=${pkgs.mesa}/share/glvnd/egl_vendor.d/50_mesa.json
          export LIBGL_DRIVERS_PATH=${pkgs.mesa}/lib/dri
          export LD_LIBRARY_PATH=${pkgs.mesa}/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}
        fi
      '';

      # Sets up the run-time environment for one program, then executes it: the libraries above on
      # LD_LIBRARY_PATH plus the Mesa fallback. The dev shell uses it as cargo's target runner, so
      # only the programs `cargo run` / `cargo test` start get Nix's libraries; the shell itself
      # exports none of this, and host programs started from it (an editor, the host's Xvfb or
      # ImageMagick, ...) keep loading the host's libraries and glibc. Existing LD_LIBRARY_PATH
      # entries (e.g. from nixGL) stay first, and the fallback is skipped when nixGL or the user
      # already chose drivers. On PATH as `tenv-run` for running a built binary directly:
      #   tenv-run ./target/release/trading-environment --mock
      runnerFor =
        pkgs:
        pkgs.writeShellScriptBin "tenv-run" ''
          if [ "$#" -eq 0 ]; then
            echo "usage: tenv-run PROGRAM [ARGS...]" >&2
            exit 64
          fi
          export LD_LIBRARY_PATH=''${LD_LIBRARY_PATH:+$LD_LIBRARY_PATH:}${lib.makeLibraryPath (runtimeLibsFor pkgs)}
          ${mesaFallbackFor pkgs}
          exec -- "$@"
        '';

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
          runner = runnerFor pkgs;
          # e.g. CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER
          runnerVar = "CARGO_TARGET_${
            lib.toUpper (builtins.replaceStrings [ "-" ] [ "_" ] pkgs.stdenv.hostPlatform.rust.rustcTarget)
          }_RUNNER";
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
              runner # tenv-run ./target/release/trading-environment --mock
            ];
            buildInputs = runtimeLibs;
            # No LD_LIBRARY_PATH / Mesa variables here (see runnerFor): cargo applies them per program.
            env.${runnerVar} = lib.getExe runner;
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

            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.makeWrapper
            ];
            buildInputs = runtimeLibs;

            # Make the dlopen'd libraries (GL, xkbcommon, Wayland, X11) findable through the
            # binary's RUNPATH, and wrap it so it also gets OpenGL drivers outside NixOS.
            postFixup = ''
              patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/trading-environment
              wrapProgram $out/bin/trading-environment --run ${lib.escapeShellArg (mesaFallbackFor pkgs)}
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

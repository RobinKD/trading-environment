# Trading Environment

A desktop trading workstation in Rust (egui + Interactive Brokers TWS). See `CLAUDE.md` for the
project plan and agreed decisions.

## Workspace

| Crate | Purpose |
|---|---|
| `crates/tenv-core` | Domain types (contracts, bars, timeframes, quotes, market-data type), exchange sessions, bar aggregation, the UI <-> backend `Command`/`Event` protocol, the `MarketDataBackend` trait and the ref-counted subscription registry |
| `crates/tenv-mock` | Deterministic fake market-data backend (random-walk history, live 5-second bars and quotes, delayed-data simulation); used by `--mock` and tests |
| `crates/tenv-indicators` | Pure, incremental indicators (SMA, EMA, VWAP, Bollinger Bands, RSI, MACD, ATR, Stochastic, Volume MA) |
| `crates/tenv-charts` | Chart widget drawn with egui's painter: candles / OHLC / line, volume pane, bar-index time axis in the exchange time zone, auto/manual price axis, crosshair, last-price line, extended-hours shading, pan/zoom, scroll-back |
| `crates/tenv-store` | Local SQLite database (`rusqlite`, bundled): watchlists, saved layouts, settings and the bar cache (the cache is used once the TWS backend arrives) |
| `crates/tenv-app` | The `trading-environment` binary: eframe + egui_dock layout of chart and watchlist panels, symbol linking, saved layouts, toolbar, status bar |

Indicators on charts and the TWS (`ibapi`) backend come in later increments.

## Development environment

The Rust toolchain is pinned in `rust-toolchain.toml` (currently 1.97.0 with rustfmt, clippy,
rust-src and rust-analyzer). rustup reads that file automatically, and the Nix flake builds its
toolchain from the same file, so both setups compile with the same compiler. To upgrade, change
`channel` there and re-run the checks below. The minimum supported Rust version
(`rust-version` in the workspace `Cargo.toml`) is 1.95, the floor of egui 0.38 and egui_dock
0.23; older compilers stop with a clear error.

### Nix (any Linux distribution, NixOS included)

`flake.nix` provides a development shell for `x86_64-linux` and `aarch64-linux` with the pinned
Rust toolchain, `pkg-config`, `cargo-audit`, `xvfb-run`, the `sqlite3` CLI and `nixfmt`. All
inputs are pinned in `flake.lock`.

```sh
nix develop          # needs flakes enabled: experimental-features = nix-command flakes
cargo run --release -p tenv-app -- --mock
```

The app loads its window libraries (libGL, libxkbcommon, Wayland, libX11/Xcursor/Xrandr/Xi) at
run time from Nix. The shell does **not** put them on `LD_LIBRARY_PATH` and sets no OpenGL
variables, so host programs started from it (editors, the host's Xvfb or ImageMagick, ...) keep
using the host's libraries; exporting Nix's libraries shell-wide made them fail with errors such
as `GLIBC_ABI_DT_X86_64_PLT not found`. Instead the shell sets
`CARGO_TARGET_<host triple>_RUNNER` to a small Nix-built wrapper, `tenv-run`: cargo starts every
program it runs (`cargo run`, `cargo test`, `cargo bench`) through it, and `tenv-run` adds the
libraries to `LD_LIBRARY_PATH` (after any entries already there, so nixGL's stay first), applies
the OpenGL fallback described below, and `exec`s the program.

A binary started directly from `target/` (`./target/release/trading-environment`) does not go
through cargo and fails to find those libraries (e.g. `libxkbcommon-x11.so could not be
loaded`). Use `cargo run`, `nix run`, or prefix the binary with the wrapper, which is on the
shell's `PATH`:

```sh
tenv-run ./target/release/trading-environment --mock
```

With [direnv](https://direnv.net/) (and ideally nix-direnv), run `direnv allow` once in the
repository; the shell then loads automatically when you `cd` into it (`.envrc` contains
`use flake`). `direnv allow` lets the repository run code in your shell on every `cd`: it
evaluates `flake.nix` and loads the environment it defines (and any `shellHook` it would
contain). direnv asks again only when `.envrc` itself
changes, not when `flake.nix` or `flake.lock` do, so review changes to those files after a
`git pull` before entering the directory (or use `direnv deny` / plain `nix develop` instead).

Other flake outputs:

| Command | What it does |
|---|---|
| `nix run . -- --mock` | Builds and runs the `trading-environment` binary (the library path is baked into the binary, so it also works outside the dev shell) |
| `nix build` | Builds the binary into `./result/bin/trading-environment`; the build runs `cargo test --workspace` |
| `nix flake check` | Evaluates the flake and builds the package (including the tests) |
| `nix fmt` | Formats the Nix files with nixfmt |
| `nix flake update` | Moves nixpkgs (NixOS 26.11 branch) and rust-overlay to their latest commits |

Headless smoke test (no display needed): `xvfb-run -a cargo run -p tenv-app -- --mock`.

OpenGL drivers: on NixOS the app uses the system driver (`/run/opengl-driver`, i.e.
`hardware.graphics.enable`). On other distributions Nix programs cannot use the host's driver, so
programs run through cargo / `tenv-run` in the dev shell and `nix run` fall back to Nix's Mesa
(hardware rendering on Intel/AMD, software rendering via llvmpipe otherwise, e.g. with the
proprietary NVIDIA driver). To use a different
driver, run the app through [nixGL](https://github.com/nix-community/nixGL) or set
`__EGL_VENDOR_LIBRARY_FILENAMES` yourself; the fallback then stays out of the way.

**NVIDIA with the proprietary driver on a non-NixOS distribution** (the owner's setup): from
the Nix shell (`cargo run`) or `nix run` the app renders on the CPU (llvmpipe), which gets slow
with many charts. For GPU rendering, either wrap the command with nixGL's NVIDIA wrapper (it needs `--impure` to
detect the installed driver version):

```sh
nix run --impure github:nix-community/nixGL#nixGLNvidia -- cargo run --release -p tenv-app -- --mock
```

(nixGL sets the driver variables before cargo starts; `tenv-run` then leaves them alone and only
appends the window libraries behind nixGL's `LD_LIBRARY_PATH` entries.)

or build and run outside Nix with rustup and the system packages (see the Debian/Ubuntu section),
which uses the host's NVIDIA driver directly.

Nix only changes how the app is built. The TWS side is unchanged: the API settings in `CLAUDE.md`
(socket clients enabled, port 7497 paper / 7496 live, 127.0.0.1 trusted) apply as before.

### Debian / Ubuntu without Nix

Install Rust with [rustup](https://rustup.rs/) (it picks up `rust-toolchain.toml`). The window
needs the X11/Wayland and OpenGL development libraries:

```sh
sudo apt install libxkbcommon-dev libwayland-dev libgl1-mesa-dev \
    libx11-dev libxcursor-dev libxrandr-dev libxi-dev
```

A minimal container that only runs the binary (e.g. under `xvfb-run`) needs the runtime
libraries `libxkbcommon-x11-0`, `libgl1`, `libegl1` and `libgl1-mesa-dri`.

## Building and testing

The same commands work in `nix develop` and with rustup:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Dates and times use [`jiff`](https://docs.rs/jiff). Exchange time zones are looked up by IANA
name in the system time-zone database (`/usr/share/zoneinfo`, package `tzdata` on Linux), so OS
updates of DST rules apply without a rebuild; a copy of the database compiled into the binary is
the fallback when the system one is missing or lacks a zone.

The tests need neither TWS nor a display: anything that would talk to TWS runs against
`tenv-mock`, with Tokio's paused clock so simulated market time passes instantly, and the chart
widget is exercised through headless egui frames.

## Running

The TWS backend is not wired up yet, so the app currently runs on simulated data only:

```sh
cargo run --release -p tenv-app -- --mock
```

Without `--mock` it prints a short notice and exits with status 2.

| Option | Meaning |
|---|---|
| `--mock` | Use the built-in mock market data (required for now) |
| `--chart SYMBOL[:TF[:TYPE]]` | Chart to open at start-up; repeatable. `TF` is `1m`..`4h`, `1D`, `1W`, `1M` (default `1D`), `TYPE` is `candles`, `ohlc` or `line`. Default: `AAPL:5m` and `SPY:1D` |
| `--seed N` | Mock: seed of the generated prices (same seed, same data) |
| `--speed X` | Mock: simulated seconds per real second |
| `--always-open` | Mock: every instrument trades around the clock (UI work on weekends) |
| `--data-dir DIR` | Directory of the database `tenv.db` (created if missing; must not be writable by other users). Default: `$XDG_DATA_HOME/trading-environment`, else `~/.local/share/trading-environment` |

Example: `cargo run --release -p tenv-app -- --mock --chart AAPL:5m --chart NQ:15m:line --chart ES:1h:ohlc`.

The mock knows US stocks/ETFs (AAPL, MSFT, SPY, QQQ, every symbol of the default watchlist, ...),
futures (ES, NQ, CL, GC as front month and continuous) and indices (SPX, NDX, VIX). NQ and NDX simulate a missing real-time
entitlement and show a **Delayed** badge.

### Using the charts

| Action | How |
|---|---|
| Change symbol | Type in the symbol field (autocomplete list), click a result or press Enter |
| Pan | Drag the chart; horizontal scroll |
| Zoom | Mouse wheel or pinch (around the cursor); drag the time axis |
| Price scale | Drag the price axis to scale (manual mode); double-click it for auto-fit |
| Reset view | Double-click the chart (latest bars, auto-fit, follow new bars) |
| Volume pane height | Drag the line between price and volume panes |
| Older history | Loaded automatically when you scroll near the oldest bar |
| Layout | Drag tabs to split or regroup; `+` in a tab bar or "+ New chart" opens a copy of the focused chart |

The status bar shows the connection state and market-data lines in use (IB's default limit is
100 concurrent lines). Chart bars and watchlist quotes both count; panels showing the same
symbol share a line.

### Watchlists

The first start creates the watchlist "Default" (market, tech, energy, healthcare, financials,
consumer staples, crypto-related stocks and continuous futures, in sections).

| Action | How |
|---|---|
| Open in a chart | Click a row (see symbol linking below) |
| Add a symbol | Type in "Add symbol" (autocomplete), click a result or press Enter |
| Remove a symbol or section | Right-click the row, "Remove"; or select it and press Delete. A dialog asks for confirmation (Enter confirms, Escape cancels) |
| Reorder | Right-click, "Move up" / "Move down" (manual order only) |
| Sort | Click a column header: ascending, descending, back to the list order. Sorted views hide the sections |
| Lists | Pick a list in the selector; the "..." menu creates, renames and deletes lists (after confirmation) and adds sections |
| More watchlists | "+ Watchlist" in the menu bar (several panels may show the same list) |

### Symbol linking

The coloured square at the left of each chart and watchlist toolbar is its link group (five
colours, or hollow for unlinked):

- Choosing a symbol in a chart (Enter or autocomplete) loads it into every other chart of the
  same colour; each keeps its own timeframe.
- Clicking a watchlist row loads the symbol into all charts of the watchlist's colour. An unlinked
  watchlist loads into the most recently focused chart (or opens a new daily chart).

The default layout links the watchlist and the AAPL 5m chart (red); SPY 1D is unlinked.

### Layouts

The "Layout" menu saves the arrangement of panels with each panel's symbol, timeframe, chart type,
link group, watchlist and sort order:

- "Save layout" saves the open layout under its name; "Save as" stores it under a new name.
- Click a saved layout to open it (also the open one, to revert to its saved state); "x" deletes
  one (not the open one).
- Anything that would lose data asks first in a dialog: deleting a layout, opening a layout while
  the current one has unsaved changes (the Layout menu shows "Unsaved changes"), and "Save as"
  onto the name of another saved layout. The confirm button and Enter respond half a second
  after the dialog opens; Enter takes the button shown in bold, Escape or a click outside
  cancels.
- Unsaved changes are changes to the arrangement and settings: panels, splits, tab order,
  timeframes, RTH, chart types, link colours, a watchlist panel's list and sort. Changing a
  chart's symbol (typing, linking, a watchlist click) is not one; the symbols are still saved.
- Opening a layout over unsaved changes offers "Save, then load" (the default: saves the open
  layout under its name first, and loads nothing if that fails), "Discard and load" and
  "Cancel". Re-opening the layout that is already open (to revert it) offers "Discard and
  reload" as the default instead. A session without a name (`--chart`) cannot "Save, then
  load"; use "Save as" first.
- The open layout is saved automatically on exit and reopened at the next start. The first start
  opens the built-in layout (watchlist, AAPL 5m, SPY 1D), saved as "Default".
- `--chart` arguments replace the saved layout for that session; such a session is not saved on
  exit unless you use "Save as".

### Data

Everything is stored in one SQLite file, `tenv.db`, in the data directory (see `--data-dir`); the
file is readable by your user only (mode 0600). If it cannot be opened, the app runs with an
in-memory database and says so in the status bar ("Storage: in memory only"); nothing is saved
then. With `--mock`, no market data is written to the bar cache.

Logging goes to stderr; set `RUST_LOG=debug` (or e.g. `RUST_LOG=tenv_app=debug`) for more.

# Trading Environment

A desktop trading workstation in Rust (egui + Interactive Brokers TWS). See `CLAUDE.md` for the
project plan and agreed decisions.

## Workspace

| Crate | Purpose |
|---|---|
| `crates/tenv-core` | Domain types (contracts, bars, timeframes, quotes, market-data type), exchange sessions, bar aggregation, the UI <-> backend `Command`/`Event` protocol, the `MarketDataBackend` trait and the ref-counted subscription registry |
| `crates/tenv-ib` | The TWS backend over the [`ibapi`](https://docs.rs/ibapi) crate (6.1): connection with auto-reconnect and server-version check, contract search and details, history, live bars and quotes with the real-time -> delayed fallback, line usage. Read-only: it has no code path for orders |
| `crates/tenv-mock` | Deterministic fake market-data backend (random-walk history, live 5-second bars and quotes, delayed-data simulation); used by `--mock` and tests |
| `crates/tenv-indicators` | Pure, incremental indicators (SMA, EMA, VWAP, Bollinger Bands, RSI, MACD, ATR, Stochastic, Volume MA) |
| `crates/tenv-charts` | Chart widget drawn with egui's painter: candles / OHLC / line, volume pane, bar-index time axis in the exchange time zone, auto/manual price axis, crosshair, last-price line, extended-hours shading, pan/zoom, scroll-back |
| `crates/tenv-store` | Local SQLite database (`rusqlite`, bundled): watchlists, saved layouts, settings and the bar cache (wired into TWS history requests in increment 4b) |
| `crates/tenv-app` | The `trading-environment` binary: eframe + egui_dock layout of chart and watchlist panels, symbol linking, saved layouts, toolbar, status bar |

Indicators on charts come in a later increment.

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

The tests need neither TWS nor a display: the app's flows run against `tenv-mock`, the TWS
backend's engine runs against a scripted fake TWS behind its `TwsApi` trait, both with Tokio's
paused clock so simulated time passes instantly, and the chart widget is exercised through
headless egui frames. One test connects the real `ibapi` client to a closed local port.

## Running

```sh
cargo run --release -p tenv-app              # TWS on 127.0.0.1:7497 (paper), client id 1
cargo run --release -p tenv-app -- --mock    # simulated market data, no TWS
```

| Option | Meaning |
|---|---|
| `--mock` | Use the built-in mock market data instead of TWS |
| `--host HOST` | TWS host for this session (default: the saved setting, else `127.0.0.1`) |
| `--port PORT` | TWS API port for this session: `7497` paper, `7496` live (default: the saved setting, else `7497`) |
| `--client-id N` | TWS API client id for this session (default: the saved setting, else `1`) |
| `--log-tws FILE` | Append a debug log of the TWS connection (`tenv_ib` and `ibapi`) to FILE, with account ids masked (`DU*****`); created readable by your user only |
| `--chart SYMBOL[:TF[:TYPE]]` | Chart to open at start-up; repeatable. `TF` is `1m`..`4h`, `1D`, `1W`, `1M` (default `1D`), `TYPE` is `candles`, `ohlc` or `line`. Default: `AAPL:5m` and `SPY:1D` |
| `--seed N` | Mock: seed of the generated prices (same seed, same data) |
| `--speed X` | Mock: simulated seconds per real second |
| `--always-open` | Mock: every instrument trades around the clock (UI work on weekends) |
| `--data-dir DIR` | Directory of the database `tenv.db` (created if missing; must not be writable by other users). Default: `$XDG_DATA_HOME/trading-environment`, else `~/.local/share/trading-environment` |

Example: `cargo run --release -p tenv-app -- --mock --chart AAPL:5m --chart NQ:15m:line --chart ES:1h:ohlc`.

`--host`, `--port`, `--client-id` and `--log-tws` cannot be combined with `--mock`.

The mock knows US stocks/ETFs (AAPL, MSFT, SPY, QQQ, every symbol of the default watchlist, ...),
futures (ES, NQ, CL, GC as front month and continuous) and indices (SPX, NDX, VIX). NQ and NDX simulate a missing real-time
entitlement and show a **Delayed** badge.

### Connecting to TWS

TWS setup (once): Global Configuration > API > Settings: enable "ActiveX and Socket Clients",
note the socket port (7497 paper / 7496 live), add 127.0.0.1 to "Trusted IPs". Enabling
"Read-Only API" there is recommended: the app only reads market data and contract information
and never places, modifies or cancels orders (a test scans the TWS backend's sources for order
APIs), but the setting makes TWS enforce it. TWS 10.30 or newer is required (API server
version 213+); older versions are refused with a message.

- The app connects at start (unless `--mock`) and keeps retrying while TWS is not reachable
  (1, 2, 3, 5, 8, ... up to every 30 seconds), also after TWS restarts or the connection drops.
  The status bar shows the state; the reason (TWS not running or API disabled, client id in
  use, paper-trading disclaimer not accepted) is shown once in the status bar and the TWS menu.
- The **TWS host:port** menu in the menu bar shows the state and the last error, and lets you
  change host, port and client id: **Connect** saves them (used at the next start) and
  reconnects; **Disconnect** stops until you press Connect again. Command-line options override
  the saved settings for one session without saving them.
- The badge next to it follows the accounts TWS reports once connected: **PAPER** when every
  account is a paper account (ids starting with `D`), a red **LIVE** otherwise. Until TWS has
  reported its accounts, the live ports (7496 TWS, 4001 IB Gateway) show **LIVE** and any other
  port **PAPER**.
- When TWS loses its own connection to IB's servers, the status bar says so and the data
  pauses; charts and watchlists resubscribe when TWS is back.
- Market data: the app asks TWS for real-time data where your account has it and delayed data
  (15-20 minutes) otherwise, per instrument; delayed data shows a **Delayed** badge on the chart
  and the watchlist. Without any market-data permission for an instrument the chart or row shows
  IB's message.
- Live bars come from TWS's 5-second real-time bars (stocks, ETFs, futures) or from trade ticks
  (indices, and instruments without real-time-bar permission). Weekly and monthly bars are built
  from daily bars, 2h and 4h from hourly bars, with the app's session stamps.
- Continuous futures (`ES`, `NQ`, ... in the watchlist) chart the CONTFUT history; live updates
  come from the current front month.
- Line usage ("Lines n/100" in the status bar): every distinct instrument with live chart bars
  and every distinct instrument with watchlist quotes takes one line; panels showing the same
  instrument share it. History requests take none.

### TWS checklist (owner)

Please check on your machine, with TWS (paper first):

1. Start without `--mock`: the status bar reaches "Connected to TWS (server N)" with N >= 213;
   the badge says PAPER. Start once with TWS closed: "Reconnecting" with the readable reason,
   then start TWS: the app connects by itself.
2. Search AAPL, ES and SPX in a chart's symbol field: results appear (stock, continuous future,
   index) and load.
3. Charts: AAPL in 1m, 5m, 1h, 1D, 1W and 1M, RTH on and off; ES (continuous) in 5m and 1D;
   SPX 1D. Bars look right, the price decimals match the tick size, the forming bar moves.
4. Watchlist: stock rows update live; rows without a real-time subscription (often futures and
   indices) show values with the Delayed badge rather than nothing.
5. Restart TWS while the app runs: the app reconnects and the charts/watchlist come back.
6. "Lines n/100" in the status bar matches the open charts plus watchlist rows.
7. Port 7496 (live TWS, or `--port 7496`): the badge is a red LIVE (a paper account behind port 7496 shows PAPER once connected).
8. `--log-tws /tmp/tws.log`: the file has no account numbers in clear.

Still to verify with TWS (open questions): how IB stamps `1 W` / `1 M` bars around holidays (e.g.
Presidents' Day; the app builds them from daily bars); whether real-time bars count against the
line limit on your account; CME regular-hours times once TWS's trading/liquid hours are loaded.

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
then. With `--mock`, no market data is written to the bar cache. The TWS connection settings
(host, port, client id) are stored there too, when you press Connect in the TWS menu.

Logging goes to stderr; set `RUST_LOG=debug` (or e.g. `RUST_LOG=tenv_app=debug`) for more.
`--log-tws FILE` writes a debug log of the TWS connection to a file (account ids masked), for
diagnosing connection or data problems.

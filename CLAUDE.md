# Trading Environment

A desktop trading workstation in Rust: TradingView-style charts with built-in indicators, watchlists, option chains and news, connected to Interactive Brokers TWS, plus a Tradezella-style trade journal.

The owner runs it on **Linux with TWS** (paper port 7497, live 7496). Crates use the `tenv-` prefix; the app binary is `trading-environment`.

## Agreed decisions

| Topic | Decision |
|---|---|
| Language | 100% Rust, including the TWS connection |
| TWS client | `ibapi` crate (native Rust TWS API, async/Tokio), **6.1.0** (owner's choice over 5.8.0; owner's TWS is 10.53). ibapi 5.x/6.x require TWS server version 213+ (protobuf); check it on connect |
| UI | `eframe`/`egui` + `egui_dock` for dockable, tabbed, multi-panel layouts |
| Charts | In-house chart engine on egui's painter (the young `egui-charts` crate may be evaluated as a shortcut, but don't depend on it without asking) |
| Storage | Local SQLite (`rusqlite`, bundled): bar cache, watchlists, layouts, journal |
| News | IBKR API news + configurable free RSS feeds |
| First milestone | Charts + watchlist (M1) |

## Owner decisions log
Decisions taken during the work, binding like the table above. Add new ones here.

| Topic | Decision |
|---|---|
| Instruments (M1) | US stocks/ETFs (SMART), futures (FUT + continuous CONTFUT for charts), indices. Options in M2; no forex yet |
| Market data type | Request real-time; if not entitled, fall back to delayed automatically and show a "Delayed" badge |
| Line counting | Real-time-bar and quote subscriptions both count against the 100-line limit (verify on the owner's account in increment 4) |
| Date/time library | `jiff` 1.x (chrono/chrono-tz are unmaintained, RUSTSEC-2026-0543/0555). System tzdb on Linux, bundled tzdb as fallback |
| Indicator conventions | StockCharts conventions: EMA/MACD seeded with the SMA of the first N values; RSI on a flat window = 50 |
| Intraday bar alignment | Extended-hours series: local clock grid (1h = 09:00, 10:00, ...). RTH-only series: first bar starts at the RTH open (09:30-10:00), like IB with useRTH=1 |
| Day/week/month stamps | Membership by trading date (CME Sunday-evening session belongs to the following week). Stamp = start of the session containing the period's first data (CME week: Sun 18:00 ET; stock day: 04:00 ext / 09:30 RTH). Weekend/holiday data starts its period. Intraday bars stay on the clock grid |
| Stamp edge cases | Data in a gap between sessions or on a closed day: trading-day start (Extended) / first RTH open of the date, never later than the data (Regular). Stray pre-market data in an RTH series is stamped at its own time. Weeks are Saturday..Friday trading dates, so weekend data starts the following week. IB override days with a delayed open (e.g. a holiday afternoon open) are stamped at the actual open; regular days are stamped at the normal session start even if the first data comes later |
| Protocol contract details | The backend sends contract details (time zone, trading/liquid hours, min tick) with search results/history (increment 4), for holiday-aware shading and correct price decimals |
| Startup layout | Reopen the last saved layout (once tenv-store exists); until then AAPL 5m + SPY 1D |
| Extended-hours shading | Shade only bars entirely outside regular hours (change in increment 5) |
| Renderer | eframe with glow only for now; no wgpu fallback |
| Initial history sizes | 1m 5 D, 5m 20 D, 15m 2 M, 1h 6 M, 1D 2 Y, 1W 10 Y, 1M 30 Y; revisit with TWS pacing |
| Chart interaction | Double-click resets the view. Increment 5: crosshair time label must not hide the axis label; zoom-out must not open empty space past the last bar; add a 10s timeframe as the smallest (built from 5s real-time bars) |
| Bar cache and `--mock` | No bar caching with `--mock`; watchlists, layouts and settings are still persisted |
| Data location | `$XDG_DATA_HOME/trading-environment/tenv.db` (fallback `~/.local/share/...`), overridable with `--data-dir` |
| Layout saving | Saved on app exit and on explicit Save / Save as; saved layouts can be loaded (and deleted); startup reopens the last one |
| Symbol linking | TradingView-style: 5 colour groups + unlinked. A chart's symbol change follows to its group (timeframe stays per chart); a watchlist click loads into its group's charts, or into the last focused chart when the watchlist is unlinked |
| Default watchlist | Seeded on first start, one list with theme sections: Market, Tech, Energy, Healthcare, Financials, Consumer staples, Crypto (ETF/stock proxies), Futures (continuous) |
| Destructive actions | Anything that deletes or would overwrite/discard changes (watchlist rows/sections/lists, layouts, loading a layout over unsaved changes, Save as onto an existing name) asks for confirmation in a popup. Closing a panel tab does not ask. The unsaved-changes popup offers "Save, then load" (Enter default), "Discard and load" and Cancel; when re-loading the open layout, Enter defaults to "Discard and reload". Confirm buttons arm after 0.5 s |
| Unsaved layout changes | Only structural/settings changes count (panels, splits, timeframes, RTH, chart types, link colours, watchlist list and sort); chart symbol changes do not |
| `--chart` sessions | Not saved on exit (they never overwrite the saved layout). They show the watchlist on the left; the first `--chart` chart joins the watchlist's red group |
| Default layout | Watchlist left (25%), AAPL 5m (red group) stacked above SPY 1D (unlinked) |
| Unlinked watchlist click | With no recently used chart, opens a new 1D chart |
| Futures contract month | The user can pick the contract month (watchlist and chart); the suggested default is the month with the highest traded volume (increment 4, needs TWS contract details/volume). No Bitcoin futures in the default watchlist |
| Increment 4 split | 4a connection (panel, auto-connect, reconnect, server-version check, contract search, history/live bars/quotes from TWS, delayed fallback, line usage); 4b history at scale (pacing queue, bar cache wired in, scroll-back); 4c line budget and futures contract months. Each through the full workflow |
| Connection defaults | 127.0.0.1, port 7497 (paper), client id 1; remembered in settings; auto-connect at startup unless `--mock` |
| Read-only app | The app never places, modifies or cancels orders. Connecting to the live port (7496) is allowed and shows a red "LIVE" badge; recommend TWS's "Read-Only API" setting |
| Line budget | Only visible watchlist rows hold a quote line; charts take priority over watchlist rows; rows without a line show "—" with a tooltip. The limit is a setting (default 100); when IB refuses a request for exceeding the limit, lower the effective limit to the number of lines actually held |
| Contract month choice | The highest-volume month is chosen only when the current contract expires or none is set; otherwise the chosen month is kept. The user can always pick any other listed contract month, in the watchlist and in charts |
| Owner's market data | Only US stocks/ETFs are expected to be real-time; futures and indices are expected to fall back to delayed |
| TWS testing | Each part comes with a checklist to run against paper TWS; a `--log-tws` option writes a log the owner can send back |
| Connection settings | Connect in the connection menu saves host/port/client id for the next start (no separate Save). Read-Only API: recommendation in the menu and README only (the API cannot detect it) |
| LIVE/PAPER badge | From the account ids TWS reports once connected (paper accounts start with `DU`/`DF`/`DI`; any other account means LIVE); before accounts are known, the live ports 7496 (TWS) and 4001 (IB Gateway) show LIVE (conservative) |
| `--log-tws` level | Debug level (every TWS message) is fine for a troubleshooting option |
| 4b defaults (Integrator's proposal, owner may change) | Bar cache keeps everything (no size cap or eviction yet) with a "Clear bar cache" menu action (confirmed) and its size shown; only completed bars are cached and the newest stretch is always re-requested; if fresh TWS data disagrees with cached bars where they overlap (e.g. split adjustment), that series' cache is dropped and reloaded. Pacing follows IB's documented rules; queued history requests are shown in the status bar; priority: initial load of a visible chart > scroll-back > anything else. Scroll-back loads one initial-history-size chunk per step and stops at IB's earliest available data |

## Status and next steps
Increment plan for M1 (each through the full multi-agent workflow):
1. Foundation: workspace, tenv-core, tenv-mock, tenv-indicators. **Done.**
2. 2a jiff migration + weekly stamps: **done**. 2b chart engine + app shell on `--mock` (tenv-charts, tenv-app): **done**. 2c data-driven day/week/month stamps: **done**. Nix flake dev environment (`flake.nix`, `tenv-run` runner, README): **done**.
3. tenv-store (SQLite bar cache, watchlists, layouts) + watchlist panel + symbol linking + confirmation popups: **done** (bar cache API built and tested; wired into history requests in increment 4).
4. tenv-ib (ibapi 6.1.0): connection panel, reconnect, server-version check, pacing queue, scroll-back, contract search, line usage. 4a (connection, search, history/live data, contract details, LIVE/PAPER badge, `--log-tws`): **done**, owner's TWS checklist (README "TWS checklist (owner)") pending. 4b next, then 4c.
5. Indicator overlays/sub-panes with editable params/colours, extended-hours shading polish, drawings (horizontal line, trend line). Also from the 2b answers: shade only bars entirely outside RTH, fix the crosshair label and zoom-out issues, add a 10s timeframe as the smallest.

To verify on the owner's machine with TWS (increment 4): how IB stamps `1 W` / `1 M` bars around holidays (e.g. Presidents' Day); whether real-time bars count against the line limit; CME regular-hours times once `tradingHours`/`liquidHours` are loaded.

Open follow-ups (carry into the increments named):
- Increment 4: wire the tenv-store bar cache into history requests (never with `--mock`); enforce a quote-line budget against the 100-line limit (watchlists can request more); map CONTFUT watchlist rows to a contract month (user-selectable, default = highest volume); mock weekly `EndDuration` history starting on a weekend returns one bar fewer (Saturday–Friday weeks), which matters for the cache and pacing.
- M4 (links): clear `LD_LIBRARY_PATH` and the Mesa/EGL variables when spawning the browser, so the Nix fallback doesn't leak into it.
- Optional: pin nixGL to a commit in the README; consider `resolver.feature-unification = "workspace"` to avoid dependency rebuilds when alternating `-p tenv-app` and `--workspace` builds; `paste` (via egui_dock) is unmaintained, build-time only.
- An IB override opening before the template trading-day start (e.g. CME 16:30 instead of 17:00 CT) counts toward the previous trading date; the owner chose to leave it.

Session setup: a fresh cloud container needs the eframe system libraries and Xvfb (see README) and `cargo install --locked cargo-audit`. Agent worktrees each build their own `target/` (several GB): remove finished worktrees to avoid filling the disk.

To verify on the owner's machine (increment 3): watchlist Delete key after clicking into the panel; the 0.5 s arming and Enter in confirmation popups; clicking into Layout > Save as.

## Workspace layout

```
Cargo.toml                 # workspace
crates/
  tenv-core/              # domain types: Symbol, contract ref, Bar, Timeframe, Quote, Execution, Trade; config
  tenv-ib/                # wraps ibapi: connection mgr, reconnection, request pacing, ref-counted subscriptions -> events
  tenv-mock/              # fake market-data source (random-walk bars/quotes) implementing the same interface as tenv-ib
  tenv-indicators/        # pure, incremental indicator math + unit tests
  tenv-charts/            # egui chart widget: panes, axes, crosshair, pan/zoom, overlays, markers, drawings
  tenv-store/             # SQLite: bar cache, watchlists, saved layouts, settings
  tenv-journal/           # (M3) trade grouping, stats, tags, notes, playbooks, Flex import
  tenv-news/              # (M4) RSS + IBKR news aggregation
  tenv-app/               # eframe binary: dock layout, panels, state store, wiring
```

### Threading model
- egui on the main thread; repaint only when needed.
- A Tokio runtime on a background thread owns the market-data backend (`ibapi` client or mock).
- UI -> backend: `Command` enum over an mpsc channel. Backend -> UI: `Event` enum over a channel, followed by `ctx.request_repaint()`. The UI drains events into an app-state store each frame.
- Backends sit behind a common `MarketDataBackend` trait so the app runs identically on TWS or on the mock (`--mock` flag).
- Subscriptions are ref-counted: several panels on the same symbol share one market-data line.

### IBKR constraints to design around
- Market-data line limit (100 concurrent by default): show usage in the status bar.
- Historical-data pacing: queue and throttle requests; cache bars in SQLite and only request missing ranges.
- Real-time bars are 5-second bars; build higher timeframes locally, update the forming candle from ticks.
- Option greeks/quotes need an OPRA subscription; chains via security-definition option params.
- API executions only cover recent days; journal history comes from the Flex Web Service.

## Milestones

### M1: Charts + watchlist
- Connection panel: host/port/client id, status, auto-reconnect, server-version check; `--mock` mode.
- Symbol search (contract lookup) with autocomplete.
- Dockable layout with any number of chart panels plus watchlist; save/restore layouts.
- Chart: candles / OHLC / line; volume pane; timeframes 1m to 1M; pan, zoom, auto-fit price scale; crosshair with OHLC readout; last-price line; extended-hours shading; scroll-back loads older history.
- Indicators: SMA, EMA, VWAP (session-anchored), Bollinger Bands, RSI, MACD, ATR, Stochastic, Volume MA; overlays and sub-panes; editable parameters and colours.
- Symbol linking: colour-grouped panels change symbol together.
- Watchlist: multiple lists, live last/change/%change/volume, sort, add/remove, click to load into linked chart.
- Basic drawings: horizontal line, trend line.

### M2: Options
- Option chain panel: expiries x strikes, calls/puts, bid/ask/last/IV/greeks/OI.
- Open an option contract in a chart; simple payoff diagram.

### M3: Journal (Tradezella-style)
- Import: live fills via TWS + Flex Web Service (token + query id); CSV fallback.
- Group fills into round-trip trades (FIFO), commissions, partial exits.
- Per trade: notes, tags, setup/playbook, mistakes, rating, planned stop/target -> R-multiple, chart with entry/exit markers.
- Dashboard: P&L calendar, equity curve, win rate, profit factor, avg win/loss, expectancy, breakdowns by tag/setup/symbol/time of day/weekday.
- Daily journal (pre-market plan, post-session review).

### M4: News
- IBKR: providers list, historical headlines per symbol, article viewer.
- RSS: user-configurable feeds, de-duplicated, filtered by watchlist symbols.
- News panel linked to the active chart symbol; headline markers on the chart.

## Git workflow
- **Never commit or push to `main`.** The owner merges into `main` himself, manually or through pull requests.
- All work goes to the integration branch **`claude/dev`**. If a session starts on another branch, base the work on `origin/claude/dev` (create it from `main` if it doesn't exist yet) and push the approved result to `claude/dev`.
- Temporary agent branches/worktrees stay local and are never pushed.
- Commit messages: imperative summary line, then what changed and why.

## Multi-agent workflow (mandatory for every task that changes code)

The main session is the **Integrator**. It is the only agent that talks to the owner, because subagents cannot ask the user questions. Every code-changing task runs through at least these five agents:

| # | Agent | Defined in | Role |
|---|---|---|---|
| 1 | Implementer | `.claude/agents/implementer.md` | Implements the functionality as well as possible, with tests |
| 2 | Security reviewer | `.claude/agents/security-reviewer.md` | Looks for exploitable vulnerabilities in the change and patches them |
| 3 | Performance optimizer | `.claude/agents/performance-optimizer.md` | Finds operations that can be made faster and optimizes them, with measurements |
| 4 | Regression tester | `.claude/agents/regression-tester.md` | After integration, checks that no functionality disappeared and no behaviour changed unintentionally |
| 5 | Integrator | main session (this file) | Chooses the final version, asks the owner questions, gets approval |

Steps:
1. **Scope.** The Integrator restates the task, splits it into steps small enough to review, and asks the owner about anything ambiguous before work starts.
2. **Implement.** Launch the Implementer (worktree isolation) with a precise brief. Commit its result on a local branch.
3. **Review in parallel.** Launch the Security reviewer and the Performance optimizer at the same time, each in its own worktree based on the Implementer's commit. Each returns separate, self-contained commits, one per finding, with rationale (and benchmark numbers for performance).
4. **Integrate.** The Integrator reads all three results, checks every proposed patch, resolves conflicts (security wins over speed; correctness wins over both), and assembles the candidate on a local branch. Run `cargo fmt`, `clippy` and the full test suite on it.
5. **Regression check.** Launch the Regression tester (worktree isolation) with the baseline (the last approved state, normally `origin/claude/dev`), the candidate commit, and the list of behaviour changes the owner asked for. It compares the two and adds golden tests for important behaviour that has none. If it finds a regression, the Integrator fixes it (through the Implementer for anything beyond a trivial fix), re-runs the affected reviews, and repeats this step.
6. **Approval.** Before pushing anything, the Integrator reports to the owner:
   - what was implemented and how to try it,
   - each security and performance change, marked **accepted** or **rejected**, with the reason,
   - the Regression tester's verdict and any intended behaviour changes it confirmed,
   - open questions and anything the owner must verify on his machine (TWS, visuals).
   Wait for the owner's explicit approval (or requested changes). Do not push unapproved work.
7. **Push.** After approval, commit to `claude/dev`, push, and offer to open a pull request from `claude/dev` to `main`.

## Working rules
- **Usage limits:** pause work when the 5-hour limit is close to 80% or the 7-day limit is close to 95% (owner decision). Check it before launching agents and between workflow steps (in cloud sessions: `list_events` with kinds `rate_limit_event` on the current session shows utilization and `resetsAt`). When pausing, stop running agents, tell the owner, and schedule a resume just after the reset.
- Work milestone by milestone, in small, reviewable commits. Check in with the owner before changing an agreed decision above.
- Before calling a task done: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`.
- The cloud environment can't reach TWS or show a window: test logic with unit tests (indicators against known reference values, bar aggregation, pacing queue, trade grouping) and run the app against `tenv-mock`. Tell the owner what they need to verify on their own machine with TWS.
- Pin dependency versions in the workspace `Cargo.toml`; check current crate APIs on docs.rs rather than from memory (`ibapi` and `egui` change often).
- If an `eframe` build fails for missing system libraries, install them with apt in the session (e.g. `libxkbcommon-dev`, `libwayland-dev`, `libgl1-mesa-dev`) and mention them in the README.

## TWS setup (owner's machine)
TWS -> Global Configuration -> API -> Settings: enable "ActiveX and Socket Clients", note the socket port (7497 paper / 7496 live), add 127.0.0.1 to trusted IPs. Start with a paper account.

# Trading Environment

A desktop trading workstation in Rust (egui + Interactive Brokers TWS). See `CLAUDE.md` for the
project plan and agreed decisions.

## Workspace

| Crate | Purpose |
|---|---|
| `crates/tenv-core` | Domain types (contracts, bars, timeframes, quotes, market-data type), exchange sessions, bar aggregation, the UI <-> backend `Command`/`Event` protocol, the `MarketDataBackend` trait and the ref-counted subscription registry |
| `crates/tenv-mock` | Deterministic fake market-data backend (random-walk history, live 5-second bars and quotes, delayed-data simulation); used by `--mock` and tests |
| `crates/tenv-indicators` | Pure, incremental indicators (SMA, EMA, VWAP, Bollinger Bands, RSI, MACD, ATR, Stochastic, Volume MA) |

The UI, SQLite store and TWS (`ibapi`) crates come in later increments.

## Building and testing

Requires a recent stable Rust toolchain (developed with 1.97).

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
`tenv-mock`, with Tokio's paused clock so simulated market time passes instantly.

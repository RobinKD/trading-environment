//! Command-line arguments.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use clap::Parser;
use tenv_charts::ChartType;
use tenv_core::Timeframe;

/// Trading Environment: charts and watchlists for Interactive Brokers TWS.
#[derive(Debug, Clone, Parser)]
#[command(name = "trading-environment", version, about)]
pub struct Args {
    /// Use the built-in mock market data instead of TWS.
    #[arg(long)]
    pub mock: bool,

    /// Seed of the mock's generated prices (same seed, same data).
    #[arg(long, default_value_t = 42, requires = "mock")]
    pub seed: u64,

    /// Mock: simulated seconds per real second.
    #[arg(long, default_value_t = 1.0, requires = "mock")]
    pub speed: f64,

    /// Mock: trade every instrument around the clock (UI work outside market hours).
    #[arg(long, requires = "mock")]
    pub always_open: bool,

    /// Chart to open at start-up, `SYMBOL[:TIMEFRAME[:TYPE]]` (e.g. `AAPL:5m`, `ES:1h:ohlc`,
    /// `SPY:1D:line`). Repeat for several charts. Default: `AAPL:5m` and `SPY:1D`.
    #[arg(long = "chart", value_name = "SYMBOL[:TF[:TYPE]]")]
    pub charts: Vec<ChartSpec>,

    /// Directory for the database (watchlists, layouts, settings, bar cache). Default:
    /// `$XDG_DATA_HOME/trading-environment`, else `~/.local/share/trading-environment`.
    #[arg(long, value_name = "DIR")]
    pub data_dir: Option<PathBuf>,

    /// TWS host (default: the saved setting, else 127.0.0.1). Not saved.
    #[arg(long, value_name = "HOST", conflicts_with = "mock")]
    pub host: Option<String>,

    /// TWS API port: 7497 = paper, 7496 = live (default: the saved setting, else 7497).
    /// Not saved.
    #[arg(long, value_name = "PORT", conflicts_with = "mock")]
    pub port: Option<u16>,

    /// TWS API client id (default: the saved setting, else 1). Not saved.
    #[arg(long, value_name = "ID", conflicts_with = "mock")]
    pub client_id: Option<i32>,

    /// Write a debug log of the TWS connection to FILE (account ids masked).
    #[arg(long, value_name = "FILE", conflicts_with = "mock")]
    pub log_tws: Option<PathBuf>,
}

impl Args {
    /// `stored` with the connection options given on the command line applied.
    pub fn connection(&self, stored: tenv_core::ConnectionConfig) -> tenv_core::ConnectionConfig {
        tenv_core::ConnectionConfig {
            host: self.host.clone().unwrap_or(stored.host),
            port: self.port.unwrap_or(stored.port),
            client_id: self.client_id.unwrap_or(stored.client_id),
        }
    }

    /// Whether any connection option was given on the command line.
    pub fn overrides_connection(&self) -> bool {
        self.host.is_some() || self.port.is_some() || self.client_id.is_some()
    }
}

/// A chart requested on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartSpec {
    pub symbol: String,
    pub timeframe: Timeframe,
    pub chart_type: ChartType,
}

impl ChartSpec {
    pub fn defaults() -> Vec<ChartSpec> {
        vec![
            ChartSpec {
                symbol: "AAPL".into(),
                timeframe: Timeframe::Min5,
                chart_type: ChartType::Candles,
            },
            ChartSpec {
                symbol: "SPY".into(),
                timeframe: Timeframe::Day1,
                chart_type: ChartType::Candles,
            },
        ]
    }
}

/// Why a `--chart` value was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartSpecError(String);

impl fmt::Display for ChartSpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChartSpecError {}

impl FromStr for ChartSpec {
    type Err = ChartSpecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split(':');
        let symbol = parts.next().unwrap_or("").trim();
        if symbol.is_empty()
            || symbol.len() > crate::panel::MAX_SYMBOL_INPUT
            || !symbol
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ' ' | '-' | '/'))
        {
            return Err(ChartSpecError(format!("invalid symbol in `{s}`")));
        }
        let timeframe = match parts.next() {
            Some(tf) => tf
                .trim()
                .parse::<Timeframe>()
                .map_err(|e| ChartSpecError(format!("{e} (use 1m, 5m, 1h, 1D, 1W, 1M, ...)")))?,
            None => Timeframe::Day1,
        };
        let chart_type = match parts.next().map(|t| t.trim().to_ascii_lowercase()) {
            None => ChartType::Candles,
            Some(t) => match t.as_str() {
                "candles" | "candle" => ChartType::Candles,
                "ohlc" | "bars" => ChartType::Ohlc,
                "line" => ChartType::Line,
                _ => {
                    return Err(ChartSpecError(format!(
                        "unknown chart type `{t}` (candles, ohlc, line)"
                    )))
                }
            },
        };
        if parts.next().is_some() {
            return Err(ChartSpecError(format!("too many `:` in `{s}`")));
        }
        Ok(ChartSpec {
            symbol: symbol.to_ascii_uppercase(),
            timeframe,
            chart_type,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chart_specs_parse() {
        assert_eq!(
            "aapl".parse::<ChartSpec>(),
            Ok(ChartSpec {
                symbol: "AAPL".into(),
                timeframe: Timeframe::Day1,
                chart_type: ChartType::Candles
            })
        );
        let s: ChartSpec = "NQ:15m:line".parse().unwrap();
        assert_eq!(s.timeframe, Timeframe::Min15);
        assert_eq!(s.chart_type, ChartType::Line);
        assert_eq!(
            "ES:1h:OHLC".parse::<ChartSpec>().unwrap().chart_type,
            ChartType::Ohlc
        );
        assert!("".parse::<ChartSpec>().is_err());
        assert!("AAPL:7m".parse::<ChartSpec>().is_err());
        assert!("AAPL:5m:pie".parse::<ChartSpec>().is_err());
        assert!("AAPL:5m:line:x".parse::<ChartSpec>().is_err());
        assert!("AA\nPL".parse::<ChartSpec>().is_err());
        assert!("X".repeat(40).parse::<ChartSpec>().is_err());
    }

    #[test]
    fn cli_parses() {
        let a = Args::try_parse_from([
            "trading-environment",
            "--mock",
            "--seed",
            "7",
            "--chart",
            "AAPL:5m",
            "--chart",
            "NQ:1h:line",
        ])
        .unwrap();
        assert!(a.mock);
        assert_eq!(a.seed, 7);
        assert_eq!(a.charts.len(), 2);
        assert!(Args::try_parse_from(["trading-environment", "--seed", "7"]).is_err());
        assert!(Args::try_parse_from(["trading-environment", "--chart", "AAPL:9x"]).is_err());
        assert_eq!(a.data_dir, None);
        let a = Args::try_parse_from(["trading-environment", "--data-dir", "/tmp/x y"]).unwrap();
        assert_eq!(a.data_dir, Some(PathBuf::from("/tmp/x y")));
        assert!(!a.overrides_connection());
    }

    #[test]
    fn connection_options() {
        let stored = tenv_core::ConnectionConfig {
            host: "10.0.0.2".into(),
            port: 4002,
            client_id: 7,
        };
        let a = Args::try_parse_from(["trading-environment"]).unwrap();
        assert_eq!(a.connection(stored.clone()), stored);
        let a = Args::try_parse_from([
            "trading-environment",
            "--port",
            "7496",
            "--client-id",
            "3",
            "--log-tws",
            "/tmp/tws.log",
        ])
        .unwrap();
        assert!(a.overrides_connection());
        let c = a.connection(stored);
        assert_eq!(
            (c.host.as_str(), c.port, c.client_id),
            ("10.0.0.2", 7496, 3)
        );
        assert_eq!(a.log_tws, Some(PathBuf::from("/tmp/tws.log")));
        for bad in [
            &["trading-environment", "--mock", "--port", "7497"][..],
            &["trading-environment", "--mock", "--log-tws", "x"],
            &["trading-environment", "--port", "70000"],
            &["trading-environment", "--client-id", "x"],
        ] {
            assert!(Args::try_parse_from(bad).is_err(), "{bad:?}");
        }
    }
}

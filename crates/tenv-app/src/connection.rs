//! TWS connection settings: stored settings, the connection form and the LIVE / PAPER badge.

use egui::Color32;
use tenv_core::{BackendKind, ConnectionConfig, ConnectionState, TradingMode};
use tenv_store::Store;

/// Settings key of the saved connection (JSON of [`ConnectionConfig`]).
pub const SETTINGS_KEY: &str = "connection";

/// Longest client id / port text accepted in the form.
const MAX_NUMBER_INPUT: usize = 10;

/// Which backend the app runs on, and the connection it starts with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionSetup {
    /// The backend behind the app (the mock ignores the connection settings).
    pub backend: BackendKind,
    /// Settings of the first connection.
    pub config: ConnectionConfig,
}

impl ConnectionSetup {
    /// The mock backend.
    pub fn mock() -> Self {
        Self {
            backend: BackendKind::Mock,
            config: ConnectionConfig::default(),
        }
    }

    /// TWS with `config`.
    pub fn tws(config: ConnectionConfig) -> Self {
        Self {
            backend: BackendKind::Tws,
            config,
        }
    }
}

/// The saved connection settings: the defaults (127.0.0.1:7497, client id 1) if none are
/// saved; on an unreadable or invalid value too, with the reason.
pub fn load_config(store: &Store) -> (ConnectionConfig, Option<String>) {
    match store.setting(SETTINGS_KEY) {
        Ok(None) => (ConnectionConfig::default(), None),
        Ok(Some(json)) => match serde_json::from_str::<ConnectionConfig>(&json) {
            Ok(c) => match c.validate() {
                Ok(()) => (c, None),
                Err(e) => (
                    ConnectionConfig::default(),
                    Some(format!("saved connection settings ignored: {e}")),
                ),
            },
            Err(e) => (
                ConnectionConfig::default(),
                Some(format!("saved connection settings ignored: {e}")),
            ),
        },
        Err(e) => (
            ConnectionConfig::default(),
            Some(format!("cannot read the connection settings: {e}")),
        ),
    }
}

/// Saves valid connection settings.
pub fn save_config(store: &Store, config: &ConnectionConfig) -> Result<(), String> {
    config.validate().map_err(|e| e.to_string())?;
    let json = serde_json::to_string(config).map_err(|e| e.to_string())?;
    store
        .set_setting(SETTINGS_KEY, &json)
        .map_err(|e| format!("connection settings not saved: {e}"))
}

/// The editable connection form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionForm {
    pub host: String,
    pub port: String,
    pub client_id: String,
}

impl ConnectionForm {
    pub fn from_config(c: &ConnectionConfig) -> Self {
        Self {
            host: c.host.clone(),
            port: c.port.to_string(),
            client_id: c.client_id.to_string(),
        }
    }

    /// The settings typed into the form, checked.
    pub fn parse(&self) -> Result<ConnectionConfig, String> {
        let port = self
            .port
            .trim()
            .parse::<u16>()
            .map_err(|_| "the port must be a number between 1 and 65535".to_owned())?;
        let client_id = self
            .client_id
            .trim()
            .parse::<i32>()
            .map_err(|_| "the client id must be a whole number".to_owned())?;
        let config = ConnectionConfig {
            host: self.host.trim().to_owned(),
            port,
            client_id,
        };
        config.validate().map_err(|e| e.to_string())?;
        Ok(config)
    }

    /// Longest accepted input per field.
    pub fn limits() -> (usize, usize) {
        (tenv_core::protocol::MAX_HOST_LEN, MAX_NUMBER_INPUT)
    }
}

/// The account badge (owner decision): once TWS has reported its accounts, they decide —
/// `PAPER` when every account is a paper account, `LIVE` (red) otherwise. Before that, the
/// port decides conservatively: TWS's live port 7496 shows `LIVE`, any other `PAPER`. Nothing
/// for the mock.
pub fn account_badge(
    backend: BackendKind,
    config: &ConnectionConfig,
    mode: TradingMode,
    state: &ConnectionState,
) -> Option<(&'static str, Color32, String)> {
    const RED: Color32 = Color32::from_rgb(229, 57, 53);
    const BLUE: Color32 = Color32::from_rgb(41, 98, 255);
    if backend == BackendKind::Mock {
        return None;
    }
    let live = match mode {
        TradingMode::Live => true,
        TradingMode::Paper => false,
        TradingMode::Unknown => config.is_live_port(),
    };
    let reason = match (mode, config.is_live_port()) {
        (TradingMode::Live, _) => "TWS reports a live (real-money) account.",
        (TradingMode::Paper, true) => {
            "TWS reports only paper-trading accounts (on a live port)."
        }
        (TradingMode::Paper, false) => "TWS reports a paper-trading account.",
        (TradingMode::Unknown, true) => {
            "The port is a live-trading port (7496 TWS / 4001 IB Gateway); accounts not reported yet."
        }
        (TradingMode::Unknown, false) => {
            if matches!(state, ConnectionState::Connected { .. }) {
                "The port is not TWS's live port; TWS reported no live account."
            } else {
                "Port 7497 is TWS's paper-trading port (not connected yet)."
            }
        }
    };
    let note = "This app only reads market data; it never places orders. Enabling \
                \"Read-Only API\" in TWS (Global Configuration > API > Settings) is recommended.";
    let tip = format!("{reason}\n{note}");
    Some(if live {
        ("LIVE", RED, tip)
    } else {
        ("PAPER", BLUE, tip)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_bad_values_fall_back() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(load_config(&store), (ConnectionConfig::default(), None));
        let c = ConnectionConfig {
            host: "192.168.1.5".into(),
            port: 7496,
            client_id: 12,
        };
        save_config(&store, &c).unwrap();
        assert_eq!(load_config(&store), (c, None));
        let bad = ConnectionConfig {
            host: "a b".into(),
            ..ConnectionConfig::default()
        };
        assert!(save_config(&store, &bad).is_err());
        for raw in ["{not json", r#"{"host":"","port":7497,"client_id":1}"#] {
            store.set_setting(SETTINGS_KEY, raw).unwrap();
            let (c, warning) = load_config(&store);
            assert_eq!(c, ConnectionConfig::default());
            assert!(warning.is_some(), "{raw}");
        }
    }

    #[test]
    fn form_parses_and_validates() {
        let mut f = ConnectionForm::from_config(&ConnectionConfig::default());
        assert_eq!(f.parse(), Ok(ConnectionConfig::default()));
        f.host = " localhost ".into();
        f.port = " 4002 ".into();
        f.client_id = "0".into();
        let c = f.parse().unwrap();
        assert_eq!(
            (c.host.as_str(), c.port, c.client_id),
            ("localhost", 4002, 0)
        );
        for (host, port, id) in [
            ("", "7497", "1"),
            ("h;x", "7497", "1"),
            ("h", "0", "1"),
            ("h", "70000", "1"),
            ("h", "x", "1"),
            ("h", "7497", "-1"),
            ("h", "7497", "1.5"),
        ] {
            let f = ConnectionForm {
                host: host.into(),
                port: port.into(),
                client_id: id.into(),
            };
            assert!(f.parse().is_err(), "{f:?}");
        }
    }

    #[test]
    fn badges() {
        let paper = ConnectionConfig::default();
        let live = ConnectionConfig {
            port: 7496,
            ..ConnectionConfig::default()
        };
        let up = ConnectionState::Connected {
            server_version: 213,
            backend: BackendKind::Tws,
        };
        let badge = |c: &ConnectionConfig, m| {
            account_badge(BackendKind::Tws, c, m, &up).map(|(text, _, _)| text)
        };
        assert_eq!(badge(&paper, TradingMode::Paper), Some("PAPER"));
        assert_eq!(badge(&paper, TradingMode::Unknown), Some("PAPER"));
        assert_eq!(badge(&paper, TradingMode::Live), Some("LIVE"));
        assert_eq!(badge(&live, TradingMode::Unknown), Some("LIVE"));
        // The live port is flagged even for a paper account behind it.
        // The accounts decide once known: a paper account behind 7496 is PAPER.
        assert_eq!(badge(&live, TradingMode::Paper), Some("PAPER"));
        assert_eq!(badge(&live, TradingMode::Live), Some("LIVE"));
        let gateway_live = ConnectionConfig {
            port: 4001,
            ..ConnectionConfig::default()
        };
        assert_eq!(badge(&gateway_live, TradingMode::Unknown), Some("LIVE"));
        assert_eq!(badge(&gateway_live, TradingMode::Paper), Some("PAPER"));
        assert!(account_badge(BackendKind::Mock, &live, TradingMode::Live, &up).is_none());
        let (_, _, tip) = account_badge(BackendKind::Tws, &paper, TradingMode::Paper, &up).unwrap();
        assert!(tip.contains("Read-Only API"));
    }
}

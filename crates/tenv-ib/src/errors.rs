//! TWS error codes and notices mapped to readable [`BackendError`]s and engine actions.
//!
//! Codes from IB's "Error Codes" table (TWS API docs) and the wire facts `ibapi` documents.

use tenv_core::{BackendError, ConnectionConfig};

use crate::api::{Notice, TwsError};

/// Minimum TWS server version `ibapi` 6.1 supports (TWS / IB Gateway 10.30).
pub const MIN_SERVER_VERSION: i32 = 213;

/// 1100: TWS lost its connection to IB's servers.
pub const LINK_LOST: i32 = 1100;
/// 1101: connection restored, market-data subscriptions lost (must resubscribe).
pub const LINK_RESTORED_DATA_LOST: i32 = 1101;
/// 1102: connection restored, data maintained.
pub const LINK_RESTORED: i32 = 1102;
/// 2110: TWS to server connectivity broken.
pub const LINK_BROKEN: i32 = 2110;
/// 10167: "Requested market data is not subscribed. Displaying delayed market data."
pub const DISPLAYING_DELAYED: i32 = 10167;
/// 10197: no market data while a competing live session is logged in.
pub const COMPETING_SESSION: i32 = 10197;

/// What a request-level error means for a market-data line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entitlement {
    /// Not entitled to real-time data, but delayed data can be requested.
    DelayedAvailable,
    /// No data permission at all (neither real-time nor delayed).
    None,
}

/// Classifies market-data permission errors.
///
/// - 354 "Requested market data is not subscribed", 10089 "... requires additional subscription
///   for API. Delayed market data is available", 10168 "... not subscribed. Delayed market data
///   is not enabled" (delayed must be requested), 420 "Invalid real-time query: no market data
///   permissions" (real-time bars; delayed ticks may still work): delayed can be tried.
/// - 10186 "Requested market data is not subscribed. Delayed market data is not available":
///   nothing to fall back to.
pub fn entitlement(code: i32) -> Option<Entitlement> {
    match code {
        354 | 10089 | 10168 | 420 => Some(Entitlement::DelayedAvailable),
        10186 => Some(Entitlement::None),
        _ => None,
    }
}

/// Connectivity changes reported by global notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connectivity {
    /// TWS is up but lost IB's servers: no data flows.
    LinkLost,
    /// TWS reached IB's servers again; subscriptions must be renewed.
    LinkRestored,
}

/// The connectivity change a global notice reports, if any.
pub fn connectivity(code: i32) -> Option<Connectivity> {
    match code {
        LINK_LOST | LINK_BROKEN => Some(Connectivity::LinkLost),
        LINK_RESTORED_DATA_LOST | LINK_RESTORED => Some(Connectivity::LinkRestored),
        _ => None,
    }
}

/// How the engine reports a global notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlobalAction {
    /// Log only (farm status OK, informational warnings).
    Log,
    /// Show the user (as an `Event::Error` without request id).
    Report(BackendError),
}

/// Global notices: farm-status and other 21xx warnings are logged; real errors are shown.
pub fn global_action(notice: &Notice) -> GlobalAction {
    match notice.code {
        // Farm connected / inactive / broken (TWS reconnects farms itself), API warnings.
        0 | 2100..=2199 => GlobalAction::Log,
        COMPETING_SESSION => GlobalAction::Report(BackendError::Upstream {
            code: COMPETING_SESSION,
            message: "no market data while another session with the same login (e.g. a live \
                      login) is active; log out of the other session"
                .into(),
        }),
        _ => GlobalAction::Report(upstream(notice)),
    }
}

/// A request-level TWS error notice as a readable [`BackendError`].
pub fn upstream(notice: &Notice) -> BackendError {
    let readable = match notice.code {
        200 => Some("no such contract at IB (check symbol and exchange)"),
        354 | 10089 | 10168 => {
            Some("no market data subscription for this instrument (delayed data was tried)")
        }
        10186 => Some("no market data permission for this instrument (no delayed data either)"),
        420 => Some("no real-time bar permission for this instrument"),
        101 => Some("TWS's market-data line limit is reached; close some charts or quotes"),
        100 => Some("too many messages to TWS per second; slowing down"),
        504 => Some("not connected to TWS"),
        502 => Some("cannot connect to TWS"),
        10197 => Some("no market data while a competing live session is logged in"),
        _ => None,
    };
    let message = match readable {
        Some(r) => format!("{r} [{}]", trim_message(&notice.message)),
        None => trim_message(&notice.message),
    };
    BackendError::Upstream {
        code: notice.code,
        message,
    }
}

/// TWS messages can be long (and contain HTML in some versions): keep one line of at most 300
/// characters.
fn trim_message(m: &str) -> String {
    let flat: String = m
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    if flat.chars().count() > 300 {
        let mut s: String = flat.chars().take(300).collect();
        s.push('…');
        s
    } else {
        flat.to_owned()
    }
}

/// A request-level [`TwsError`] as a [`BackendError`].
pub fn request_error(e: &TwsError) -> BackendError {
    match e {
        TwsError::Notice(n) => upstream(n),
        TwsError::ConnectionLost => BackendError::NotConnected,
        TwsError::Timeout => BackendError::Upstream {
            code: 0,
            message: "TWS did not answer in time".into(),
        },
        TwsError::Invalid(m) => BackendError::InvalidRequest(m.clone()),
        other => BackendError::Upstream {
            code: 0,
            message: trim_message(&other.to_string()),
        },
    }
}

/// Whether a failed connection attempt should be retried (with backoff).
pub fn is_retryable(e: &TwsError) -> bool {
    !matches!(e, TwsError::ServerVersion { .. } | TwsError::Invalid(_))
}

/// A readable explanation of a failed connection attempt.
pub fn connect_message(e: &TwsError, config: &ConnectionConfig) -> String {
    let addr = config.address();
    match e {
        TwsError::ConnectFailed(detail) => format!(
            "Cannot reach TWS at {addr} ({detail}). Is TWS running and logged in, with \
             Global Configuration > API > Settings > \"Enable ActiveX and Socket Clients\" on and \
             socket port {}?",
            config.port
        ),
        TwsError::Rejected(detail) => format!(
            "TWS at {addr} refused the API connection ({detail}). Add 127.0.0.1 to the Trusted \
             IPs in TWS (Global Configuration > API > Settings), or accept the connection prompt \
             in TWS."
        ),
        TwsError::ClientIdInUse(id) => format!(
            "Client id {id} is already used by another API client of this TWS. Choose another \
             client id in the connection settings."
        ),
        TwsError::PaperDisclaimer => "Paper TWS is waiting for its paper-trading disclaimer: \
                                      accept it in the TWS window."
            .to_owned(),
        TwsError::ServerVersion { actual, .. } => server_version_message(*actual),
        TwsError::Timeout => format!("TWS at {addr} did not complete the API handshake in time."),
        TwsError::ConnectionLost => format!("The connection to TWS at {addr} dropped."),
        TwsError::Notice(n) => format!("TWS at {addr}: {}", trim_message(&n.to_string())),
        TwsError::Invalid(m) => format!("Invalid connection settings: {m}"),
        TwsError::Other(m) => format!("TWS at {addr}: {}", trim_message(m)),
    }
}

/// Message for a TWS too old for this app.
pub fn server_version_message(actual: i32) -> String {
    format!(
        "TWS is too old: API server version {actual}, this app needs {MIN_SERVER_VERSION} or \
         newer (TWS / IB Gateway 10.30+). Please update TWS."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entitlement_codes() {
        for c in [354, 10089, 10168, 420] {
            assert_eq!(entitlement(c), Some(Entitlement::DelayedAvailable), "{c}");
        }
        assert_eq!(entitlement(10186), Some(Entitlement::None));
        assert_eq!(entitlement(200), None);
        assert_eq!(
            entitlement(DISPLAYING_DELAYED),
            None,
            "advisory, not an error"
        );
    }

    #[test]
    fn connectivity_codes() {
        assert_eq!(connectivity(1100), Some(Connectivity::LinkLost));
        assert_eq!(connectivity(2110), Some(Connectivity::LinkLost));
        assert_eq!(connectivity(1101), Some(Connectivity::LinkRestored));
        assert_eq!(connectivity(1102), Some(Connectivity::LinkRestored));
        assert_eq!(connectivity(2104), None);
    }

    #[test]
    fn global_notices() {
        assert_eq!(
            global_action(&Notice::new(
                2104,
                "Market data farm connection is OK:usfarm"
            )),
            GlobalAction::Log
        );
        assert_eq!(
            global_action(&Notice::new(2105, "HMDS data farm connection is broken")),
            GlobalAction::Log
        );
        assert!(matches!(
            global_action(&Notice::new(
                10197,
                "No market data during competing live session"
            )),
            GlobalAction::Report(BackendError::Upstream { code: 10197, .. })
        ));
        assert!(matches!(
            global_action(&Notice::new(509, "Exception caught")),
            GlobalAction::Report(BackendError::Upstream { code: 509, .. })
        ));
    }

    #[test]
    fn readable_request_errors() {
        let e = upstream(&Notice::new(
            200,
            "No security definition has been found for the request",
        ));
        assert_eq!(
            e,
            BackendError::Upstream {
                code: 200,
                message: "no such contract at IB (check symbol and exchange) [No security \
                          definition has been found for the request]"
                    .into()
            }
        );
        let e = upstream(&Notice::new(
            162,
            "Historical Market Data Service error message:\nAPI historical data query cancelled: 1",
        ));
        assert_eq!(
            e,
            BackendError::Upstream {
                code: 162,
                message: "Historical Market Data Service error message: API historical data query cancelled: 1".into()
            }
        );
        assert!(matches!(
            upstream(&Notice::new(101, "Max number of tickers has been reached")),
            BackendError::Upstream { code: 101, message } if message.contains("line limit")
        ));
        let long = "x".repeat(1000);
        match upstream(&Notice::new(321, long)) {
            BackendError::Upstream { message, .. } => assert_eq!(message.chars().count(), 301),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            request_error(&TwsError::ConnectionLost),
            BackendError::NotConnected
        );
        assert_eq!(
            request_error(&TwsError::Invalid("x".into())),
            BackendError::InvalidRequest("x".into())
        );
    }

    #[test]
    fn connect_errors_are_explained() {
        let cfg = ConnectionConfig::default();
        let m = connect_message(&TwsError::ConnectFailed("refused".into()), &cfg);
        assert!(
            m.contains("127.0.0.1:7497") && m.contains("Enable ActiveX"),
            "{m}"
        );
        let m = connect_message(&TwsError::ClientIdInUse(1), &cfg);
        assert!(m.contains("Client id 1"), "{m}");
        let m = connect_message(&TwsError::PaperDisclaimer, &cfg);
        assert!(m.contains("disclaimer"), "{m}");
        let m = connect_message(&TwsError::Rejected("closed".into()), &cfg);
        assert!(m.contains("Trusted IPs"), "{m}");
        let m = connect_message(
            &TwsError::ServerVersion {
                required: 213,
                actual: 187,
                feature: "x".into(),
            },
            &cfg,
        );
        assert!(m.contains("187") && m.contains("213"), "{m}");
        assert!(!is_retryable(&TwsError::ServerVersion {
            required: 213,
            actual: 187,
            feature: String::new()
        }));
        assert!(is_retryable(&TwsError::PaperDisclaimer));
        assert!(is_retryable(&TwsError::ClientIdInUse(1)));
        assert!(is_retryable(&TwsError::ConnectFailed(String::new())));
    }
}

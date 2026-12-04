//! Instrument (contract) references.
//!
//! [`ContractRef`] mirrors the subset of IB's `Contract` (ibapi 3.x `contracts::Contract`) that the
//! workstation needs, so that increment 4 can map it 1:1:
//!
//! | ContractRef        | ibapi `Contract`                    |
//! |--------------------|-------------------------------------|
//! | `sec_type`         | `security_type` (`SecurityType`)    |
//! | `symbol`           | `symbol`                            |
//! | `exchange`         | `exchange`                          |
//! | `primary_exchange` | `primary_exchange`                  |
//! | `currency`         | `currency`                          |
//! | `expiry`           | `last_trade_date_or_contract_month` |
//! | `multiplier`       | `multiplier` (string in IB)         |
//! | `local_symbol`     | `local_symbol`                      |
//! | `con_id`           | `contract_id` (`i32`)               |

use std::fmt;

use jiff::civil::Date;
use serde::{Deserialize, Serialize};

/// Maximum accepted length of a symbol, exchange, currency or local symbol.
pub const MAX_FIELD_LEN: usize = 32;

/// Security type. Mirrors the IB security type codes we support.
///
/// Marked `#[non_exhaustive]`: options (`OPT`, M2) and possibly forex will be added later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SecType {
    /// Stock or ETF (`STK`).
    Stock,
    /// Dated future (`FUT`), requires an expiry.
    Future,
    /// Continuous future (`CONTFUT`), for charting only (IB builds the back-adjusted series).
    ContinuousFuture,
    /// Index (`IND`), not tradable, usually no volume.
    Index,
}

impl SecType {
    /// The IB wire code (`STK`, `FUT`, `CONTFUT`, `IND`).
    pub fn ib_code(self) -> &'static str {
        match self {
            SecType::Stock => "STK",
            SecType::Future => "FUT",
            SecType::ContinuousFuture => "CONTFUT",
            SecType::Index => "IND",
        }
    }

    /// Parses an IB wire code. Returns `None` for types not supported yet.
    pub fn from_ib_code(code: &str) -> Option<Self> {
        match code {
            "STK" => Some(SecType::Stock),
            "FUT" => Some(SecType::Future),
            "CONTFUT" => Some(SecType::ContinuousFuture),
            "IND" => Some(SecType::Index),
            _ => None,
        }
    }
}

impl fmt::Display for SecType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.ib_code())
    }
}

/// Errors from contract validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ContractError {
    #[error("symbol must not be empty")]
    EmptySymbol,
    #[error("field `{field}` is too long (max {MAX_FIELD_LEN} characters)")]
    FieldTooLong { field: &'static str },
    #[error("field `{field}` contains invalid characters")]
    InvalidCharacters { field: &'static str },
    #[error("invalid expiry `{0}` (expected YYYYMM or YYYYMMDD)")]
    InvalidExpiry(String),
    #[error("a dated future requires an expiry")]
    MissingExpiry,
    #[error("invalid multiplier `{0}`")]
    InvalidMultiplier(String),
}

/// A reference to an instrument, detailed enough to request data for it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContractRef {
    pub sec_type: SecType,
    /// Underlying symbol, e.g. `AAPL`, `ES`, `SPX`.
    pub symbol: String,
    /// Destination exchange, e.g. `SMART`, `CME`, `CBOE`.
    pub exchange: String,
    /// Primary listing exchange for SMART-routed stocks, e.g. `NASDAQ`, `NYSE`, `ARCA`.
    pub primary_exchange: Option<String>,
    /// Currency, e.g. `USD`.
    pub currency: String,
    /// Contract month `YYYYMM` or last trading day `YYYYMMDD` (IB `lastTradeDateOrContractMonth`).
    pub expiry: Option<String>,
    /// Contract multiplier as a decimal string, as IB sends it (e.g. `"50"`).
    pub multiplier: Option<String>,
    /// Exchange-local symbol, e.g. `ESZ6`.
    pub local_symbol: Option<String>,
    /// IB contract id, once known (from a contract-details lookup).
    pub con_id: Option<i32>,
}

impl ContractRef {
    /// A SMART-routed US stock or ETF.
    pub fn stock(symbol: impl Into<String>, primary_exchange: impl Into<String>) -> Self {
        Self {
            sec_type: SecType::Stock,
            symbol: symbol.into(),
            exchange: "SMART".into(),
            primary_exchange: Some(primary_exchange.into()),
            currency: "USD".into(),
            expiry: None,
            multiplier: None,
            local_symbol: None,
            con_id: None,
        }
    }

    /// A dated future. `expiry` is `YYYYMM` or `YYYYMMDD`.
    pub fn future(
        symbol: impl Into<String>,
        exchange: impl Into<String>,
        expiry: impl Into<String>,
        multiplier: impl Into<String>,
    ) -> Result<Self, ContractError> {
        let c = Self {
            sec_type: SecType::Future,
            symbol: symbol.into(),
            exchange: exchange.into(),
            primary_exchange: None,
            currency: "USD".into(),
            expiry: Some(expiry.into()),
            multiplier: Some(multiplier.into()),
            local_symbol: None,
            con_id: None,
        };
        c.validate()?;
        Ok(c)
    }

    /// A continuous future (charting only).
    pub fn continuous_future(symbol: impl Into<String>, exchange: impl Into<String>) -> Self {
        Self {
            sec_type: SecType::ContinuousFuture,
            symbol: symbol.into(),
            exchange: exchange.into(),
            primary_exchange: None,
            currency: "USD".into(),
            expiry: None,
            multiplier: None,
            local_symbol: None,
            con_id: None,
        }
    }

    /// An index, e.g. `SPX` on `CBOE`.
    pub fn index(symbol: impl Into<String>, exchange: impl Into<String>) -> Self {
        Self {
            sec_type: SecType::Index,
            symbol: symbol.into(),
            exchange: exchange.into(),
            primary_exchange: None,
            currency: "USD".into(),
            expiry: None,
            multiplier: None,
            local_symbol: None,
            con_id: None,
        }
    }

    /// Checks field lengths, characters, expiry format and multiplier.
    pub fn validate(&self) -> Result<(), ContractError> {
        if self.symbol.trim().is_empty() {
            return Err(ContractError::EmptySymbol);
        }
        check_field("symbol", &self.symbol)?;
        check_field("exchange", &self.exchange)?;
        check_field("currency", &self.currency)?;
        if let Some(p) = &self.primary_exchange {
            check_field("primary_exchange", p)?;
        }
        if let Some(l) = &self.local_symbol {
            check_field("local_symbol", l)?;
        }
        match (&self.expiry, self.sec_type) {
            (Some(e), _) => {
                parse_expiry(e)?;
            }
            (None, SecType::Future) => return Err(ContractError::MissingExpiry),
            (None, _) => {}
        }
        if let Some(m) = &self.multiplier {
            // Length first: the multiplier is otherwise only parsed, so a huge string of digits
            // (from a damaged layout or database) would pass and be echoed in errors.
            if m.len() > MAX_FIELD_LEN {
                return Err(ContractError::FieldTooLong {
                    field: "multiplier",
                });
            }
            if self.multiplier_value().is_none() {
                return Err(ContractError::InvalidMultiplier(m.clone()));
            }
        }
        Ok(())
    }

    /// The multiplier as a number, if present and valid (finite and > 0).
    pub fn multiplier_value(&self) -> Option<f64> {
        let v: f64 = self.multiplier.as_deref()?.trim().parse().ok()?;
        (v.is_finite() && v > 0.0).then_some(v)
    }

    /// The expiry as a date: the last trading day for `YYYYMMDD`, the first of the month for
    /// `YYYYMM`.
    pub fn expiry_date(&self) -> Option<Date> {
        parse_expiry(self.expiry.as_deref()?).ok()
    }

    /// The identity used to share market-data lines between subscribers.
    pub fn key(&self) -> ContractKey {
        match self.con_id {
            Some(id) => ContractKey::ConId(id),
            None => ContractKey::Spec {
                sec_type: self.sec_type,
                symbol: self.symbol.to_ascii_uppercase(),
                exchange: self.exchange.to_ascii_uppercase(),
                currency: self.currency.to_ascii_uppercase(),
                expiry: self.expiry.clone(),
            },
        }
    }

    /// A short human-readable name: `AAPL`, `ES 202612`, `ES (cont.)`, `SPX`.
    pub fn display_name(&self) -> String {
        match self.sec_type {
            SecType::Future => match (&self.local_symbol, &self.expiry) {
                (Some(l), _) => l.clone(),
                (None, Some(e)) => format!("{} {}", self.symbol, e),
                (None, None) => self.symbol.clone(),
            },
            SecType::ContinuousFuture => format!("{} (cont.)", self.symbol),
            SecType::Stock | SecType::Index => self.symbol.clone(),
        }
    }
}

impl fmt::Display for ContractRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} @{}",
            self.display_name(),
            self.sec_type,
            self.exchange
        )
    }
}

fn check_field(field: &'static str, value: &str) -> Result<(), ContractError> {
    if value.len() > MAX_FIELD_LEN {
        return Err(ContractError::FieldTooLong { field });
    }
    let ok = value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ' ' | '-' | '/' | '_' | '&'));
    if ok {
        Ok(())
    } else {
        Err(ContractError::InvalidCharacters { field })
    }
}

fn parse_expiry(s: &str) -> Result<Date, ContractError> {
    let err = || ContractError::InvalidExpiry(s.chars().take(MAX_FIELD_LEN).collect());
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(err());
    }
    match s.len() {
        6 => crate::time::parse_yyyymmdd(&format!("{s}01")).ok_or_else(err),
        8 => crate::time::parse_yyyymmdd(s).ok_or_else(err),
        _ => Err(err()),
    }
}

/// Identity of a contract for line sharing: the IB conId when known, else the defining fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ContractKey {
    ConId(i32),
    Spec {
        sec_type: SecType,
        symbol: String,
        exchange: String,
        currency: String,
        expiry: Option<String>,
    },
}

/// A contract search result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContractDescription {
    pub contract: ContractRef,
    /// Human-readable name, e.g. `APPLE INC`.
    pub description: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sec_type_round_trips_ib_codes() {
        for t in [
            SecType::Stock,
            SecType::Future,
            SecType::ContinuousFuture,
            SecType::Index,
        ] {
            assert_eq!(SecType::from_ib_code(t.ib_code()), Some(t));
        }
        assert_eq!(SecType::from_ib_code("OPT"), None);
    }

    #[test]
    fn stock_defaults_to_smart_usd() {
        let c = ContractRef::stock("AAPL", "NASDAQ");
        assert_eq!(c.exchange, "SMART");
        assert_eq!(c.currency, "USD");
        assert!(c.validate().is_ok());
        assert_eq!(c.display_name(), "AAPL");
    }

    #[test]
    fn future_requires_valid_expiry() {
        assert!(ContractRef::future("ES", "CME", "202612", "50").is_ok());
        assert!(ContractRef::future("ES", "CME", "20261218", "50").is_ok());
        assert!(matches!(
            ContractRef::future("ES", "CME", "2026", "50"),
            Err(ContractError::InvalidExpiry(_))
        ));
        assert!(matches!(
            ContractRef::future("ES", "CME", "202613", "50"),
            Err(ContractError::InvalidExpiry(_))
        ));
        assert!(matches!(
            ContractRef::future("ES", "CME", "202612", "abc"),
            Err(ContractError::InvalidMultiplier(_))
        ));
        let mut c = ContractRef::continuous_future("ES", "CME");
        c.sec_type = SecType::Future;
        assert_eq!(c.validate(), Err(ContractError::MissingExpiry));
    }

    #[test]
    fn validation_rejects_bad_fields() {
        let mut c = ContractRef::stock("", "NASDAQ");
        assert_eq!(c.validate(), Err(ContractError::EmptySymbol));
        c.symbol = "A".repeat(MAX_FIELD_LEN + 1);
        assert!(matches!(
            c.validate(),
            Err(ContractError::FieldTooLong { .. })
        ));
        c.symbol = "AA\nPL".into();
        assert!(matches!(
            c.validate(),
            Err(ContractError::InvalidCharacters { .. })
        ));
        c.symbol = "BRK B".into();
        assert!(c.validate().is_ok());
        // The multiplier is length-checked too, even when it parses.
        let mut es = ContractRef::future("ES", "CME", "202612", "50").unwrap();
        es.multiplier = Some(format!("{}50", "0".repeat(MAX_FIELD_LEN)));
        assert_eq!(
            es.validate(),
            Err(ContractError::FieldTooLong {
                field: "multiplier"
            })
        );
    }

    #[test]
    fn key_prefers_con_id_and_is_case_insensitive() {
        let a = ContractRef::stock("aapl", "NASDAQ");
        let b = ContractRef::stock("AAPL", "NASDAQ");
        assert_eq!(a.key(), b.key());
        let mut c = b.clone();
        c.con_id = Some(265598);
        assert_eq!(c.key(), ContractKey::ConId(265598));
    }

    #[test]
    fn multiplier_and_expiry_helpers() {
        let c = ContractRef::future("ES", "CME", "202612", "50").unwrap();
        assert_eq!(c.multiplier_value(), Some(50.0));
        assert_eq!(c.expiry_date(), Date::new(2026, 12, 1).ok());
        assert_eq!(c.display_name(), "ES 202612");
        assert_eq!(
            ContractRef::continuous_future("ES", "CME").display_name(),
            "ES (cont.)"
        );
    }
}

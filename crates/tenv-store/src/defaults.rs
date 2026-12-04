//! The watchlist created on first start.

use tenv_core::ContractRef;

use crate::watchlist::WatchlistItem;

/// Name of the default watchlist.
pub const DEFAULT_WATCHLIST_NAME: &str = "Default";

/// (section, [(symbol, primary exchange)]) of the default list's stocks and ETFs.
const STOCK_SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "Tech",
        &[
            ("AAPL", "NASDAQ"),
            ("MSFT", "NASDAQ"),
            ("NVDA", "NASDAQ"),
            ("GOOGL", "NASDAQ"),
            ("AMZN", "NASDAQ"),
            ("META", "NASDAQ"),
            ("AMD", "NASDAQ"),
        ],
    ),
    (
        "Energy",
        &[("XOM", "NYSE"), ("CVX", "NYSE"), ("XLE", "ARCA")],
    ),
    (
        "Healthcare",
        &[
            ("UNH", "NYSE"),
            ("LLY", "NYSE"),
            ("JNJ", "NYSE"),
            ("XLV", "ARCA"),
        ],
    ),
    (
        "Financials",
        &[("JPM", "NYSE"), ("GS", "NYSE"), ("XLF", "ARCA")],
    ),
    (
        "Consumer staples",
        &[
            ("PG", "NYSE"),
            ("KO", "NYSE"),
            ("WMT", "NYSE"),
            ("COST", "NASDAQ"),
            ("XLP", "ARCA"),
        ],
    ),
    // Crypto proxies: no direct crypto instruments yet (owner decision for M1).
    (
        "Crypto",
        &[("IBIT", "NASDAQ"), ("COIN", "NASDAQ"), ("MSTR", "NASDAQ")],
    ),
];

/// Continuous futures (symbol, exchange).
const FUTURES: &[(&str, &str)] = &[
    ("ES", "CME"),
    ("NQ", "CME"),
    ("CL", "NYMEX"),
    ("GC", "COMEX"),
];

fn section(name: &str) -> WatchlistItem {
    WatchlistItem::Section(name.to_owned())
}

/// The items of the default watchlist: market ETFs and VIX, then themed sections of large caps
/// and sector ETFs, then continuous futures.
pub fn default_watchlist() -> Vec<WatchlistItem> {
    let mut items = vec![section("Market")];
    for (sym, primary) in [
        ("SPY", "ARCA"),
        ("QQQ", "NASDAQ"),
        ("IWM", "ARCA"),
        ("DIA", "ARCA"),
    ] {
        items.push(WatchlistItem::Symbol(ContractRef::stock(sym, primary)));
    }
    items.push(WatchlistItem::Symbol(ContractRef::index("VIX", "CBOE")));
    for (name, symbols) in STOCK_SECTIONS {
        items.push(section(name));
        items.extend(
            symbols
                .iter()
                .map(|(s, p)| WatchlistItem::Symbol(ContractRef::stock(*s, *p))),
        );
    }
    items.push(section("Futures"));
    items.extend(
        FUTURES
            .iter()
            .map(|(s, e)| WatchlistItem::Symbol(ContractRef::continuous_future(*s, *e))),
    );
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_list_is_valid_and_unique() {
        let items = default_watchlist();
        let mut keys = Vec::new();
        for item in &items {
            match item {
                WatchlistItem::Symbol(c) => {
                    assert!(c.validate().is_ok(), "{c}");
                    assert!(!keys.contains(&c.key()), "duplicate {c}");
                    keys.push(c.key());
                }
                WatchlistItem::Section(s) => assert!(crate::validate_name(s).is_ok()),
            }
        }
        assert_eq!(keys.len(), 5 + 7 + 3 + 4 + 3 + 5 + 3 + 4);
        assert_eq!(items.len(), keys.len() + 8);
    }
}

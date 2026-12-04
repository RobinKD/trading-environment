//! The fixed, searchable instrument universe of the mock.

use std::sync::Arc;

use jiff::civil::Date;
use tenv_core::{ContractDescription, ContractRef, SecType, SessionSchedule};

/// Maximum accepted search pattern length.
pub const MAX_PATTERN_LEN: usize = 64;
/// Maximum number of search results.
pub const MAX_RESULTS: usize = 25;

/// A mock instrument and the parameters of its synthetic price process.
#[derive(Debug, Clone)]
pub struct Instrument {
    pub contract: ContractRef,
    pub description: String,
    /// Instruments with the same key share one price path (a future and its CONTFUT).
    pub path_key: String,
    /// Price level around 2025-01-02 (the path is normalized to it).
    pub anchor_price: f64,
    pub annual_vol: f64,
    /// Daily pull of the log price back towards the anchor level (keeps decades of history
    /// plausible).
    pub mean_reversion: f64,
    /// Average daily volume; 0 for indices.
    pub daily_volume: f64,
    pub tick_size: f64,
    pub schedule: Arc<SessionSchedule>,
}

impl Instrument {
    pub fn has_volume(&self) -> bool {
        self.daily_volume > 0.0
    }
}

/// The mock's instrument list.
#[derive(Debug, Clone)]
pub struct Universe {
    instruments: Vec<Instrument>,
}

struct Spec {
    sym: &'static str,
    desc: &'static str,
    price: f64,
    vol: f64,
    adv: f64,
}

const STOCKS: &[(Spec, &str)] = &[
    (
        Spec {
            sym: "AAPL",
            desc: "APPLE INC",
            price: 243.0,
            vol: 0.28,
            adv: 50e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "MSFT",
            desc: "MICROSOFT CORP",
            price: 420.0,
            vol: 0.25,
            adv: 20e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "NVDA",
            desc: "NVIDIA CORP",
            price: 138.0,
            vol: 0.50,
            adv: 250e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "AMZN",
            desc: "AMAZON.COM INC",
            price: 220.0,
            vol: 0.32,
            adv: 40e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "GOOGL",
            desc: "ALPHABET INC-CL A",
            price: 190.0,
            vol: 0.30,
            adv: 30e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "META",
            desc: "META PLATFORMS INC-CLASS A",
            price: 600.0,
            vol: 0.38,
            adv: 15e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "TSLA",
            desc: "TESLA INC",
            price: 380.0,
            vol: 0.60,
            adv: 90e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "AMD",
            desc: "ADVANCED MICRO DEVICES",
            price: 120.0,
            vol: 0.50,
            adv: 45e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "JPM",
            desc: "JPMORGAN CHASE & CO",
            price: 240.0,
            vol: 0.22,
            adv: 9e6,
        },
        "NYSE",
    ),
    (
        Spec {
            sym: "SPY",
            desc: "SPDR S&P 500 ETF TRUST",
            price: 585.0,
            vol: 0.16,
            adv: 60e6,
        },
        "ARCA",
    ),
    (
        Spec {
            sym: "QQQ",
            desc: "INVESCO QQQ TRUST SERIES 1",
            price: 510.0,
            vol: 0.20,
            adv: 35e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "IWM",
            desc: "ISHARES RUSSELL 2000 ETF",
            price: 220.0,
            vol: 0.22,
            adv: 30e6,
        },
        "ARCA",
    ),
    (
        Spec {
            sym: "DIA",
            desc: "SPDR DOW JONES INDUSTRIAL AVERAGE",
            price: 425.0,
            vol: 0.15,
            adv: 3e6,
        },
        "ARCA",
    ),
];

/// (spec, exchange, multiplier, tick size, contract-month rule)
const FUTURES: &[(Spec, &str, &str, f64, MonthRule)] = &[
    (
        Spec {
            sym: "ES",
            desc: "E-mini S&P 500",
            price: 5900.0,
            vol: 0.17,
            adv: 1.5e6,
        },
        "CME",
        "50",
        0.25,
        MonthRule::Quarterly,
    ),
    (
        Spec {
            sym: "NQ",
            desc: "E-mini Nasdaq-100",
            price: 21000.0,
            vol: 0.22,
            adv: 6e5,
        },
        "CME",
        "20",
        0.25,
        MonthRule::Quarterly,
    ),
    (
        Spec {
            sym: "CL",
            desc: "Crude Oil (Light Sweet)",
            price: 73.0,
            vol: 0.35,
            adv: 3e5,
        },
        "NYMEX",
        "1000",
        0.01,
        MonthRule::Monthly,
    ),
    (
        Spec {
            sym: "GC",
            desc: "Gold",
            price: 2650.0,
            vol: 0.15,
            adv: 2e5,
        },
        "COMEX",
        "100",
        0.10,
        MonthRule::EvenMonths,
    ),
];

const INDICES: &[(Spec, &str)] = &[
    (
        Spec {
            sym: "SPX",
            desc: "S&P 500 Stock Index",
            price: 5870.0,
            vol: 0.16,
            adv: 0.0,
        },
        "CBOE",
    ),
    (
        Spec {
            sym: "NDX",
            desc: "NASDAQ 100 Stock Index",
            price: 21000.0,
            vol: 0.21,
            adv: 0.0,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "VIX",
            desc: "CBOE Volatility Index",
            price: 17.0,
            vol: 0.90,
            adv: 0.0,
        },
        "CBOE",
    ),
];

/// Stocks/ETFs added in increment 3 for the default watchlist (energy, healthcare, financials,
/// consumer staples, crypto proxies). They come after the indices so the instruments above keep
/// their positions and conIds, and with them their generated data.
const MORE_STOCKS: &[(Spec, &str)] = &[
    (
        Spec {
            sym: "XOM",
            desc: "EXXON MOBIL CORP",
            price: 110.0,
            vol: 0.25,
            adv: 1.5e7,
        },
        "NYSE",
    ),
    (
        Spec {
            sym: "CVX",
            desc: "CHEVRON CORP",
            price: 155.0,
            vol: 0.25,
            adv: 8e6,
        },
        "NYSE",
    ),
    (
        Spec {
            sym: "XLE",
            desc: "ENERGY SELECT SECTOR SPDR",
            price: 90.0,
            vol: 0.24,
            adv: 1.5e7,
        },
        "ARCA",
    ),
    (
        Spec {
            sym: "UNH",
            desc: "UNITEDHEALTH GROUP INC",
            price: 520.0,
            vol: 0.28,
            adv: 4e6,
        },
        "NYSE",
    ),
    (
        Spec {
            sym: "LLY",
            desc: "ELI LILLY & CO",
            price: 780.0,
            vol: 0.32,
            adv: 3e6,
        },
        "NYSE",
    ),
    (
        Spec {
            sym: "JNJ",
            desc: "JOHNSON & JOHNSON",
            price: 155.0,
            vol: 0.17,
            adv: 7e6,
        },
        "NYSE",
    ),
    (
        Spec {
            sym: "XLV",
            desc: "HEALTH CARE SELECT SECTOR SPDR",
            price: 145.0,
            vol: 0.14,
            adv: 8e6,
        },
        "ARCA",
    ),
    (
        Spec {
            sym: "GS",
            desc: "GOLDMAN SACHS GROUP INC",
            price: 570.0,
            vol: 0.28,
            adv: 2.5e6,
        },
        "NYSE",
    ),
    (
        Spec {
            sym: "XLF",
            desc: "FINANCIAL SELECT SECTOR SPDR",
            price: 48.0,
            vol: 0.18,
            adv: 4e7,
        },
        "ARCA",
    ),
    (
        Spec {
            sym: "PG",
            desc: "PROCTER & GAMBLE CO",
            price: 170.0,
            vol: 0.16,
            adv: 7e6,
        },
        "NYSE",
    ),
    (
        Spec {
            sym: "KO",
            desc: "COCA-COLA CO",
            price: 63.0,
            vol: 0.15,
            adv: 1.3e7,
        },
        "NYSE",
    ),
    (
        Spec {
            sym: "WMT",
            desc: "WALMART INC",
            price: 90.0,
            vol: 0.2,
            adv: 1.8e7,
        },
        "NYSE",
    ),
    (
        Spec {
            sym: "COST",
            desc: "COSTCO WHOLESALE CORP",
            price: 920.0,
            vol: 0.22,
            adv: 2e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "XLP",
            desc: "CONSUMER STAPLES SELECT SECTOR SPDR",
            price: 80.0,
            vol: 0.12,
            adv: 1e7,
        },
        "ARCA",
    ),
    (
        Spec {
            sym: "IBIT",
            desc: "ISHARES BITCOIN TRUST ETF",
            price: 55.0,
            vol: 0.55,
            adv: 4e7,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "COIN",
            desc: "COINBASE GLOBAL INC-CLASS A",
            price: 270.0,
            vol: 0.8,
            adv: 9e6,
        },
        "NASDAQ",
    ),
    (
        Spec {
            sym: "MSTR",
            desc: "MICROSTRATEGY INC-CL A",
            price: 350.0,
            vol: 1.0,
            adv: 2e7,
        },
        "NASDAQ",
    ),
];

#[derive(Debug, Clone, Copy)]
enum MonthRule {
    Quarterly,
    Monthly,
    EvenMonths,
}

const MONTH_CODES: [char; 12] = ['F', 'G', 'H', 'J', 'K', 'M', 'N', 'Q', 'U', 'V', 'X', 'Z'];

/// Approximate front contract month (year, month) for `today` (ignores exact roll dates).
fn front_month(today: Date, rule: MonthRule) -> (i32, u32) {
    let (mut y, mut m) = (
        i32::from(today.year()),
        u32::try_from(today.month()).unwrap_or(1),
    );
    let roll_day = match rule {
        MonthRule::Quarterly => 15,
        MonthRule::Monthly | MonthRule::EvenMonths => 20,
    };
    if let MonthRule::Monthly = rule {
        // CL expires in the month before delivery: the front is next month (or the one after).
        m += if today.day() < roll_day { 1 } else { 2 };
    } else if today.day() >= roll_day {
        m += 1;
    }
    loop {
        if m > 12 {
            m -= 12;
            y += 1;
        }
        let ok = match rule {
            MonthRule::Quarterly => m % 3 == 0,
            MonthRule::EvenMonths => m % 2 == 0,
            MonthRule::Monthly => true,
        };
        if ok {
            return (y, m);
        }
        m += 1;
    }
}

impl Universe {
    /// The standard mock universe: 13 stocks/ETFs, 4 futures (front month + CONTFUT each),
    /// 3 indices and 17 more stocks/ETFs (appended last so earlier conIds never change). Futures front months are derived from `today`. With `always_open`, every
    /// instrument trades 24×7 (handy for UI work on weekends).
    pub fn standard(today: Date, always_open: bool) -> Self {
        let sched = |c: &ContractRef| {
            Arc::new(if always_open {
                SessionSchedule::always_open()
            } else {
                SessionSchedule::default_for(c)
            })
        };
        let mut out = Vec::new();
        let mut next_id: i32 = 900_001;
        let mut push = |mut contract: ContractRef, spec: &Spec, tick: f64, reversion: f64| {
            contract.con_id = Some(next_id);
            next_id += 1;
            out.push(Instrument {
                schedule: sched(&contract),
                contract,
                description: spec.desc.into(),
                path_key: spec.sym.into(),
                anchor_price: spec.price,
                annual_vol: spec.vol,
                mean_reversion: reversion,
                daily_volume: spec.adv,
                tick_size: tick,
            });
        };
        for (spec, primary) in STOCKS {
            push(ContractRef::stock(spec.sym, *primary), spec, 0.01, 0.001);
        }
        for (spec, exchange, mult, tick, rule) in FUTURES {
            let (y, m) = front_month(today, *rule);
            let mut fut = ContractRef::continuous_future(spec.sym, *exchange);
            fut.sec_type = SecType::Future;
            fut.expiry = Some(format!("{y:04}{m:02}"));
            fut.multiplier = Some((*mult).into());
            fut.local_symbol = Some(format!(
                "{}{}{}",
                spec.sym,
                MONTH_CODES[(m - 1) as usize],
                y.rem_euclid(10)
            ));
            push(fut, spec, *tick, 0.001);
            let mut cont = ContractRef::continuous_future(spec.sym, *exchange);
            cont.multiplier = Some((*mult).into());
            push(cont, spec, *tick, 0.001);
        }
        for (spec, exchange) in INDICES {
            let reversion = if spec.sym == "VIX" { 0.03 } else { 0.001 };
            push(
                ContractRef::index(spec.sym, *exchange),
                spec,
                0.01,
                reversion,
            );
        }
        for (spec, primary) in MORE_STOCKS {
            push(ContractRef::stock(spec.sym, *primary), spec, 0.01, 0.001);
        }
        Self { instruments: out }
    }

    pub fn instruments(&self) -> &[Instrument] {
        &self.instruments
    }

    pub fn get(&self, index: usize) -> Option<&Instrument> {
        self.instruments.get(index)
    }

    /// Case-insensitive search: exact symbol, then symbol prefix, then symbol substring, then
    /// description substring. Empty or over-long patterns return nothing.
    pub fn search(&self, pattern: &str) -> Vec<ContractDescription> {
        let p = pattern.trim();
        if p.is_empty() || p.len() > MAX_PATTERN_LEN {
            return Vec::new();
        }
        let p = p.to_ascii_uppercase();
        let mut scored: Vec<(u8, usize)> = self
            .instruments
            .iter()
            .enumerate()
            .filter_map(|(i, inst)| {
                let sym = inst.contract.symbol.to_ascii_uppercase();
                let rank = if sym == p {
                    0
                } else if sym.starts_with(&p) {
                    1
                } else if sym.contains(&p) {
                    2
                } else if inst.description.to_ascii_uppercase().contains(&p) {
                    3
                } else {
                    return None;
                };
                Some((rank, i))
            })
            .collect();
        scored.sort_unstable();
        scored
            .into_iter()
            .take(MAX_RESULTS)
            .map(|(_, i)| ContractDescription {
                contract: self.instruments[i].contract.clone(),
                description: self.instruments[i].description.clone(),
            })
            .collect()
    }

    /// Finds the instrument a contract reference denotes: by conId when given, else by security
    /// type + symbol (+ expiry for dated futures, when given).
    pub fn resolve(&self, c: &ContractRef) -> Option<usize> {
        if let Some(id) = c.con_id {
            return self
                .instruments
                .iter()
                .position(|i| i.contract.con_id == Some(id));
        }
        self.instruments.iter().position(|i| {
            i.contract.sec_type == c.sec_type
                && i.contract.symbol.eq_ignore_ascii_case(&c.symbol)
                && (c.sec_type != SecType::Future
                    || c.expiry.is_none()
                    || i.contract.expiry == c.expiry)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn universe() -> Universe {
        Universe::standard(Date::new(2026, 12, 2).unwrap(), false)
    }

    #[test]
    fn contracts_are_valid_and_ids_unique() {
        let u = universe();
        let mut ids: Vec<i32> = u
            .instruments()
            .iter()
            .map(|i| {
                assert!(i.contract.validate().is_ok(), "{}", i.contract);
                i.contract.con_id.unwrap()
            })
            .collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), u.instruments().len());
        assert_eq!(u.instruments().len(), 13 + 8 + 3 + 17);
        // The original instruments keep their conIds (layouts and caches refer to them).
        let id = |sym: &str| {
            u.instruments()
                .iter()
                .find(|i| i.contract.symbol == sym)
                .and_then(|i| i.contract.con_id)
        };
        assert_eq!(id("AAPL"), Some(900_001));
        assert_eq!(id("VIX"), Some(900_024));
        assert_eq!(id("XOM"), Some(900_025));
    }

    #[test]
    fn front_months() {
        let d = |y, m, dd| Date::new(y, m, dd).unwrap();
        assert_eq!(
            front_month(d(2026, 12, 2), MonthRule::Quarterly),
            (2026, 12)
        );
        assert_eq!(
            front_month(d(2026, 12, 20), MonthRule::Quarterly),
            (2027, 3)
        );
        assert_eq!(front_month(d(2026, 12, 2), MonthRule::Monthly), (2027, 1));
        assert_eq!(front_month(d(2026, 12, 22), MonthRule::Monthly), (2027, 2));
        assert_eq!(
            front_month(d(2026, 12, 2), MonthRule::EvenMonths),
            (2026, 12)
        );
        assert_eq!(
            front_month(d(2026, 11, 2), MonthRule::EvenMonths),
            (2026, 12)
        );
        let u = universe();
        let es = &u.instruments()[u
            .resolve(&ContractRef {
                expiry: None,
                ..ContractRef::future("ES", "CME", "202612", "50").unwrap()
            })
            .unwrap()];
        assert_eq!(es.contract.local_symbol.as_deref(), Some("ESZ6"));
    }

    #[test]
    fn search_ranks_and_is_case_insensitive() {
        let u = universe();
        let r = u.search("es");
        assert_eq!(r[0].contract.symbol, "ES");
        assert_eq!(r[1].contract.symbol, "ES");
        let syms: Vec<_> = u
            .search("a")
            .iter()
            .map(|d| d.contract.symbol.clone())
            .collect();
        assert_eq!(syms[0], "AAPL"); // prefix match before substring
        assert!(syms.contains(&"NVDA".to_string()));
        let r = u.search("apple");
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].contract.symbol, "AAPL");
        assert!(u.search("").is_empty());
        assert!(u.search("   ").is_empty());
        assert!(u.search(&"X".repeat(MAX_PATTERN_LEN + 1)).is_empty());
        assert!(u.search("zzzz").is_empty());
        assert_eq!(u.search("spx")[0].contract.sec_type, SecType::Index);
    }

    #[test]
    fn resolve_by_con_id_and_spec() {
        let u = universe();
        let aapl = u.resolve(&ContractRef::stock("aapl", "NASDAQ")).unwrap();
        let by_id = u
            .resolve(&ContractRef {
                con_id: u.instruments()[aapl].contract.con_id,
                ..ContractRef::stock("whatever", "X")
            })
            .unwrap();
        assert_eq!(aapl, by_id);
        assert!(u.resolve(&ContractRef::stock("NOPE", "NASDAQ")).is_none());
        let wrong_month = ContractRef::future("ES", "CME", "203003", "50").unwrap();
        assert!(u.resolve(&wrong_month).is_none());
        let cont = u
            .resolve(&ContractRef::continuous_future("ES", "CME"))
            .unwrap();
        assert_eq!(
            u.instruments()[cont].contract.sec_type,
            SecType::ContinuousFuture
        );
    }
}

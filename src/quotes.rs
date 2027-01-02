//! The newest price of each symbol that somebody holds or watches. A reader sees by its time how old it is.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    ops::Bound::{Excluded, Included},
    path::Path,
};

use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    http::{Ask, at_once},
    portfolio::{self, Portfolio},
    sources::yahoo::{self, Found},
    store::Store,
};

const FILE: &str = "quotes.json";
/// No exchange is closed for so many days in a row, so the answer has the closing price before the newest one.
const EARLIER: i64 = 14;
/// The run fails if a larger share of the symbols has no quote.
const TOLERATED: f64 = 0.05;
/// A move of more than this fraction of the previous price is marked.
const OFF: f64 = 0.4;

#[derive(Serialize, Deserialize)]
pub struct Quotes {
    run: String,
    pub written_at: Timestamp,
    quotes: BTreeMap<String, Quote>,
    missing: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
struct Quote {
    last: f64,
    /// When that was.
    at: Timestamp,
    /// The exchange's own day.
    day: Date,
    open: Option<f64>,
    /// The closing price of the session before, in today's shares.
    previous: f64,
    previous_day: Date,
    currency: Option<String>,
    /// Whether it is off by many times, from the day before or from its file's close.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    suspect: bool,
}

pub fn newest(store: &Store) -> Result<Option<Quotes>, String> {
    store.read_json(FILE)
}

pub fn collect(
    ask: &dyn Ask,
    store: &Store,
    portfolio: &Portfolio,
    now: Timestamp,
    today: Date,
    run: &str,
) -> Result<(), String> {
    newest(store)?;
    let symbols: Vec<&String> = portfolio.home.iter().chain(&portfolio.abroad).collect();
    let quotes = ask_all(ask, store, &symbols, now, today, run)?;
    store.write(FILE, quotes.file()?.into())?;
    quotes.enough()
}

/// The same for the symbols in the JSON list `names`, written to `out` once all of them are there. For a reader that needs
/// prices of now and can't wait for the job. The store stays as it is.
pub fn now(
    ask: &dyn Ask,
    store: &Store,
    names: &Path,
    now: Timestamp,
    today: Date,
    run: &str,
    mut out: impl Write,
) -> Result<(), String> {
    let list = fs::read(names).map_err(|e| format!("the list of names can't be read: {}", e.kind()))?;
    let list: BTreeSet<String> =
        serde_json::from_slice(&list).map_err(|_| "the list of names is no JSON list of texts")?;
    // The log names symbols, and whatever else is in the list doesn't belong there.
    if !list.iter().all(|name| is_symbol(name)) {
        return Err("a name in the list is no symbol".into());
    }
    let quotes = ask_all(ask, store, &list.iter().collect::<Vec<_>>(), now, today, run)?;
    out.write_all(&quotes.file()?)
        .and_then(|()| out.flush())
        .map_err(|e| format!("the quotes can't be written: {}", e.kind()))?;
    quotes.enough()
}

/// Such as `BRK-B`, `NESN.SW`, `^VIX` or `EURUSD=X`.
fn is_symbol(name: &str) -> bool {
    let known = |of: u8| of.is_ascii_uppercase() || of.is_ascii_digit() || b".-^=".contains(&of);
    (1..=12).contains(&name.len()) && name.bytes().all(known)
}

fn ask_all(
    ask: &dyn Ask,
    store: &Store,
    symbols: &[&String],
    now: Timestamp,
    today: Date,
    run: &str,
) -> Result<Quotes, String> {
    let since = today.saturating_sub(EARLIER.days());
    let mut quotes = Quotes {
        run: run.into(),
        written_at: now,
        quotes: BTreeMap::new(),
        missing: BTreeSet::new(),
    };
    for (symbol, answer) in at_once(symbols, |symbol| {
        ((*symbol).clone(), yahoo::bars(ask, symbol, since, today))
    }) {
        match answer.map(|found| quote(found, store, &symbol)) {
            Ok(Some(quote)) => _ = quotes.quotes.insert(symbol, quote),
            other => {
                warn!(symbol, fault = other.err().map(|e| e.to_string()), "no quote");
                quotes.missing.insert(symbol);
            }
        }
    }
    if quotes.quotes.is_empty() {
        return Err("there are no quotes at all, so the last ones stay".into());
    }
    Ok(quotes)
}

impl Quotes {
    fn file(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(self).map_err(|e| e.to_string())
    }

    fn enough(&self) -> Result<(), String> {
        let (found, missing) = (self.quotes.len(), self.missing.len());
        let suspect = self.quotes.values().filter(|quote| quote.suspect).count();
        info!(found, missing, suspect, "quotes");
        let all = found + missing;
        if missing as f64 > all as f64 * TOLERATED {
            return Err(format!("{missing} of {all} symbols have no quote"));
        }
        Ok(())
    }
}

fn quote(found: Found, store: &Store, symbol: &str) -> Option<Quote> {
    let (day, at, last) = found.newest?;
    let (previous_day, previous) = found.bars.range(..day).next_back()?;
    let (previous_day, previous) = (*previous_day, previous.close);
    let earlier = match portfolio::closing(store, symbol, previous_day, found.currency.as_deref()) {
        Ok(close) => close,
        Err(_) => {
            warn!(symbol, "can't read its portfolio file");
            None
        }
    };
    // Allow one rounding step at either limit: 4.20 / 3.00 rounds just above 1.4.
    let limits = (1.0 - OFF).next_down()..=(1.0 + OFF).next_up();
    let suspect = !limits.contains(&(last / previous))
        || earlier.is_some_and(|close| {
            // The file has the price as it was traded, while `previous` is in today's shares.
            let times: f64 = found
                .splits
                .range((Excluded(previous_day), Included(day)))
                .map(|(_, split)| split.factors().0)
                .product();
            let close = close * times;
            previous < close / 2.0 || previous > close * 2.0
        });
    Some(Quote {
        last,
        at,
        day,
        open: found.bars.get(&day).and_then(|bar| bar.open),
        previous,
        previous_day,
        currency: found.currency,
        suspect,
    })
}

#[cfg(test)]
mod tests {
    use arrow::array::{Array, Float32Array, Float64Array};
    use serde_json::{Value, json};

    use super::*;
    use crate::{fake::*, http::Fault};

    fn save_close(store: &Store, symbol: &str, currency: &str, close: impl Array + 'static) {
        use std::sync::Arc;

        use arrow::{
            array::{ArrayRef, Date32Array, RecordBatch, StringArray},
            datatypes::{Field, Schema},
        };

        use crate::bar::{day_number, parquet};

        let none = || Arc::new(Float64Array::new_null(1)) as ArrayRef;
        let columns: Vec<ArrayRef> = vec![
            Arc::new(Date32Array::from(vec![day_number(FRIDAY)])),
            Arc::new(close),
            none(),
            none(),
            none(),
            Arc::new(StringArray::from(vec!["polygon"])),
        ];
        let nullable = [false, false, true, true, true, false];
        let names = ["day", "close", "dividend", "split", "spin_off", "source"];
        let fields = names
            .into_iter()
            .zip(nullable)
            .zip(&columns)
            .map(|((name, nullable), column)| Field::new(name, column.data_type().clone(), nullable))
            .collect::<Vec<_>>();
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap();
        let about = json!({
            "run": "test",
            "written_at": Timestamp::UNIX_EPOCH,
            "currency": currency,
            "first": FRIDAY,
            "last": FRIDAY,
        });
        let file = parquet(&batch, &about.to_string()).unwrap();
        store.write(&format!("portfolio/{symbol}.parquet"), file).unwrap();
    }

    #[test]
    fn pence_written_as_pounds_is_suspect() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        save_close(&store, "AAA.L", "GBP", Float64Array::from(vec![2.0]));
        let portfolio = Portfolio {
            home: BTreeSet::new(),
            abroad: ["AAA.L".to_owned()].into(),
        };
        let answer = |url: &str| -> Result<Value, Fault> {
            assert!(url.contains("AAA.L"));
            let mut answer = yahoo_answer(&[(FRIDAY, 200.0), (MONDAY, 210.0)], json!({}));
            let meta = &mut answer["chart"]["result"][0]["meta"];
            meta["regularMarketPrice"] = json!(211.0);
            meta["regularMarketTime"] = json!(opening(MONDAY));
            meta["currency"] = json!("GBP");
            Ok(answer)
        };
        collect(
            &Fake(&answer),
            &store,
            &portfolio,
            Timestamp::UNIX_EPOCH,
            MONDAY,
            "test",
        )
        .unwrap();
        let quotes = newest(&store).unwrap().unwrap();
        assert!(quotes.quotes["AAA.L"].suspect);
    }

    #[test]
    fn a_jump_of_41_percent_is_suspect_and_one_of_39_is_not() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let portfolio = Portfolio {
            home: ["UP".to_owned(), "DOWN".to_owned(), "LIMIT".to_owned()].into(),
            abroad: BTreeSet::new(),
        };
        let answer = |url: &str| -> Result<Value, Fault> {
            let (previous, last) = if url.contains("/UP") {
                (100.0, 141.0)
            } else if url.contains("/LIMIT") {
                (3.0, 4.2)
            } else {
                (100.0, 139.0)
            };
            let mut answer = yahoo_answer(&[(FRIDAY, previous), (MONDAY, last)], json!({}));
            let meta = &mut answer["chart"]["result"][0]["meta"];
            meta["regularMarketPrice"] = json!(last);
            meta["regularMarketTime"] = json!(opening(MONDAY));
            meta["currency"] = json!("USD");
            Ok(answer)
        };
        collect(
            &Fake(&answer),
            &store,
            &portfolio,
            Timestamp::UNIX_EPOCH,
            MONDAY,
            "test",
        )
        .unwrap();
        let quotes = newest(&store).unwrap().unwrap();
        assert!(quotes.quotes["UP"].suspect);
        assert!(!quotes.quotes["DOWN"].suspect);
        let raw: Value = serde_json::from_slice(&store.read("quotes.json").unwrap().unwrap()).unwrap();
        assert_eq!(raw["quotes"]["UP"]["suspect"], json!(true));
        assert!(raw["quotes"]["LIMIT"].get("suspect").is_none());
        assert!(raw["quotes"]["DOWN"].get("suspect").is_none());
    }

    #[test]
    fn a_split_this_morning_does_not_mark_the_quote() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        save_close(&store, "AAA", "USD", Float64Array::from(vec![400.0]));
        let portfolio = Portfolio {
            home: ["AAA".to_owned()].into(),
            abroad: BTreeSet::new(),
        };
        let split = json!({"1": {"date": opening(MONDAY), "numerator": 4, "denominator": 1}});
        let answer = |_: &str| -> Result<Value, Fault> {
            let mut answer = yahoo_answer(&[(FRIDAY, 100.0), (MONDAY, 101.0)], split.clone());
            let meta = &mut answer["chart"]["result"][0]["meta"];
            meta["regularMarketPrice"] = json!(101.0);
            meta["regularMarketTime"] = json!(opening(MONDAY));
            meta["currency"] = json!("USD");
            Ok(answer)
        };
        collect(
            &Fake(&answer),
            &store,
            &portfolio,
            Timestamp::UNIX_EPOCH,
            MONDAY,
            "test",
        )
        .unwrap();
        let quotes = newest(&store).unwrap().unwrap();
        assert!(!quotes.quotes["AAA"].suspect);
    }

    #[test]
    fn a_symbol_without_a_portfolio_file_still_gets_its_quote() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let portfolio = Portfolio {
            home: ["AAA".to_owned()].into(),
            abroad: BTreeSet::new(),
        };
        let answer = |_: &str| -> Result<Value, Fault> {
            let mut answer = yahoo_answer(&[(FRIDAY, 100.0), (MONDAY, 101.0)], json!({}));
            let meta = &mut answer["chart"]["result"][0]["meta"];
            meta["regularMarketPrice"] = json!(101.0);
            meta["regularMarketTime"] = json!(opening(MONDAY));
            meta["currency"] = json!("USD");
            Ok(answer)
        };
        collect(
            &Fake(&answer),
            &store,
            &portfolio,
            Timestamp::UNIX_EPOCH,
            MONDAY,
            "test",
        )
        .unwrap();
        let quotes = newest(&store).unwrap().unwrap();
        assert!(quotes.quotes.contains_key("AAA"));
        assert!(!quotes.missing.contains("AAA"));
        assert!(!quotes.quotes["AAA"].suspect);
    }

    #[test]
    fn an_unreadable_portfolio_file_stops_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        save_close(&store, "AAA", "USD", Float32Array::from(vec![100.0]));
        assert!(portfolio::closing(&store, "AAA", FRIDAY, None).is_err());
        let portfolio = Portfolio {
            home: ["AAA".to_owned()].into(),
            abroad: BTreeSet::new(),
        };
        let answer = |_: &str| -> Result<Value, Fault> {
            let mut answer = yahoo_answer(&[(FRIDAY, 100.0), (MONDAY, 101.0)], json!({}));
            let meta = &mut answer["chart"]["result"][0]["meta"];
            meta["regularMarketPrice"] = json!(101.0);
            meta["regularMarketTime"] = json!(opening(MONDAY));
            Ok(answer)
        };
        collect(
            &Fake(&answer),
            &store,
            &portfolio,
            Timestamp::UNIX_EPOCH,
            MONDAY,
            "test",
        )
        .unwrap();
        let quotes = newest(&store).unwrap().unwrap();
        assert!(quotes.quotes.contains_key("AAA"));
        assert!(!quotes.quotes["AAA"].suspect);
    }

    #[test]
    fn a_quote_is_compared_with_its_own_day() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let portfolio = Portfolio {
            home: ["AAA".to_owned()].into(),
            abroad: ["BBB.L".to_owned()].into(),
        };
        let run = |works: bool| {
            let answers = move |url: &str| {
                if !works {
                    return Err(Fault::Failed("test", "is down".into()));
                }
                let mut answer = yahoo_answer(&[(FRIDAY, 200.0), (MONDAY, 210.0)], json!({}));
                let meta = &mut answer["chart"]["result"][0]["meta"];
                meta["regularMarketPrice"] = json!(211.0);
                meta["regularMarketTime"] = json!(opening(MONDAY));
                meta["currency"] = json!(if url.contains("BBB") { "GBp" } else { "USD" });
                Ok(answer)
            };
            collect(
                &Fake(&answers),
                &store,
                &portfolio,
                Timestamp::UNIX_EPOCH,
                MONDAY,
                "test",
            )
        };
        run(true).unwrap();
        // The last ones stay when the source is down.
        run(false).unwrap_err();
        let quotes = newest(&store).unwrap().unwrap().quotes;
        let seen = |symbol: &str| {
            let quote = &quotes[symbol];
            (
                quote.last,
                quote.previous,
                quote.previous_day,
                quote.currency.as_deref(),
            )
        };
        assert_eq!(seen("AAA"), (211.0, 200.0, FRIDAY, Some("USD")));
        assert_eq!(seen("BBB.L"), (2.11, 2.0, FRIDAY, Some("GBP")));
    }

    #[test]
    fn quotes_of_named_symbols_replace_those_of_the_portfolio() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().join("store").display())).unwrap();
        let answer = |url: &str| -> Result<Value, Fault> {
            let mut answer = yahoo_answer(&[(FRIDAY, 10.0), (MONDAY, 11.0)], json!({}));
            let meta = &mut answer["chart"]["result"][0]["meta"];
            meta["regularMarketPrice"] = json!(if url.contains("/AAA") { 12.0 } else { 13.0 });
            meta["regularMarketTime"] = json!(opening(MONDAY));
            Ok(answer)
        };
        let of = |symbol: &str| Portfolio {
            home: [symbol.to_owned()].into(),
            abroad: BTreeSet::new(),
        };
        let at = Timestamp::UNIX_EPOCH;
        collect(&Fake(&answer), &store, &of("AAA"), at, MONDAY, "test").unwrap();

        let names = folder.path().join("names.json");
        let ask = |list: &str, answer: &Answers| {
            fs::write(&names, list).unwrap();
            let mut out = Vec::new();
            let done = now(&Fake(answer), &store, &names, at, MONDAY, "test", &mut out);
            (done, out)
        };
        let (done, out) = ask(r#"["BBB"]"#, &answer);
        done.unwrap();
        let named: Quotes = serde_json::from_slice(&out).unwrap();
        assert_eq!(named.quotes.keys().collect::<Vec<_>>(), ["BBB"]);
        assert_eq!(named.quotes["BBB"].last, 13.0);
        let kept = newest(&store).unwrap().unwrap();
        assert_eq!(kept.quotes.keys().collect::<Vec<_>>(), ["AAA"]);

        // Nothing is written without any answer, and a name that is no symbol isn't repeated.
        let (done, out) = ask(r#"["BBB"]"#, &|_| Ok(json!({})));
        assert!(done.is_err() && out.is_empty());
        for no_symbol in ["", "sk_live_x", "AAAAAAAAAAAAA"] {
            let (done, _) = ask(&json!(["BBB", no_symbol]).to_string(), &answer);
            assert_eq!(done.unwrap_err(), "a name in the list is no symbol");
        }
    }
}

//! The newest price of each symbol that somebody holds or watches. A reader sees by its time how old it is.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Included},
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
/// A quote this far from the one before it, or many times away from its file's close, is marked.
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
    let Some(file) = store.read(FILE)? else { return Ok(None) };
    let quotes = serde_json::from_slice(&file).map_err(|e| format!("can't read {FILE}: {e}"))?;
    Ok(Some(quotes))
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
    let since = today.saturating_sub(EARLIER.days());
    let mut quotes = Quotes {
        run: run.into(),
        written_at: now,
        quotes: BTreeMap::new(),
        missing: BTreeSet::new(),
    };
    for (symbol, answer) in at_once(&symbols, |symbol| {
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
    let (found, missing) = (quotes.quotes.len(), quotes.missing.len());
    let suspect = quotes.quotes.values().filter(|quote| quote.suspect).count();
    if found == 0 {
        return Err("there are no quotes at all, so the last ones stay".into());
    }
    let file = serde_json::to_vec(&quotes).map_err(|e| e.to_string())?;
    store.write(FILE, file.into())?;
    info!(found, missing, suspect, "quotes");
    if missing as f64 > symbols.len() as f64 * TOLERATED {
        return Err(format!("{missing} of {} symbols have no quote", symbols.len()));
    }
    Ok(())
}

fn quote(found: Found, store: &Store, symbol: &str) -> Option<Quote> {
    let (day, at, last) = found.newest?;
    let (previous_day, previous) = found.bars.range(..day).next_back()?;
    let (previous_day, previous) = (*previous_day, previous.close);
    let earlier = match portfolio::closing(store, symbol, previous_day, found.currency.as_deref()) {
        Ok(close) => close,
        Err(problem) => {
            warn!(symbol, problem, "can't read its portfolio file");
            None
        }
    };
    let suspect = ((last - previous) / previous).abs() > OFF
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
    use serde_json::{Value, json};

    use super::*;
    use crate::{fake::*, http::Fault};

    fn save_closes(store: &Store, symbol: &str, currency: &str, closes: &[(Date, f64)]) {
        use std::sync::Arc;

        use arrow::{
            array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray},
            datatypes::{Field, Schema},
        };

        use crate::bar::{day_number, parquet};

        let numbers = |values: Vec<Option<f64>>| Arc::new(Float64Array::from(values)) as ArrayRef;
        let none = || numbers(vec![None; closes.len()]);
        let columns: Vec<ArrayRef> = vec![
            Arc::new(Date32Array::from_iter_values(
                closes.iter().map(|(day, _)| day_number(*day)),
            )),
            Arc::new(Float64Array::from_iter_values(closes.iter().map(|(_, close)| *close))),
            none(),
            none(),
            none(),
            Arc::new(StringArray::from_iter_values(closes.iter().map(|_| "polygon"))),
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
            "first": closes.first().unwrap().0,
            "last": closes.last().unwrap().0,
        });
        let file = parquet(&batch, &about.to_string()).unwrap();
        store.write(&format!("portfolio/{symbol}.parquet"), file).unwrap();
    }

    #[test]
    fn pence_written_as_pounds_is_suspect() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        save_closes(&store, "AAA.L", "GBP", &[(FRIDAY, 2.0)]);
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
            home: ["UP".to_owned(), "DOWN".to_owned()].into(),
            abroad: BTreeSet::new(),
        };
        let answer = |url: &str| -> Result<Value, Fault> {
            let last = if url.contains("/UP") { 141.0 } else { 139.0 };
            let mut answer = yahoo_answer(&[(FRIDAY, 100.0), (MONDAY, 100.0)], json!({}));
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
        assert!(raw["quotes"]["DOWN"].get("suspect").is_none());
    }

    #[test]
    fn a_split_this_morning_does_not_mark_the_quote() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        save_closes(&store, "AAA", "USD", &[(FRIDAY, 400.0)]);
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
        store
            .write("portfolio/AAA.parquet", b"not parquet".to_vec().into())
            .unwrap();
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
}

//! The newest price of each symbol that somebody holds or watches. A reader sees by its time how old it is.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    http::{Ask, at_once},
    portfolio::Portfolio,
    sources::yahoo::{self, Found},
    store::Store,
};

const FILE: &str = "quotes.json";
/// No exchange is closed for so many days in a row, so the answer has the closing price before the newest one.
const EARLIER: i64 = 14;
/// The run fails if a larger share of the symbols has no quote.
const TOLERATED: f64 = 0.05;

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
        match answer.map(quote) {
            Ok(Some(quote)) => _ = quotes.quotes.insert(symbol, quote),
            other => {
                warn!(symbol, fault = other.err().map(|e| e.to_string()), "no quote");
                quotes.missing.insert(symbol);
            }
        }
    }
    let (found, missing) = (quotes.quotes.len(), quotes.missing.len());
    if found == 0 {
        return Err("there are no quotes at all, so the last ones stay".into());
    }
    let file = serde_json::to_vec(&quotes).map_err(|e| e.to_string())?;
    store.write(FILE, file.into())?;
    info!(found, missing, "quotes");
    if missing as f64 > symbols.len() as f64 * TOLERATED {
        return Err(format!("{missing} of {} symbols have no quote", symbols.len()));
    }
    Ok(())
}

fn quote(found: Found) -> Option<Quote> {
    let (day, at, last) = found.newest?;
    let (previous_day, previous) = found.bars.range(..day).next_back()?;
    Some(Quote {
        last,
        at,
        day,
        open: found.bars.get(&day).and_then(|bar| bar.open),
        previous: previous.close,
        previous_day: *previous_day,
        currency: found.currency,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{fake::*, http::Fault};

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

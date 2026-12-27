//! Stands in for the internet in tests.

use bytes::Bytes;
use jiff::civil::Date;
use serde_json::{Value, json};

use crate::http::{Ask, Fault, Key};

/// Four trading days in a row, with a weekend before the last.
pub const WEDNESDAY: Date = jiff::civil::date(2026, 3, 4);
pub const THURSDAY: Date = jiff::civil::date(2026, 3, 5);
pub const FRIDAY: Date = jiff::civil::date(2026, 3, 6);
pub const MONDAY: Date = jiff::civil::date(2026, 3, 9);

pub type Answers<'a> = dyn Fn(&str) -> Result<Value, Fault> + Sync + 'a;

pub struct Fake<'a>(pub &'a Answers<'a>);

impl Ask for Fake<'_> {
    fn get(&self, _: &'static str, url: &str, _: Key) -> Result<Bytes, Fault> {
        let lists = url.contains("reference/splits") || url.contains("v1/dividends");
        Ok(match (self.0)(url)? {
            // Then the list names only a stock that isn't ours.
            Value::Object(answer) if lists && answer.is_empty() => {
                json!({"results": [{"ticker": "ELSE", "execution_date": FRIDAY, "split_from": 1, "split_to": 2,
                                    "ex_dividend_date": FRIDAY, "cash_amount": 0.1}]})
                .to_string()
                .into()
            }
            // A file that isn't JSON.
            Value::String(text) => text.into(),
            answer => answer.to_string().into(),
        })
    }
}

pub fn yahoo_answer(bars: &[(Date, f64)], splits: Value) -> Value {
    let closes: Vec<f64> = bars.iter().map(|bar| bar.1).collect();
    let opened: Vec<i64> = bars.iter().map(|bar| opening(bar.0)).collect();
    json!({"chart": {"result": [{
        "meta": {"gmtoffset": -18000}, "timestamp": opened, "events": {"splits": splits},
        "indicators": {"quote": [{"close": closes, "open": closes, "high": closes, "low": closes,
                                  "volume": vec![600; closes.len()]}]}
    }]}})
}

pub fn opening(day: Date) -> i64 {
    day.at(9, 30, 0, 0)
        .in_tz("America/New_York")
        .unwrap()
        .timestamp()
        .as_second()
}

pub fn polygon_answer(bars: &[(&str, f64)]) -> Value {
    let row = |(name, close): &(&str, f64)| json!({"T": name, "o": close, "h": close, "l": close, "c": close, "v": 1, "vw": close});
    json!({"results": bars.iter().map(row).collect::<Vec<_>>()})
}

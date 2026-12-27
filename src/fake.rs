//! Stands in for the internet in tests.

use std::collections::BTreeMap;

use bytes::Bytes;
use jiff::{Timestamp, ToSpan, civil::Date};
use serde_json::{Value, json};

use crate::{
    dividends::{Dividends, Request},
    http::{Ask, Fault, Key},
    store::Store,
};

/// Four trading days in a row, with a weekend before the last.
pub const WEDNESDAY: Date = jiff::civil::date(2026, 3, 4);
pub const THURSDAY: Date = jiff::civil::date(2026, 3, 5);
pub const FRIDAY: Date = jiff::civil::date(2026, 3, 6);
pub const MONDAY: Date = jiff::civil::date(2026, 3, 9);

pub type Answers<'a> = dyn Fn(&str) -> Result<Value, Fault> + Sync + 'a;

pub struct Fake<'a>(pub &'a Answers<'a>);

impl Ask for Fake<'_> {
    fn get(&self, _: &'static str, url: &str, _: Key) -> Result<Bytes, Fault> {
        let list = |of: &str, day| url.contains(of).then_some(day);
        let list = list("reference/splits", "execution_date").or(list("v1/dividends", "ex_dividend_date"));
        let mut answer = (self.0)(url)?;
        let mut seen = BTreeMap::new();
        for row in answer
            .get_mut("results")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if let (Some(day), None) = (row.get("ex_dividend_date"), row.get("id")) {
                let count = seen.entry(format!("{} {day}", row["ticker"])).or_insert(0);
                *count += 1;
                row["id"] = json!(format!("{} {day} {count}", row["ticker"]));
            }
        }
        Ok(match answer {
            // If an answer isn't for that list, it names only a stock that isn't ours.
            answer if list.is_some_and(|day| answer["results"][0][day].is_null() && answer["results"] != json!([])) => {
                // The dividends are asked for two weeks ahead.
                let last: Option<Date> = url
                    .split_once("date.lte=")
                    .and_then(|(_, rest)| rest.get(..10)?.parse().ok());
                let paid = last.map_or(FRIDAY, |last| last.saturating_sub(14.days()));
                json!({"results": [{"ticker": "ELSE", "execution_date": FRIDAY, "split_from": 1, "split_to": 2,
                                    "id": "ELSE", "ex_dividend_date": paid, "cash_amount": 0.1}]})
                .to_string()
                .into()
            }
            // A file that isn't JSON.
            Value::String(text) => text.into(),
            answer => answer.to_string().into(),
        })
    }
}

/// What the prices job does before anything needs them.
pub fn update_dividends(store: &Store, answers: &Answers) -> Result<(), String> {
    let request = Request {
        ask: &Fake(answers),
        key: "",
        first: WEDNESDAY,
        today: MONDAY,
        now: Timestamp::UNIX_EPOCH,
        run: "",
        ours: &|_| true,
    };
    Dividends::read(store)?.update(&request, store)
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

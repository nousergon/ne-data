//! Every US stock of one day in one call, the morning after.

use jiff::civil::Date;
use serde::Deserialize;

use super::price;
use crate::{
    bar::{Bar, Bars, Source},
    http::{Ask, Fault},
};

const NAME: &str = "polygon";

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    results: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    #[serde(rename = "T")]
    symbol: String,
    o: f64,
    h: f64,
    l: f64,
    c: f64,
    v: f64,
    vw: Option<f64>,
}

/// Empty when the exchange was closed that day.
pub fn day(ask: &dyn Ask, key: &str, day: Date) -> Result<Bars, Fault> {
    let url = format!(
        "https://api.polygon.io/v2/aggs/grouped/locale/us/market/stocks/{day}?adjusted=false&include_otc=false"
    );
    let answer = Answer::deserialize(ask.json(NAME, &url, Some(key))?)
        .map_err(|_| Fault::Failed(NAME, "sent something we can't read".into()))?;
    let bar = |row: Row| {
        let bar = Bar {
            open: Some(price(row.o)),
            high: Some(price(row.h)),
            low: Some(price(row.l)),
            close: price(row.c),
            volume: Some(row.v),
            vwap: row.vw.map(price),
            source: Source::Polygon,
        };
        (ours(row.symbol), bar)
    };
    Ok(answer.results.into_iter().filter(|row| row.c > 0.0).map(bar).collect())
}

/// Polygon writes a share class as BRK.B. We and Yahoo write BRK-B.
fn ours(symbol: String) -> String {
    match symbol.split_once('.') {
        Some((name, class)) if class.len() == 1 => format!("{name}-{class}"),
        _ => symbol,
    }
}

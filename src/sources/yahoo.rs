//! One symbol per call, the same evening. Yahoo offers no official service.

use std::collections::BTreeMap;

use jiff::{Timestamp, ToSpan, civil::Date, tz::Offset};
use serde::Deserialize;
use url::Url;

use super::price;
use crate::{
    bar::{Bar, Source},
    http::{Ask, Fault},
};

const NAME: &str = "yahoo";

#[derive(Deserialize)]
struct Answer {
    chart: Chart,
}

#[derive(Deserialize)]
struct Chart {
    result: Option<Vec<Series>>,
}

#[derive(Deserialize)]
struct Series {
    meta: Meta,
    #[serde(default)]
    timestamp: Vec<i64>,
    #[serde(default)]
    events: Events,
    indicators: Indicators,
}

#[derive(Deserialize)]
struct Meta {
    gmtoffset: i32,
}

#[derive(Default, Deserialize)]
struct Events {
    #[serde(default)]
    splits: BTreeMap<String, Split>,
}

#[derive(Deserialize)]
struct Split {
    date: i64,
    numerator: f64,
    denominator: f64,
}

#[derive(Deserialize)]
struct Indicators {
    quote: Vec<Quote>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Quote {
    open: Vec<Option<f64>>,
    high: Vec<Option<f64>>,
    low: Vec<Option<f64>>,
    close: Vec<Option<f64>>,
    volume: Vec<Option<f64>>,
}

/// Every day from `from` to today that Yahoo has, each under its own date. Empty if it doesn't know the symbol.
/// It must reach today, because Yahoo rewrites old prices after a split, and we undo every split since then.
pub fn bars(ask: &dyn Ask, symbol: &str, from: Date, today: Date) -> Result<BTreeMap<Date, Bar>, Fault> {
    let unreadable = || Fault::Failed(NAME, "sent something we can't read".into());
    let second = |day: Date| Offset::UTC.to_timestamp(day.at(0, 0, 0, 0)).map(Timestamp::as_second);
    // An exchange east of us begins its day before midnight UTC.
    let start = second(from.saturating_sub(1.day())).map_err(|_| unreadable())?;
    let end = second(today.saturating_add(2.days())).map_err(|_| unreadable())?;
    let mut url = Url::parse("https://query1.finance.yahoo.com/v8/finance/chart/").map_err(|_| unreadable())?;
    url.path_segments_mut()
        .map_err(|()| unreadable())?
        .pop_if_empty()
        .push(symbol);
    url.set_query(Some(&format!("period1={start}&period2={end}&interval=1d&events=split")));
    let answer = match ask.json(NAME, url.as_str(), None) {
        Err(Fault::Unknown(_)) => return Ok(BTreeMap::new()),
        other => Answer::deserialize(other?).map_err(|_| unreadable())?,
    };
    let Some(series) = answer.chart.result.into_iter().flatten().next() else {
        return Ok(BTreeMap::new());
    };
    let Some(quote) = series.indicators.quote.first() else {
        return Ok(BTreeMap::new());
    };
    let offset = Offset::from_seconds(series.meta.gmtoffset).map_err(|_| unreadable())?;
    let local = |second: i64| {
        Timestamp::from_second(second)
            .ok()
            .map(|time| offset.to_datetime(time).date())
    };

    let bar = |(at, second): (usize, &i64)| {
        let day = local(*second).filter(|day| *day >= from)?;
        let number = |column: &[Option<f64>]| column.get(at).copied().flatten().filter(|n| n.is_finite());
        let later = series
            .events
            .splits
            .values()
            .filter(|split| local(split.date) > Some(day));
        let shares: f64 = later.map(|split| split.numerator / split.denominator).product();
        let traded = |column| number(column).map(|n| price(price(n) * shares));
        let bar = Bar {
            open: traded(&quote.open),
            high: traded(&quote.high),
            low: traded(&quote.low),
            close: traded(&quote.close).filter(|close| *close > 0.0)?,
            volume: number(&quote.volume).map(|n| (n / shares).round()),
            vwap: None,
            source: Source::Yahoo,
        };
        Some((day, bar))
    };
    Ok(series.timestamp.iter().enumerate().filter_map(bar).collect())
}

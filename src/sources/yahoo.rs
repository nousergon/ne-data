//! One symbol per call, the same evening. Yahoo offers no official service.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{Timestamp, ToSpan, civil::Date, tz::Offset};
use serde::Deserialize;
use url::Url;

use super::price;
use crate::{
    bar::{Bar, Source},
    http::{Ask, Fault, Key},
};

const NAME: &str = "yahoo";
/// Two vendors date the same split at most this many days apart.
const NEAR: i64 = 7;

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
    #[serde(default)]
    dividends: BTreeMap<String, Dividend>,
}

#[derive(Deserialize)]
struct Split {
    date: i64,
}

#[derive(Deserialize)]
struct Dividend {
    date: i64,
    amount: f64,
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

pub struct Found {
    /// Each under its own date. Yahoo means to count all of them in the shares of its last split, but it can name a
    /// split that its prices don't show, and miss one that they need.
    pub bars: BTreeMap<Date, Bar>,
    pub splits: BTreeSet<Date>,
}

impl Found {
    /// Whether Yahoo names a split around this day.
    pub fn lists(&self, split: Date) -> bool {
        let near = split.saturating_sub(NEAR.days())..=split.saturating_add(NEAR.days());
        self.splits.range(near).next().is_some()
    }
}

/// Every day from `from` to today that Yahoo has. Empty if it doesn't know the symbol.
pub fn bars(ask: &dyn Ask, symbol: &str, from: Date, today: Date) -> Result<Found, Fault> {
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
    url.set_query(Some(&format!(
        "period1={start}&period2={end}&interval=1d&events=div%2Csplit"
    )));
    let answer = match ask.json(NAME, url.as_str(), Key::None) {
        Err(Fault::Unknown(_)) => {
            return Ok(Found {
                bars: BTreeMap::new(),
                splits: BTreeSet::new(),
            });
        }
        other => Answer::deserialize(other?).map_err(|_| unreadable())?,
    };
    let series = answer
        .chart
        .result
        .into_iter()
        .flatten()
        .next()
        .ok_or_else(unreadable)?;
    let quote = series.indicators.quote.first().ok_or_else(unreadable)?;
    let offset = Offset::from_seconds(series.meta.gmtoffset).map_err(|_| unreadable())?;
    let local = |second: i64| {
        Timestamp::from_second(second)
            .ok()
            .map(|time| offset.to_datetime(time).date())
    };

    let dividends = series.events.dividends.values();
    let dividends: BTreeMap<Date, f64> = dividends
        .filter_map(|paid| Some((local(paid.date)?, paid.amount)))
        .collect();

    let bar = |(at, second): (usize, &i64)| {
        let day = local(*second).filter(|day| *day >= from)?;
        let number = |column: &[Option<f64>]| column.get(at).copied().flatten().filter(|n| n.is_finite());
        let bar = Bar {
            open: number(&quote.open).map(price),
            high: number(&quote.high).map(price),
            low: number(&quote.low).map(price),
            close: number(&quote.close).map(price).filter(|close| *close > 0.0)?,
            volume: number(&quote.volume),
            vwap: None,
            dividend: dividends.get(&day).copied(),
            source: Source::Yahoo,
        };
        Some((day, bar))
    };
    Ok(Found {
        bars: series.timestamp.iter().enumerate().filter_map(bar).collect(),
        splits: series
            .events
            .splits
            .values()
            .filter_map(|split| local(split.date))
            .collect(),
    })
}

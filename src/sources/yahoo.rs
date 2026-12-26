//! One symbol per call, the same evening. Yahoo offers no official service.

use std::collections::BTreeMap;

use jiff::{Timestamp, ToSpan, civil::Date, tz::Offset};
use serde::{Deserialize, Serialize};
use url::Url;

use super::{meant, price};
use crate::{
    bar::{Bar, Source},
    http::{Ask, Fault, Key},
    splits,
};

const NAME: &str = "yahoo";
/// It refuses a program that gives its own name.
const CALLER: Key = Key::Caller("Mozilla/5.0");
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
#[serde(rename_all = "camelCase")]
struct Meta {
    gmtoffset: i32,
    currency: Option<String>,
    regular_market_price: Option<f64>,
    regular_market_time: Option<i64>,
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
    numerator: f64,
    denominator: f64,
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
    pub splits: BTreeMap<Date, splits::Split>,
    pub currency: Option<String>,
    /// The newest price of all, and when that was. It can be some seconds old, or fifteen minutes.
    pub newest: Option<(Date, Timestamp, f64)>,
}

/// What Yahoo knows about a symbol besides its prices.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Details {
    #[serde(rename(deserialize = "longname"))]
    pub name: Option<String>,
    /// Such as `EQUITY`, `ETF` or `MUTUALFUND`.
    #[serde(rename(deserialize = "quoteType"))]
    pub kind: Option<String>,
    pub sector: Option<String>,
    pub industry: Option<String>,
}

#[derive(Deserialize)]
struct Search {
    quotes: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    symbol: Option<String>,
    #[serde(flatten)]
    details: Details,
}

/// Yahoo's names of the sectors that S&P and MSCI call something else.
const SECTORS: [(&str, &str); 6] = [
    ("Basic Materials", "Materials"),
    ("Consumer Cyclical", "Consumer Discretionary"),
    ("Consumer Defensive", "Consumer Staples"),
    ("Financial Services", "Financials"),
    ("Healthcare", "Health Care"),
    ("Technology", "Information Technology"),
];

/// Some exchanges quote in hundredths, and only the last letter says so.
const HUNDREDTHS: [(&str, &str); 4] = [("GBp", "GBP"), ("GBX", "GBP"), ("ILA", "ILS"), ("ZAc", "ZAR")];

impl Found {
    /// Whether Yahoo names a split around this day.
    pub fn lists(&self, split: Date) -> bool {
        let near = split.saturating_sub(NEAR.days())..=split.saturating_add(NEAR.days());
        self.splits.range(near).next().is_some()
    }
}

/// Every day from `from` to today that Yahoo has. Empty if it doesn't know the symbol.
pub fn bars(ask: &dyn Ask, symbol: &str, from: Date, today: Date) -> Result<Found, Fault> {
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
    let answer = match ask.json(NAME, url.as_str(), CALLER) {
        Err(Fault::Unknown(_)) => {
            return Ok(Found {
                bars: BTreeMap::new(),
                splits: BTreeMap::new(),
                currency: None,
                newest: None,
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
    let hundredths = HUNDREDTHS
        .iter()
        .find(|(name, _)| series.meta.currency.as_deref() == Some(name));
    let price = |sent: f64| match hundredths {
        // An exchange rate has more digits than a price.
        _ if symbol.ends_with("=X") => meant(sent),
        Some(_) => price(sent / 100.0),
        None => price(sent),
    };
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
            dividend: dividends
                .get(&day)
                .map(|paid| if hundredths.is_some() { paid / 100.0 } else { *paid }),
            source: Source::Yahoo,
        };
        Some((day, bar))
    };
    let newest = series.meta.regular_market_time.zip(series.meta.regular_market_price);
    Ok(Found {
        newest: newest.and_then(|(at, last)| Some((local(at)?, Timestamp::from_second(at).ok()?, price(last)))),
        currency: hundredths
            .map(|(_, whole)| (*whole).to_owned())
            .or(series.meta.currency),
        bars: series.timestamp.iter().enumerate().filter_map(bar).collect(),
        splits: series
            .events
            .splits
            .values()
            .filter(|split| split.numerator > 0.0 && split.denominator > 0.0)
            .filter_map(|split| {
                let (from, to) = (split.denominator, split.numerator);
                Some((local(split.date)?, splits::Split { from, to }))
            })
            .collect(),
    })
}

/// `None` if Yahoo doesn't know the symbol.
pub fn details(ask: &dyn Ask, symbol: &str) -> Result<Option<Details>, Fault> {
    let mut url = Url::parse("https://query1.finance.yahoo.com/v1/finance/search").map_err(|_| unreadable())?;
    url.query_pairs_mut()
        .append_pair("q", symbol)
        .append_pair("quotesCount", "5")
        .append_pair("newsCount", "0");
    let found: Search = Search::deserialize(ask.json(NAME, url.as_str(), CALLER)?).map_err(|_| unreadable())?;
    let hit = found
        .quotes
        .into_iter()
        .find(|hit| hit.symbol.as_deref() == Some(symbol));
    Ok(hit.map(|hit| {
        let mut details = hit.details;
        if let Some((_, name)) = SECTORS.iter().find(|(name, _)| details.sector.as_deref() == Some(name)) {
            details.sector = Some((*name).to_owned());
        }
        details
    }))
}

fn unreadable() -> Fault {
    Fault::Failed(NAME, "sent something we can't read".into())
}

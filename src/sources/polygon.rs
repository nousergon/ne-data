//! Every US stock of one day in one call, the morning after, and every split and dividend.

use jiff::{Timestamp, civil::Date};
use serde::{Deserialize, de::DeserializeOwned};

use super::{ours, price};
use crate::{
    bar::{Bar, Bars, Source, paid},
    delisted::Delisting,
    dividends::Dividend,
    http::{Ask, Fault, Key},
    news::Article,
    splits::Split,
};

pub(crate) const NAME: &str = "polygon";
/// Polygon renamed itself Massive in 2025. Its old address still works, for now.
const HOST: &str = "https://api.massive.com/";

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

pub(crate) fn day_path(day: Date) -> String {
    format!("/v2/aggs/grouped/locale/us/market/stocks/{day}")
}

/// Empty when the exchange was closed that day.
pub fn day(ask: &dyn Ask, key: &str, day: Date) -> Result<Bars, Fault> {
    let url = format!(
        "{}{}?adjusted=false&include_otc=false",
        HOST.trim_end_matches('/'),
        day_path(day)
    );
    read_day(ask.json(NAME, &url, Key::Bearer(key))?)
}

fn successful(status: &str) -> bool {
    matches!(status, "OK" | "DELAYED")
}

/// A missing results list is evidence of an empty day only with an explicit zero count.
pub(crate) fn kept_day(body: &[u8]) -> Result<Bars, Fault> {
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|_| unreadable())?;
    if let Some(status) = value.get("status")
        && !successful(status.as_str().ok_or_else(unreadable)?)
    {
        return Err(unreadable());
    }
    let rows = value["results"].as_array();
    match value.get("resultsCount") {
        Some(count) if count.as_u64() == Some(rows.map_or(0, Vec::len) as u64) => (),
        None if rows.is_some() => (),
        _ => return Err(unreadable()),
    }
    read_day(value)
}

fn read_day(value: serde_json::Value) -> Result<Bars, Fault> {
    let answer = Answer::deserialize(value).map_err(|_| unreadable())?;
    let bar = |row: Row| {
        let bar = Bar {
            open: paid(Some(price(row.o))),
            high: paid(Some(price(row.h))),
            low: paid(Some(price(row.l))),
            close: price(row.c),
            volume: Some(row.v),
            vwap: paid(row.vw.map(price)),
            dividend: None,
            source: Source::Polygon,
        };
        (ours(row.symbol), bar)
    };
    Ok(answer.results.into_iter().filter(|row| row.c > 0.0).map(bar).collect())
}

#[derive(Deserialize)]
struct Page<T> {
    status: Option<String>,
    results: Option<Vec<T>>,
    next_url: Option<String>,
}

#[derive(Deserialize)]
struct SplitRow {
    ticker: String,
    execution_date: Date,
    split_from: f64,
    split_to: f64,
}

#[derive(Deserialize)]
struct DividendRow {
    id: String,
    ticker: String,
    ex_dividend_date: Date,
    cash_amount: f64,
    currency: Option<String>,
    distribution_type: Option<String>,
    declaration_date: Option<Date>,
    record_date: Option<Date>,
    pay_date: Option<Date>,
}

#[derive(Deserialize)]
struct DelistedRow {
    ticker: String,
    delisted_utc: Timestamp,
    name: Option<String>,
    composite_figi: Option<String>,
}

#[derive(Deserialize)]
struct NewsRow {
    title: String,
    publisher: Publisher,
    published_utc: Timestamp,
    article_url: String,
    description: Option<String>,
    #[serde(default)]
    tickers: Vec<String>,
}

#[derive(Deserialize)]
struct Publisher {
    name: String,
}

/// Somewhere on the market there is a dividend on each trading day, a split in each month and a stock that leaves in
/// each month. So an empty list isn't an answer. If it were one, we would never ask again.
fn some<T>(what: &str, rows: Vec<T>) -> Result<Vec<T>, Fault> {
    if rows.is_empty() {
        return Err(Fault::Failed("polygon", format!("named no {what} at all")));
    }
    Ok(rows)
}

/// Every split on the market that took effect in those days.
pub fn splits(ask: &dyn Ask, key: &str, from: Date, to: Date) -> Result<Vec<(String, Date, Split)>, Fault> {
    // The newer `stocks/v1/splits` lacks those of mutual funds.
    let by = "execution_date";
    let mut rows: Vec<SplitRow> = all(
        ask,
        key,
        format!("{HOST}v3/reference/splits?{by}.gte={from}&{by}.lte={to}&sort={by}&order=asc&limit=1000"),
        |_: &SplitRow| Ok(true),
    )?;
    rows.retain(|row| row.split_from > 0.0 && row.split_to > 0.0);
    let rows = some("split", rows)?;
    let split = |row: SplitRow| {
        (
            ours(row.ticker),
            row.execution_date,
            Split {
                from: row.split_from,
                to: row.split_to,
            },
        )
    };
    Ok(rows.into_iter().map(split).collect())
}

/// Every dividend on the market whose first day without it is one of those. A stock can pay two on one day.
pub fn dividends(ask: &dyn Ask, key: &str, from: Date, to: Date) -> Result<Vec<Dividend>, Fault> {
    // The older `v3/reference/dividends` lacks the second one, and those of a stock that got a new ticker.
    let by = "ex_dividend_date";
    let rows: Vec<DividendRow> = all(
        ask,
        key,
        format!("{HOST}stocks/v1/dividends?{by}.gte={from}&{by}.lte={to}&sort={by}.asc&limit=5000"),
        |_: &DividendRow| Ok(true),
    )?;
    let dividend = |row: DividendRow| Dividend {
        id: row.id,
        symbol: ours(row.ticker),
        ex: row.ex_dividend_date,
        amount: row.cash_amount,
        currency: row.currency,
        kind: row.distribution_type,
        declared: row.declaration_date,
        record: row.record_date,
        paid: row.pay_date,
    };
    let (dollars, others) = rows.into_iter().map(dividend).partition(Dividend::in_dollars);
    let mut found = some("dividend", dollars)?;
    found.extend(others);
    Ok(found)
}

/// Every stock that left the exchange on or after `from`, newest first.
pub fn delisted(ask: &dyn Ask, key: &str, from: Date) -> Result<Vec<(String, Delisting)>, Fault> {
    let mut newest: Option<Timestamp> = None;
    let rows: Vec<DelistedRow> = all(
        ask,
        key,
        format!("{HOST}v3/reference/tickers?market=stocks&active=false&sort=delisted_utc&order=desc&limit=1000"),
        |row: &DelistedRow| {
            if newest.is_some_and(|before| row.delisted_utc > before) {
                return Err(Fault::Failed(
                    NAME,
                    "sent them out of order, with a newer row after an older one".into(),
                ));
            }
            newest = Some(row.delisted_utc);
            Ok(new_york_day(row.delisted_utc)? >= from)
        },
    )?;
    let rows = some("delisting", rows)?;
    let delisting = |row: DelistedRow| -> Result<(String, Delisting), Fault> {
        Ok((
            ours(row.ticker),
            Delisting {
                day: new_york_day(row.delisted_utc)?,
                name: row.name,
                figi: row.composite_figi,
            },
        ))
    };
    rows.into_iter().map(delisting).collect()
}

/// Everything that was published since then, about any stock.
pub fn news(ask: &dyn Ask, key: &str, since: Timestamp) -> Result<Vec<Article>, Fault> {
    let rows: Vec<NewsRow> = all(
        ask,
        key,
        format!("{HOST}v2/reference/news?published_utc.gte={since:.0}&sort=published_utc&order=desc&limit=1000"),
        |_: &NewsRow| Ok(true),
    )?;
    let article = |row: NewsRow| Article {
        title: row.title,
        source: row.publisher.name,
        published: row.published_utc,
        excerpt: row.description.unwrap_or_default(),
        url: row.article_url,
        tickers: row.tickers.into_iter().map(ours).collect(),
    };
    Ok(rows.into_iter().map(article).collect())
}

/// The rows of a page and of all that follow it, until `take` says that a row and the rest aren't needed.
fn all<T: DeserializeOwned>(
    ask: &dyn Ask,
    key: &str,
    first: String,
    mut take: impl FnMut(&T) -> Result<bool, Fault>,
) -> Result<Vec<T>, Fault> {
    let mut found = Vec::new();
    let mut next = Some(first);
    // The key goes only to Polygon, wherever its answer points.
    while let Some(url) = next {
        if !url.starts_with(HOST) {
            return Err(unreadable());
        }
        let page: Page<T> = Page::deserialize(ask.json(NAME, &url, Key::Bearer(key))?).map_err(|_| unreadable())?;
        if page.status.as_deref().is_some_and(|status| !successful(status)) {
            return Err(unreadable());
        }
        // Only a whole answer without rows can lack the field.
        let first = found.is_empty() && page.next_url.is_none();
        for row in page.results.or(first.then(Vec::new)).ok_or_else(unreadable)? {
            if !take(&row)? {
                return Ok(found);
            }
            found.push(row);
        }
        next = page.next_url;
    }
    Ok(found)
}

fn new_york_day(at: Timestamp) -> Result<Date, Fault> {
    at.in_tz("America/New_York")
        .map(|time| time.date())
        .map_err(|_| unreadable())
}

fn unreadable() -> Fault {
    Fault::Failed(NAME, "sent something we can't read".into())
}

//! Every US stock of one day in one call, the morning after, and every split and dividend.

use std::collections::BTreeMap;

use jiff::{Timestamp, civil::Date};
use serde::{Deserialize, de::DeserializeOwned};

use super::{ours, price};
use crate::{
    bar::{Bar, Bars, Source},
    http::{Ask, Fault, Key},
    news::Article,
    splits::Split,
};

const NAME: &str = "polygon";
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

/// Empty when the exchange was closed that day.
pub fn day(ask: &dyn Ask, key: &str, day: Date) -> Result<Bars, Fault> {
    let url = format!("{HOST}v2/aggs/grouped/locale/us/market/stocks/{day}?adjusted=false&include_otc=false");
    let answer = Answer::deserialize(ask.json(NAME, &url, Key::Bearer(key))?).map_err(|_| unreadable())?;
    let bar = |row: Row| {
        let bar = Bar {
            open: Some(price(row.o)),
            high: Some(price(row.h)),
            low: Some(price(row.l)),
            close: price(row.c),
            volume: Some(row.v),
            vwap: row.vw.map(price),
            dividend: None,
            source: Source::Polygon,
        };
        (ours(row.symbol), bar)
    };
    Ok(answer.results.into_iter().filter(|row| row.c > 0.0).map(bar).collect())
}

#[derive(Deserialize)]
struct Page<T> {
    #[serde(default = "Vec::new")]
    results: Vec<T>,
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
    ticker: String,
    ex_dividend_date: Date,
    cash_amount: f64,
    currency: Option<String>,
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

/// Every split on the market that took effect in those days.
pub fn splits(ask: &dyn Ask, key: &str, from: Date, to: Date) -> Result<Vec<(String, Date, Split)>, Fault> {
    let mut rows: Vec<SplitRow> = pages(ask, key, "splits", "execution_date", from, to)?;
    rows.retain(|row| row.split_from > 0.0 && row.split_to > 0.0);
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

/// What each share paid in dollars, by the first day whose buyers don't get it. A stock can pay two on one day.
pub fn dividends(ask: &dyn Ask, key: &str, from: Date, to: Date) -> Result<BTreeMap<(Date, String), f64>, Fault> {
    let rows: Vec<DividendRow> = pages(ask, key, "dividends", "ex_dividend_date", from, to)?;
    let mut found = BTreeMap::new();
    for row in rows
        .into_iter()
        .filter(|row| row.currency.as_deref().is_none_or(|currency| currency == "USD"))
    {
        *found.entry((row.ex_dividend_date, ours(row.ticker))).or_default() += row.cash_amount;
    }
    Ok(found)
}

/// Everything that was published since then, about any stock.
pub fn news(ask: &dyn Ask, key: &str, since: Timestamp) -> Result<Vec<Article>, Fault> {
    let rows: Vec<NewsRow> = all(
        ask,
        key,
        format!("{HOST}v2/reference/news?published_utc.gte={since:.0}&sort=published_utc&order=desc&limit=1000"),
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

fn pages<T: DeserializeOwned>(
    ask: &dyn Ask,
    key: &str,
    list: &str,
    by: &str,
    from: Date,
    to: Date,
) -> Result<Vec<T>, Fault> {
    all(
        ask,
        key,
        format!("{HOST}v3/reference/{list}?{by}.gte={from}&{by}.lte={to}&sort={by}&order=asc&limit=1000"),
    )
}

/// The rows of a page and of all that follow it.
fn all<T: DeserializeOwned>(ask: &dyn Ask, key: &str, first: String) -> Result<Vec<T>, Fault> {
    let mut found = Vec::new();
    let mut next = Some(first);
    // The key goes only to Polygon, wherever its answer points.
    while let Some(url) = next {
        if !url.starts_with(HOST) {
            return Err(unreadable());
        }
        let page: Page<T> = Page::deserialize(ask.json(NAME, &url, Key::Bearer(key))?).map_err(|_| unreadable())?;
        found.extend(page.results);
        next = page.next_url;
    }
    Ok(found)
}

fn unreadable() -> Fault {
    Fault::Failed(NAME, "sent something we can't read".into())
}

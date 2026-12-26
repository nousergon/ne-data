//! Index levels and interest rates from the St. Louis Fed: one number a day, often a day late.

use std::collections::BTreeMap;

use jiff::civil::Date;
use serde::Deserialize;

use crate::{
    bar::{Bar, Source},
    http::{Ask, Fault, Key},
};

const NAME: &str = "fred";

#[derive(Deserialize)]
struct Answer {
    observations: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    date: Date,
    value: String,
}

/// Only days that it has published. An earlier day's number never stands in for a later one.
pub fn level(ask: &dyn Ask, key: &str, series: &str, from: Date, to: Date) -> Result<BTreeMap<Date, Bar>, Fault> {
    let url = format!(
        "https://api.stlouisfed.org/fred/series/observations?series_id={series}&observation_start={from}\
         &observation_end={to}&file_type=json"
    );
    let answer = Answer::deserialize(ask.json(NAME, &url, Key::Parameter("api_key", key))?)
        .map_err(|_| Fault::Failed(NAME, "sent something we can't read".into()))?;
    let bar = |row: Row| {
        // A holiday is a row with the value ".".
        let close = row.value.parse().ok()?;
        let bar = Bar {
            open: None,
            high: None,
            low: None,
            close,
            volume: None,
            vwap: None,
            dividend: None,
            source: Source::Fred,
        };
        Some((row.date, bar))
    };
    Ok(answer.observations.into_iter().filter_map(bar).collect())
}

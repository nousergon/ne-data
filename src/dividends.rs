//! The dividends that Polygon lacks: those of share classes, such as BF-B, though it has their prices, and those of
//! mutual funds, which it doesn't know at all. They come from Yahoo. We keep what Yahoo said. Some of it can be shares written as cash, and that is worked out anew
//! for each table, with the splits known by then.

use std::collections::BTreeMap;

use jiff::{ToSpan, civil::Date};
use serde::{Deserialize, Serialize};

use crate::{
    bar::{Bar, Source},
    http::Ask,
    sources::yahoo,
    splits::Split,
    store::Store,
};

const FILE: &str = "dividends.json";
/// No exchange is closed for so many days in a row, so the answer has the price of the day before the first one.
const EARLIER: i64 = 7;
/// Two vendors' closing prices differ by less, if they are in the same shares.
const NEAR: f64 = 0.1;

pub fn polygon_lacks(ticker: &str, days: &BTreeMap<Date, Bar>) -> bool {
    ticker.contains('-') || days.values().all(|bar| bar.source != Source::Polygon)
}

/// All in Yahoo's words and shares.
#[derive(Deserialize, Serialize)]
struct Paid {
    amount: f64,
    close: f64,
    /// The closing price of the day before.
    before: Option<f64>,
    /// It also names a split then, so the cash is cash.
    split: bool,
}

impl Paid {
    /// What was cash, for each share that was traded on that day at our price.
    fn cash(&self, day: Date, ours: f64, splits: &BTreeMap<Date, Split>) -> Option<f64> {
        let cash = match (splits.get(&day), self.before) {
            (Some(split), Some(before)) if !self.split => split.only_cash(before, self.amount)?,
            _ => self.amount,
        };
        // Yahoo may or may not count in today's shares.
        let measured = ours / self.close;
        let since: f64 = splits
            .range(day..)
            .skip_while(|(on, _)| **on == day)
            .map(|(_, split)| split.ratio())
            .product();
        let off = |times: f64| (measured / times).ln().abs();
        let nearest = if off(since) < off(1.0) { since } else { 1.0 };
        Some(cash * if off(nearest) < NEAR { nearest } else { measured })
    }
}

/// By our id and day.
#[derive(Default, Deserialize, Serialize)]
pub struct Dividends(BTreeMap<String, BTreeMap<Date, Paid>>);

impl Dividends {
    pub fn read(store: &Store) -> Result<Self, String> {
        match store.read(FILE)? {
            Some(file) => serde_json::from_slice(&file).map_err(|e| format!("can't read {FILE}: {e}")),
            None => Ok(Self::default()),
        }
    }

    pub fn write(&self, store: &Store) -> Result<(), String> {
        store.write(FILE, serde_json::to_vec(self).map_err(|e| e.to_string())?.into())
    }

    /// Replaces what we have for each day that Yahoo answers for.
    pub fn update(&mut self, ask: &dyn Ask, id: &str, ticker: &str, first: Date, today: Date) -> Result<(), String> {
        let from = first.saturating_sub(EARLIER.days());
        let found = yahoo::bars(ask, ticker, from, today).map_err(|fault| fault.to_string())?;
        if found.bars.is_empty() {
            return Err("Yahoo doesn't know it".into());
        }
        let ours = self.0.entry(id.to_owned()).or_default();
        let mut before = None;
        for (day, bar) in &found.bars {
            ours.remove(day);
            ours.extend(bar.dividend.map(|amount| {
                let (close, split) = (bar.close, found.lists(*day));
                (
                    *day,
                    Paid {
                        amount,
                        close,
                        before,
                        split,
                    },
                )
            }));
            before = Some(bar.close);
        }
        Ok(())
    }

    /// Puts them on the days that we collected.
    pub fn add_to(&self, id: &str, days: &mut BTreeMap<Date, Bar>, splits: &BTreeMap<Date, Split>) {
        for (day, paid) in self.0.get(id).into_iter().flatten() {
            if let Some(bar) = days.get_mut(day) {
                bar.dividend = paid.cash(*day, bar.close, splits);
            }
        }
    }
}

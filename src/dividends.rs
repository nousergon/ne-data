//! The dividends of share classes, such as BF-B. Polygon has their prices and lists none of their dividends, so they
//! come from Yahoo. They are one list, like the splits, and made anew with each table: Yahoo writes some stock
//! dividends as cash, and only the splits that we know today can tell.

use std::collections::BTreeMap;

use jiff::{ToSpan, civil::Date};
use serde::{Deserialize, Serialize};

use crate::{
    bar::Bar,
    http::Ask,
    sources::yahoo,
    splits::{Split, leave_only_cash},
    store::Store,
};

const FILE: &str = "dividends.json";
/// No exchange is closed for so many days in a row, so the answer has the price of the day before the first one.
const EARLIER: i64 = 7;

pub fn is_share_class(ticker: &str) -> bool {
    ticker.contains('-')
}

/// By our id and day, as a part of that day's closing price. So it doesn't matter in whose shares Yahoo counts.
#[derive(Default, Deserialize, Serialize)]
pub struct ShareClasses(BTreeMap<String, BTreeMap<Date, f64>>);

impl ShareClasses {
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
    pub fn update(
        &mut self,
        ask: &dyn Ask,
        id: &str,
        ticker: &str,
        first: Date,
        today: Date,
        splits: &BTreeMap<Date, Split>,
    ) -> Result<(), String> {
        let from = first.saturating_sub(EARLIER.days());
        let mut found = yahoo::bars(ask, ticker, from, today).map_err(|fault| fault.to_string())?;
        if found.bars.is_empty() {
            return Err("Yahoo has no dividends for it".into());
        }
        leave_only_cash(splits.iter(), &mut found);
        let ours = self.0.entry(id.to_owned()).or_default();
        for (day, bar) in found.bars {
            ours.remove(&day);
            ours.extend(bar.dividend.map(|paid| (day, paid / bar.close)));
        }
        Ok(())
    }

    /// Puts them on the days that we collected.
    pub fn add_to(&self, id: &str, days: &mut BTreeMap<Date, Bar>) {
        for (day, part) in self.0.get(id).into_iter().flatten() {
            if let Some(bar) = days.get_mut(day) {
                bar.dividend = Some(part * bar.close);
            }
        }
    }
}

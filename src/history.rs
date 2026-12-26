//! What a symbol was worth before we collected it every day: one file each, fetched once when it joins.

use std::collections::BTreeMap;

use jiff::{Timestamp, ToSpan, civil::Date};
use tracing::info;

use crate::{
    bar::{About, Bar, PriceFile, Rows},
    http::Ask,
    sources::yahoo,
    splits::{Split, Splits},
    store::Store,
};

/// Two sources name the same closing price if they differ by less.
const SAME: f64 = 0.005;
/// Two vendors date the same split at most this many days apart.
const NEAR: i64 = 7;

pub struct Histories<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub splits: &'a Splits,
    /// Every day that we have a file for.
    pub sessions: &'a [Date],
    pub start: Date,
    pub now: Timestamp,
    pub today: Date,
    pub run: &'a str,
}

/// A row in the shares of some day, which may be later than its own.
pub type Series = BTreeMap<Date, (Bar, Date)>;

impl Histories<'_> {
    /// Everything known about a symbol: the days we collected, and its history for those before.
    pub fn series(&self, symbol: &str, days: &BTreeMap<Date, Bar>, listed: bool) -> (Series, Option<String>) {
        let name = format!("history/{symbol}.parquet");
        let (held, problem) = match self.held(&name) {
            Ok(held) if listed => match self.complete(symbol, &name, days, held.as_ref()) {
                Ok(new) => (new.or(held), None),
                Err(problem) => (held, Some(problem)),
            },
            Ok(held) => (held, None),
            Err(problem) => (None, Some(problem)),
        };
        let mut series = Series::new();
        if let Some(PriceFile {
            rows,
            about: About {
                shares_of: Some(shares_of),
                ..
            },
        }) = held
        {
            series.extend(rows.into_iter().map(|((day, _), bar)| (day, (bar, shares_of))));
        }
        series.extend(days.iter().map(|(day, bar)| (*day, (bar.clone(), *day))));
        (series, problem)
    }

    fn held(&self, name: &str) -> Result<Option<PriceFile>, String> {
        let read = |file| PriceFile::from_parquet(file).map_err(|e| format!("can't read {name}: {e}"));
        self.store.read(name)?.map(read).transpose()
    }

    /// Fetches the history of a symbol that is new, or that came back after a gap. `None` if ours is complete.
    fn complete(
        &self,
        symbol: &str,
        name: &str,
        days: &BTreeMap<Date, Bar>,
        held: Option<&PriceFile>,
    ) -> Result<Option<PriceFile>, String> {
        let Some(joined) = self.joined(days) else {
            return Ok(None);
        };
        if held.is_some_and(|file| file.about.shares_of >= Some(joined)) {
            return Ok(None);
        }
        let mut found = yahoo::bars(self.ask, symbol, self.start, self.today).map_err(|fault| fault.to_string())?;
        self.add_missed_splits(symbol, joined, &mut found);
        let found = found.bars;
        let both = days
            .range(joined..)
            .find_map(|(day, bar)| Some((*day, bar.close / found.get(day)?.close)));
        let (joined, times) = both.ok_or("no day that both we and Yahoo have")?;
        let times = self.shares(symbol, joined, times);
        let rows: Rows = found
            .range(..joined)
            .map(|(day, bar)| ((*day, symbol.to_owned()), bar.in_other_shares(times, times)))
            .collect();
        if let Some(held) = held.filter(|held| held.rows.len() * 95 > rows.len() * 100) {
            return Err(format!(
                "Yahoo sent {} days and we have {}, so ours stay",
                rows.len(),
                held.rows.len()
            ));
        }
        info!(symbol, days = rows.len(), %joined, times, "new history");
        let about = About {
            run: self.run.into(),
            written_at: self.now,
            shares_of: Some(joined),
            ..About::default()
        };
        let file = PriceFile { rows, about };
        self.store
            .write(name, file.to_parquet().map_err(|e| format!("can't make {name}: {e}"))?)?;
        Ok(Some(file))
    }

    /// The first day since when we have the symbol without a gap. It may be late for the newest days.
    fn joined(&self, days: &BTreeMap<Date, Bar>) -> Option<Date> {
        let newest_first = self.sessions.iter().rev().copied();
        newest_first
            .skip_while(|day| !days.contains_key(day))
            .take_while(|day| days.contains_key(day))
            .last()
    }

    /// Yahoo leaves out some splits. A large one shows as a step in its prices, a small one is not on its list.
    fn add_missed_splits(&self, symbol: &str, joined: Date, found: &mut yahoo::Found) {
        for (on, split) in self.splits.of(symbol).filter(|(on, _)| *on <= joined) {
            let before = found.bars.range(..on).next_back().map(|(_, bar)| bar.close);
            let after = found
                .bars
                .range(on..)
                .next()
                .map(|(_, bar)| bar.open.unwrap_or(bar.close));
            let (Some(before), Some(after)) = (before, after) else {
                continue;
            };
            let near = on.saturating_sub(NEAR.days())..=on.saturating_add(NEAR.days());
            let listed = found.splits.range(near).next().is_some();
            // Yahoo writes some stock dividends as cash.
            let as_cash = found.bars.get(&on).and_then(|bar| bar.dividend).unwrap_or(0.0);
            let as_cash = as_cash / before >= 1.0 - 1.0 / split.ratio();
            let missed = if split.visible() {
                split.seen_between(before, after)
            } else {
                !listed && !as_cash
            };
            if missed {
                info!(symbol, %on, from = split.from, to = split.to, "Yahoo missed this split");
                let (price, shares) = split.factors();
                for (_, bar) in found.bars.range_mut(..on) {
                    *bar = bar.in_other_shares(price, shares);
                }
            }
        }
    }

    /// How to turn Yahoo's prices into those that were traded on that day. Yahoo may or may not have applied the
    /// splits since then, so the price that we have from that day decides.
    fn shares(&self, symbol: &str, day: Date, measured: f64) -> f64 {
        let since: f64 = self
            .splits
            .of(symbol)
            .filter(|(on, _)| *on > day)
            .map(|(_, split)| Split::ratio(split))
            .product();
        [1.0, since]
            .into_iter()
            .find(|times| (measured / times - 1.0).abs() < SAME)
            .unwrap_or(measured)
    }
}

//! What a symbol was worth before we collected it every day: one file each, fetched once when it joins.

use std::collections::BTreeMap;

use jiff::{Timestamp, civil::Date};
use tracing::info;

use crate::{
    bar::{About, Bar, PriceFile, Rows},
    http::Ask,
    sources::yahoo,
    splits::{Split, leave_only_cash},
    store::Store,
};

/// Two sources name the same closing price if they differ by less.
const SAME: f64 = 0.005;

pub struct Histories<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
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
    /// It is kept by our id, and asked for by today's ticker, which is `None` if the stock isn't on our list.
    pub fn series(
        &self,
        id: &str,
        ticker: Option<&str>,
        days: &BTreeMap<Date, Bar>,
        splits: &BTreeMap<Date, Split>,
    ) -> (Series, Option<String>) {
        let name = format!("history/{id}.parquet");
        let (held, problem) = match self.held(&name) {
            Ok(held) => match ticker.map(|ticker| self.complete(ticker, &name, days, splits, held.as_ref())) {
                Some(Ok(new)) => (new.or(held), None),
                Some(Err(problem)) => (held, Some(problem)),
                None => (held, None),
            },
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

    /// Fetches the history of a symbol that is new, that came back after a gap, or that had a split we didn't know. `None` if ours is complete.
    fn complete(
        &self,
        symbol: &str,
        name: &str,
        days: &BTreeMap<Date, Bar>,
        splits: &BTreeMap<Date, Split>,
        held: Option<&PriceFile>,
    ) -> Result<Option<PriceFile>, String> {
        let Some(joined) = self.joined(days) else {
            return Ok(None);
        };
        // A split that became known later, or was taken back, makes a history wrong.
        let known = |until: Date| splits.range(..=until).map(|(on, _)| *on).collect::<Vec<_>>();
        let good = |about: &About| {
            about
                .shares_of
                .is_some_and(|day| day >= joined && about.splits == known(day))
        };
        if held.is_some_and(|file| good(&file.about)) {
            return Ok(None);
        }
        let mut found = yahoo::bars(self.ask, symbol, self.start, self.today).map_err(|fault| fault.to_string())?;
        leave_only_cash(splits.range(..=joined), &mut found);
        add_missed_splits(symbol, splits.range(..=joined), &mut found);
        let found = found.bars;
        let both = days
            .range(joined..)
            .find_map(|(day, bar)| Some((*day, bar.close / found.get(day)?.close)));
        let (joined, times) = both.ok_or("no day that both we and Yahoo have")?;
        let since = splits
            .range(joined..)
            .filter(|(on, _)| **on > joined)
            .map(|(_, split)| split.ratio())
            .product();
        let times = shares(times, since);
        let convert = |(day, bar): (&Date, &Bar)| (*day, bar.in_other_shares(times, times));
        let mut bars: BTreeMap<Date, Bar> = found.range(..joined).map(convert).collect();
        if let Some(held) = held {
            keep_missed_days(&held.rows, joined, &mut bars)?;
        }
        let rows: Rows = bars
            .into_iter()
            .map(|(day, bar)| ((day, symbol.to_owned()), bar))
            .collect();
        info!(symbol, days = rows.len(), %joined, times, "new history");
        let about = About {
            run: self.run.into(),
            written_at: self.now,
            shares_of: Some(joined),
            splits: known(joined),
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
}

/// Yahoo can leave out a day that it had before. The nearest day that both have says how to count ours in the new
/// shares.
fn keep_missed_days(ours: &Rows, joined: Date, bars: &mut BTreeMap<Date, Bar>) -> Result<(), String> {
    let both = |((day, _), old): (&(Date, String), &Bar)| {
        let new = bars.get(day)?;
        let volumes = old.volume.zip(new.volume).filter(|(old, new)| *old > 0.0 && *new > 0.0);
        Some((
            *day,
            (new.close / old.close, volumes.map_or(1.0, |(old, new)| old / new)),
        ))
    };
    let both: BTreeMap<Date, (f64, f64)> = ours.iter().filter_map(both).collect();
    for ((day, _), bar) in ours.range(..(joined, String::new())) {
        if !bars.contains_key(day) {
            let nearest = both.range(day..).next().or_else(|| both.range(..day).next_back());
            let (_, (price, shares)) = nearest.ok_or("the new answer has no day in common with our history")?;
            bars.insert(*day, bar.in_other_shares(*price, *shares));
        }
    }
    Ok(())
}

/// Yahoo leaves out some splits. A large one shows as a step in its prices, a small one is not on its list.
fn add_missed_splits<'a>(symbol: &str, splits: impl Iterator<Item = (&'a Date, &'a Split)>, found: &mut yahoo::Found) {
    for (on, split) in splits {
        let before = found.bars.range(..on).next_back().map(|(_, bar)| bar.close);
        let after = found
            .bars
            .range(on..)
            .next()
            .map(|(_, bar)| bar.open.unwrap_or(bar.close));
        let (Some(before), Some(after)) = (before, after) else {
            continue;
        };
        let missed = if split.visible() {
            split.seen_between(before, after)
        } else {
            !found.lists(*on)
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

/// How to turn Yahoo's prices into those that were traded on a day. Yahoo may or may not have applied the splits since
/// then, so the price that we have from that day decides.
fn shares(measured: f64, since: f64) -> f64 {
    [1.0, since]
        .into_iter()
        .find(|times| (measured / times - 1.0).abs() < SAME)
        .unwrap_or(measured)
}

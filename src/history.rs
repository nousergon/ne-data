//! What a symbol was worth before we collected it every day: one file for each time that it joined. It keeps what
//! Yahoo said then. That is corrected anew for each table, with the splits known by then, also when the symbol has left.

use std::collections::BTreeMap;

use jiff::{Timestamp, civil::Date};
use tracing::info;

use crate::{
    bar::{About, Bar, PriceFile, Rows},
    http::Ask,
    securities::Securities,
    sources::yahoo,
    splits::{Split, leave_only_cash},
    store::Store,
};

/// Two sources name the same closing price if they differ by less.
const SAME: f64 = 0.005;

pub struct Histories<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub securities: &'a Securities,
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
        let mut series = Series::new();
        let mut problem = None;
        let mut answers = self.held(id).unwrap_or_else(|e| {
            problem = Some(e);
            Vec::new()
        });
        if let (Some(ticker), None) = (ticker, &problem) {
            match self.complete(id, ticker, days, answers.last()) {
                Ok(new) => answers.extend(new),
                Err(e) => problem = Some(e),
            }
        }
        // A day that Yahoo left out later comes from an older answer.
        for answer in answers {
            match corrected(id, answer, days, splits) {
                Some(before) => series.extend(before),
                None => problem = Some("we lost the day on which its history meets our prices".into()),
            }
        }
        series.extend(days.iter().map(|(day, bar)| (*day, (bar.clone(), *day))));
        (series, problem)
    }

    /// All that Yahoo said about its past, the newest last.
    fn held(&self, id: &str) -> Result<Vec<PriceFile>, String> {
        let mut answers = Vec::new();
        for former in self.securities.former_ids(id) {
            answers.extend(self.folder(former)?);
        }
        answers.extend(self.folder(id)?);
        answers.sort_by_key(|file| file.about.joined);
        Ok(answers)
    }

    fn folder(&self, id: &str) -> Result<Vec<PriceFile>, String> {
        let folder = format!("history/{id}");
        let read = |file: String| {
            let name = format!("{folder}/{file}");
            let file = self.store.read(&name)?.ok_or_else(|| format!("{name} is gone"))?;
            PriceFile::from_parquet(file).map_err(|e| format!("can't read {name}: {e}"))
        };
        self.store.list(&folder)?.into_iter().map(read).collect()
    }

    /// Fetches the history of a symbol that is new, or that came back after a gap. `None` if ours is complete.
    fn complete(
        &self,
        id: &str,
        symbol: &str,
        days: &BTreeMap<Date, Bar>,
        held: Option<&PriceFile>,
    ) -> Result<Option<PriceFile>, String> {
        let Some(joined) = self.joined(days) else {
            return Ok(None);
        };
        if held.is_some_and(|file| file.about.joined >= Some(joined)) {
            return Ok(None);
        }
        let found = yahoo::bars(self.ask, symbol, self.start, self.today).map_err(|fault| fault.to_string())?;
        let mut bars = found.bars;
        let both = days.range(joined..).find(|(day, _)| bars.contains_key(day));
        let (joined, _) = both.ok_or("no day that both we and Yahoo have")?;
        bars.retain(|day, _| day <= joined);
        let rows: Rows = bars
            .into_iter()
            .map(|(day, bar)| ((day, symbol.to_owned()), bar))
            .collect();
        info!(symbol, days = rows.len(), %joined, "new history");
        let about = About {
            run: self.run.into(),
            written_at: self.now,
            joined: Some(*joined),
            yahoo_splits: found.splits,
            ..About::default()
        };
        let file = PriceFile { rows, about };
        let name = format!("history/{id}/{joined}.parquet");
        self.store
            .write(&name, file.to_parquet().map_err(|e| format!("can't make {name}: {e}"))?)?;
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

/// The days before we collected it, in the shares of the day on which both meet.
fn corrected(id: &str, held: PriceFile, days: &BTreeMap<Date, Bar>, splits: &BTreeMap<Date, Split>) -> Option<Series> {
    let mut found = yahoo::Found {
        bars: held.rows.into_iter().map(|((day, _), bar)| (day, bar)).collect(),
        splits: held.about.yahoo_splits,
        currency: None,
        newest: None,
    };
    let joined = held.about.joined?;
    let measured = days.get(&joined)?.close / found.bars.get(&joined)?.close;
    leave_only_cash(splits.range(..=joined), &mut found);
    add_missed_splits(id, splits.range(..=joined), &mut found);
    let since = splits
        .range(joined..)
        .filter(|(on, _)| **on > joined)
        .map(|(_, split)| split.ratio())
        .product();
    let times = shares(measured, since);
    let before = found.bars.range(..joined);
    let convert = |(day, bar): (&Date, &Bar)| (*day, (bar.in_other_shares(times, times), joined));
    Some(before.map(convert).collect())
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

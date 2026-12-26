//! The job that keeps the last days of prices complete. It can run at any time and as often as you like: the evening
//! run adds today from Yahoo, the morning run settles the days before, and either repairs what an earlier one missed.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
    thread,
};

use jiff::{ToSpan, ZonedDateTime, civil::Date};
use tracing::{Span, info, warn};

use crate::{
    bar::{About, Bars, DayFile},
    config::Level,
    http::{Ask, Fault},
    merge::merge,
    sources::{fred, polygon, yahoo},
    store::Store,
};

/// New York time. Before it, the evening's figures still change.
const EVENING: jiff::civil::Time = jiff::civil::time(18, 15, 0, 0);
/// Less than this share of the symbols fails the run. A few are always late, such as mutual funds.
const ENOUGH: f64 = 0.95;
const YAHOO_AT_ONCE: usize = 8;

pub struct Prices<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub symbols: BTreeSet<String>,
    pub levels: &'a BTreeMap<String, Level>,
    pub polygon_key: Option<String>,
    pub fred_key: Option<String>,
    /// In New York.
    pub now: ZonedDateTime,
    pub run: String,
}

pub fn file_name(day: Date) -> String {
    format!("prices/{day}.parquet")
}

/// A day as it takes shape.
struct Draft {
    day: Date,
    held: Option<DayFile>,
    bars: Bars,
    disputed: Vec<String>,
}

impl Prices<'_> {
    /// Fails only if a source is down or a day lacks many prices, and even then it keeps all it got. A single symbol
    /// never fails a run: the file and the log name it, and the next runs try it again.
    pub fn collect(&self, days: usize) -> Result<(), String> {
        let mut problems = Vec::new();
        let mut drafts = Vec::new();
        for day in self.days(days) {
            match self.settle(day, &mut problems) {
                Ok(Some(draft)) => drafts.push(draft),
                Ok(None) => info!(%day, "the exchange was closed"),
                Err(problem) => problems.push(format!("{day}: {problem}")),
            }
        }
        self.settle_levels(&mut drafts, &mut problems);
        let unanswered = self.fill_gaps(&mut drafts);
        for draft in drafts {
            let day = draft.day;
            if let Err(problem) = self.finish(draft, &unanswered) {
                problems.push(format!("{day}: {problem}"));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// The last weekdays whose evening has come, newest first.
    fn days(&self, count: usize) -> Vec<Date> {
        let today = self.now.date();
        let newest = if self.now.time() < EVENING {
            today.saturating_sub(1.day())
        } else {
            today
        };
        newest
            .series(-1.day())
            .filter(|day| day.weekday().to_monday_one_offset() < 6)
            .take(count)
            .collect()
    }

    fn wanted(&self) -> impl Iterator<Item = &String> {
        self.symbols.iter().chain(self.levels.keys())
    }

    /// What we hold of that day, and what Polygon says once the day has ended. `None` if the exchange was closed.
    fn settle(&self, day: Date, problems: &mut Vec<String>) -> Result<Option<Draft>, String> {
        let name = file_name(day);
        let held = match self.store.read(&name)? {
            Some(file) => Some(DayFile::from_parquet(day, file).map_err(|e| format!("can't read {name}: {e}"))?),
            None => None,
        };
        let bars = held.as_ref().map(|file| file.bars.clone()).unwrap_or_default();
        let mut draft = Draft {
            day,
            held,
            bars,
            disputed: Vec::new(),
        };
        if let Some(key) = self.polygon_key.as_ref().filter(|_| day < self.now.date()) {
            match polygon::day(self.ask, key, day) {
                Ok(all) if all.is_empty() => return Ok(None),
                Ok(mut all) => {
                    all.retain(|symbol, _| self.symbols.contains(symbol));
                    draft.disputed.extend(merge(&mut draft.bars, all));
                }
                // What Yahoo has is better than nothing, but the run still fails.
                Err(fault) => problems.push(format!("{day}: {fault}")),
            }
        }
        Ok(Some(draft))
    }

    fn settle_levels(&self, drafts: &mut [Draft], problems: &mut Vec<String>) {
        let (Some(key), Some(first), Some(last)) = (
            &self.fred_key,
            drafts.last().map(|d| d.day),
            drafts.first().map(|d| d.day),
        ) else {
            return;
        };
        for (name, level) in self.levels {
            let Some(series) = &level.fred else { continue };
            match fred::level(self.ask, key, series, first, last) {
                Ok(mut found) => {
                    for draft in &mut *drafts {
                        let new = found.remove(&draft.day).map(|bar| (name.clone(), bar));
                        draft.disputed.extend(merge(&mut draft.bars, new.into_iter().collect()));
                    }
                }
                Err(fault) => problems.push(format!("{name}: {fault}")),
            }
        }
    }

    /// Asks Yahoo once for each symbol that any of the days lacks. Returns the failures.
    fn fill_gaps(&self, drafts: &mut [Draft]) -> Vec<Fault> {
        let gap = |symbol: &String| {
            let name = match self.levels.get(symbol) {
                Some(level) => level.yahoo.as_ref()?,
                None => symbol,
            };
            // The days are newest first.
            let from = drafts.iter().rev().find(|draft| !draft.bars.contains_key(symbol))?.day;
            Some((symbol.clone(), name.clone(), from))
        };
        let gaps: Vec<_> = self.wanted().filter_map(gap).collect();
        let waiting = Mutex::new(gaps.iter());
        let drafts = Mutex::new(drafts);
        let failures = Mutex::new(Vec::new());
        let run = Span::current();
        thread::scope(|scope| {
            for _ in 0..YAHOO_AT_ONCE.min(gaps.len()) {
                scope.spawn(|| {
                    let _run = run.enter();
                    let next = || waiting.lock().ok()?.next();
                    while let Some((symbol, name, from)) = next() {
                        match yahoo::bars(self.ask, name, *from, self.now.date()) {
                            Ok(mut found) => {
                                let Ok(mut drafts) = drafts.lock() else { return };
                                // What Yahoo has from before a split may not be as traded, so it stays a gap.
                                for draft in drafts.iter_mut().filter(|draft| Some(draft.day) >= found.last_split) {
                                    let new = found
                                        .bars
                                        .remove(&draft.day)
                                        .filter(|_| !draft.bars.contains_key(symbol));
                                    draft.bars.extend(new.map(|bar| (symbol.clone(), bar)));
                                }
                            }
                            Err(fault) => {
                                warn!(symbol, %fault, "no answer");
                                let Ok(mut failures) = failures.lock() else { return };
                                failures.push(fault);
                            }
                        }
                    }
                });
            }
        });
        failures.into_inner().unwrap_or_default()
    }

    fn finish(&self, draft: Draft, unanswered: &[Fault]) -> Result<(), String> {
        let Draft {
            day,
            held,
            bars,
            disputed,
        } = draft;
        let wanted = self.wanted().count().max(1) as f64;
        if bars.is_empty() && 1.0 - unanswered.len() as f64 / wanted >= ENOUGH {
            info!(%day, "no source has a price, so the exchange was closed");
            return Ok(());
        }
        let missing: Vec<String> = self
            .wanted()
            .filter(|symbol| !bars.contains_key(*symbol))
            .cloned()
            .collect();
        let share = 1.0 - missing.len() as f64 / wanted;
        let settled = bars.values().filter(|bar| bar.source.settled()).count();
        let same = held.is_some_and(|h| h.bars == bars && h.about.missing == missing && h.about.disputed == disputed);
        info!(%day, rows = bars.len(), settled, missing = missing.len(), disputed = disputed.len(), changed = !same, "day");
        if !missing.is_empty() || !disputed.is_empty() {
            warn!(%day, missing = missing.join(" "), disputed = disputed.join(" "), "not every symbol");
        }
        if !same && !bars.is_empty() {
            let about = About {
                run: self.run.clone(),
                written_at: self.now.timestamp(),
                missing,
                disputed,
            };
            let name = file_name(day);
            let file = DayFile { day, bars, about }
                .to_parquet()
                .map_err(|e| format!("can't make {name}: {e}"))?;
            self.store.write(&name, file)?;
        }
        match unanswered.first() {
            _ if share >= ENOUGH => Ok(()),
            Some(fault) => Err(format!("{:.0}% of the symbols have a price: {fault}", share * 100.0)),
            None => Err(format!("{:.0}% of the symbols have a price", share * 100.0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::bar::Source;

    /// Thursday, Friday and Monday, with the weekend between them.
    const THURSDAY: Date = jiff::civil::date(2026, 3, 5);
    const FRIDAY: Date = jiff::civil::date(2026, 3, 6);
    const MONDAY: Date = jiff::civil::date(2026, 3, 9);

    type Answers = dyn Fn(&str) -> Result<Value, Fault> + Sync;

    struct Fake<'a>(&'a Answers);

    impl Ask for Fake<'_> {
        fn json(&self, _: &'static str, url: &str, _: Option<&str>) -> Result<Value, Fault> {
            (self.0)(url)
        }
    }

    fn yahoo_answer(bars: &[(Date, f64)], splits: Value) -> Value {
        let closes: Vec<f64> = bars.iter().map(|bar| bar.1).collect();
        let opened: Vec<i64> = bars.iter().map(|bar| opening(bar.0)).collect();
        json!({"chart": {"result": [{
            "meta": {"gmtoffset": -18000}, "timestamp": opened, "events": {"splits": splits},
            "indicators": {"quote": [{"close": closes, "open": closes, "high": closes, "low": closes,
                                      "volume": vec![600; closes.len()]}]}
        }]}})
    }

    fn opening(day: Date) -> i64 {
        day.at(9, 30, 0, 0)
            .in_tz("America/New_York")
            .unwrap()
            .timestamp()
            .as_second()
    }

    fn polygon_answer(bars: &[(&str, f64)]) -> Value {
        let row = |(name, close): &(&str, f64)| json!({"T": name, "o": close, "h": close, "l": close, "c": close, "v": 1, "vw": close});
        json!({"results": bars.iter().map(row).collect::<Vec<_>>()})
    }

    struct Desk {
        _folder: TempDir,
        store: Store,
    }

    impl Desk {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
            Self { _folder: folder, store }
        }

        fn run(
            &self,
            symbols: &[&str],
            at: jiff::civil::DateTime,
            polygon: bool,
            answers: &Answers,
        ) -> Result<(), String> {
            let prices = Prices {
                ask: &Fake(answers),
                store: &self.store,
                symbols: symbols.iter().map(|s| (*s).to_owned()).collect(),
                levels: &BTreeMap::new(),
                polygon_key: polygon.then(String::new),
                fred_key: None,
                now: at.in_tz("America/New_York").unwrap(),
                run: "test".into(),
            };
            prices.collect(2)
        }

        fn day(&self, day: Date) -> Option<DayFile> {
            let file = self.store.read(&file_name(day)).unwrap()?;
            Some(DayFile::from_parquet(day, file).unwrap())
        }
    }

    #[test]
    fn one_symbol_stops_the_others() {
        let desk = Desk::new();
        let names: Vec<String> = (0..40).map(|n| format!("S{n}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).chain(["GONE"]).collect();
        let answers = |url: &str| {
            if url.contains("/GONE") {
                Err(Fault::Failed("yahoo", "answered 500".into()))
            } else {
                Ok(yahoo_answer(&[(FRIDAY, 5.0)], json!({})))
            }
        };
        desk.run(&names, FRIDAY.at(19, 0, 0, 0), false, &answers).unwrap();
        let day = desk.day(FRIDAY).unwrap();
        assert_eq!((day.bars.len(), day.about.missing), (40, vec!["GONE".to_owned()]));
    }

    #[test]
    fn yesterdays_price_is_sold_as_todays() {
        let desk = Desk::new();
        let answers = |_: &str| Ok(yahoo_answer(&[(THURSDAY, 5.0)], json!({})));
        desk.run(&["AAA"], FRIDAY.at(19, 0, 0, 0), false, &answers).unwrap();
        assert!(desk.day(THURSDAY).is_some());
        assert_eq!(desk.day(FRIDAY), None);
    }

    #[test]
    fn yahoos_price_from_before_a_split_passes_as_traded() {
        let desk = Desk::new();
        let split = json!({"1": {"date": opening(MONDAY), "splitRatio": "3:1"}});
        let answers = move |_: &str| Ok(yahoo_answer(&[(FRIDAY, 5.0), (MONDAY, 5.0)], split.clone()));
        desk.run(&["AAA"], MONDAY.at(19, 0, 0, 0), false, &answers).unwrap();
        assert_eq!(desk.day(FRIDAY), None);
        assert_eq!(desk.day(MONDAY).unwrap().bars["AAA"].close, 5.0);
    }

    #[test]
    fn a_day_that_failed_stays_empty() {
        let desk = Desk::new();
        let down = |_: &str| Err(Fault::Failed("yahoo", "can't be reached".into()));
        desk.run(&["AAA", "BRK-B"], FRIDAY.at(19, 0, 0, 0), false, &down)
            .unwrap_err();
        assert_eq!(desk.day(FRIDAY), None);

        // The next morning Polygon has one of the two, and Yahoo fills in the other.
        let answers = |url: &str| {
            let friday = url.contains(&format!("/{FRIDAY}"));
            if url.contains("polygon") {
                return Ok(polygon_answer(if friday {
                    &[("BRK.B", 7.0), ("OTHER", 1.0)]
                } else {
                    &[]
                }));
            }
            Ok(yahoo_answer(&[(FRIDAY, 5.0)], json!({})))
        };
        desk.run(
            &["AAA", "BRK-B"],
            FRIDAY.tomorrow().unwrap().at(6, 0, 0, 0),
            true,
            &answers,
        )
        .unwrap();
        let day = desk.day(FRIDAY).unwrap();
        let held: Vec<_> = day
            .bars
            .iter()
            .map(|(name, bar)| (name.as_str(), bar.close, bar.source))
            .collect();
        assert_eq!(held, [("AAA", 5.0, Source::Yahoo), ("BRK-B", 7.0, Source::Polygon)]);
        assert_eq!(desk.day(THURSDAY), None);
    }

    #[test]
    fn a_stock_that_left_our_list_loses_its_past() {
        let desk = Desk::new();
        let answers = |_: &str| Ok(yahoo_answer(&[(FRIDAY, 5.0), (MONDAY, 6.0)], json!({})));
        desk.run(&["AAA", "BBB"], FRIDAY.at(19, 0, 0, 0), false, &answers)
            .unwrap();
        desk.run(&["BBB"], MONDAY.at(19, 0, 0, 0), false, &answers).unwrap();
        assert_eq!(desk.day(FRIDAY).unwrap().bars.len(), 2);
        assert_eq!(desk.day(MONDAY).unwrap().bars.len(), 1);
    }

    #[test]
    fn a_source_that_is_down_looks_like_success() {
        let desk = Desk::new();
        let answers = |url: &str| {
            if url.contains("polygon") {
                Err(Fault::Failed("polygon", "answered 403".into()))
            } else {
                Ok(yahoo_answer(&[(FRIDAY, 5.0)], json!({})))
            }
        };
        let problem = desk.run(&["AAA"], MONDAY.at(6, 0, 0, 0), true, &answers).unwrap_err();
        assert!(problem.contains("2026-03-06: polygon answered 403"), "{problem}");
        assert_eq!(desk.day(FRIDAY).unwrap().bars["AAA"].close, 5.0);
    }
}

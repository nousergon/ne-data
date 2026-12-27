//! The job that keeps the last days of prices complete. It can run at any time and as often as you like: the evening
//! run adds today from Yahoo, the morning run settles the days before, and either repairs what an earlier one missed.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{ToSpan, ZonedDateTime, civil::Date};
use tracing::{info, warn};

use crate::{
    bar::{About, Bar, Bars, PriceFile, Rows, Source},
    config::Level,
    dividends::{Dividends, Request},
    http::{Ask, Fault, at_once},
    members::Symbols,
    merge::{Apart, merge},
    sources::{fred, polygon, yahoo},
    splits::Splits,
    store::Store,
};

/// New York time. Before it, the evening's figures still change.
const EVENING: jiff::civil::Time = jiff::civil::time(18, 15, 0, 0);
/// Less than this share of the symbols fails the run. A few are always late, such as mutual funds.
const ENOUGH: f64 = 0.95;
const FOLDER: &str = "prices";
/// For so many days, a day that isn't complete is asked for again.
const PATIENCE: i64 = 30;
/// Polygon misses a stock for a day or two. A ticker that nobody had for so many days in a row is a new one.
const PAUSE: usize = 5;
/// No exchange is closed for so many days in a row. So a stock that was traded by a day has a price from before it.
const EARLIER: i64 = 7;
/// So many days are collected together, and saved together.
const AT_ONCE: usize = 25;

pub struct Prices<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub symbols: &'a Symbols,
    pub levels: &'a BTreeMap<String, Level>,
    pub polygon_key: Option<String>,
    pub fred_key: Option<String>,
    /// How far back the list of splits goes.
    pub start: Date,
    /// In New York.
    pub now: ZonedDateTime,
    pub run: &'a str,
}

pub fn file_name(day: Date) -> String {
    format!("{FOLDER}/{day}.parquet")
}

/// Every daily file, oldest first.
pub fn files(store: &Store) -> Result<Vec<(Date, PriceFile)>, String> {
    let mut files = Vec::new();
    for name in store.list(FOLDER)? {
        let name = format!("{FOLDER}/{name}");
        let Some(file) = store.read(&name)? else { continue };
        let file = PriceFile::from_parquet(file).map_err(|e| format!("can't read {name}: {e}"))?;
        let day = file.rows.keys().next().map(|(day, _)| *day);
        files.extend(day.map(|day| (day, file)));
    }
    Ok(files)
}

/// A day as it takes shape.
struct Draft {
    day: Date,
    held: Option<PriceFile>,
    bars: Bars,
    apart: Apart,
    /// The exchange was open: we have prices, Polygon has, or Yahoo has for most symbols.
    open: bool,
    /// Polygon's list for that day has come.
    listed: bool,
    /// We have no whole list of dividends for it.
    without_dividends: bool,
}

/// Which of our tickers Polygon's list of all stocks lacked, for each day.
#[derive(Default)]
struct Gaps(BTreeMap<Date, BTreeSet<String>>);

impl Gaps {
    /// A stock on our list trades every day, and an exchange gives a ticker to another company only after a pause. So
    /// before such a pause it was another company's.
    fn are_between(&self, symbol: &String, day: Date) -> bool {
        let later: Vec<&BTreeSet<String>> = self.0.range(day..).map(|(_, lacks)| lacks).collect();
        later
            .windows(PAUSE)
            .any(|days| days.iter().all(|lacks| lacks.contains(symbol)))
    }
}

/// Whether the dividends of a day aren't what Polygon says by now.
fn undivided(day: Date, file: &PriceFile, dividends: &Dividends) -> bool {
    let listed = file.rows.values().any(|bar| bar.source == Source::Polygon);
    let differs =
        |((_, symbol), bar): (&(Date, String), &Bar)| bar.dividend != owed(day, symbol, bar, listed, dividends);
    file.about.without_dividends || (dividends.cover(day) && file.rows.iter().any(differs))
}

/// What Polygon says that a price lacks. If its list of prices is there but lacks the ticker, another company may have
/// had it.
fn owed(day: Date, symbol: &str, bar: &Bar, listed: bool, dividends: &Dividends) -> Option<f64> {
    let known = bar.source == Source::Polygon || !listed;
    dividends.on(day, symbol).filter(|_| known)
}

impl Prices<'_> {
    /// Fails only if a source is down or a day lacks many prices, and even then it keeps all it got. A single symbol
    /// never fails a run: the file and the log name it, and the next runs try it again.
    pub fn collect(&self, days: usize) -> Result<(), String> {
        let mut problems = Vec::new();
        let mut splits = Splits::read(self.store)?;
        if let Some(key) = &self.polygon_key {
            let updated = splits.update(self.ask, key, self.store, self.start, self.now.date());
            problems.extend(updated.err().map(|problem| format!("splits: {problem}")));
        }
        let recent = self.days(days);
        let mut dividends = Dividends::default();
        if let (Some(key), Some(first)) = (&self.polygon_key, recent.last()) {
            dividends = Dividends::read(self.store)?;
            let mut first = *first;
            if dividends.since().is_none() {
                let files = files(self.store)?;
                dividends.begin(&files);
                first = files.first().map_or(first, |(day, _)| first.min(*day));
            }
            let request = Request {
                ask: self.ask,
                key,
                first,
                today: self.now.date(),
                now: self.now.timestamp(),
                run: self.run,
                ours: &|symbol| self.symbols.listed.contains(symbol),
            };
            if let Err(problem) = dividends.update(&request, self.store) {
                problems.push(format!("dividends: {problem}"));
                // The prices never have what isn't saved.
                dividends = Dividends::read(self.store)?;
            }
        }
        let older = match recent.last() {
            Some(first) => self.unfinished(*first, &dividends)?,
            None => Vec::new(),
        };
        let mut days = Vec::new();
        let mut done = Vec::new();
        let mut gaps = Gaps::default();
        for day in recent.into_iter().chain(older) {
            let Some(file) = self.held(day)?.filter(|file| self.is_final(day, file, &dividends)) else {
                days.push(day);
                continue;
            };
            let known = file.rows.iter().filter(|(_, bar)| bar.source == Source::Polygon);
            let known: BTreeSet<&String> = known.map(|((_, symbol), _)| symbol).collect();
            self.note_gaps(&mut gaps, day, |symbol| known.contains(symbol));
            done.push((day, file));
        }
        for days in days.chunks(AT_ONCE) {
            self.complete(days, &dividends, &mut gaps, &mut problems);
        }
        // By now we know every pause, so a price that was saved before we did shows.
        let wrong = done.into_iter().filter(|(day, file)| {
            let mut settled = file.rows.iter().filter(|(_, bar)| bar.source == Source::Polygon);
            settled.any(|((_, symbol), _)| self.is_anothers(&gaps, symbol, *day))
        });
        let wrong: Vec<Date> = wrong.map(|(day, _)| day).collect();
        for days in wrong.chunks(AT_ONCE) {
            self.complete(days, &dividends, &mut gaps, &mut problems);
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// Prices don't change after a month, and a day for which every source answered for every symbol is done. So a long
    /// run that broke off goes on where it was, and a new symbol gets the old days that are asked for.
    fn is_final(&self, day: Date, held: &PriceFile, dividends: &Dividends) -> bool {
        let asked =
            |symbol: &String| held.rows.contains_key(&(day, symbol.clone())) || held.about.missing.contains(symbol);
        let settled = || held.rows.values().any(|bar| bar.source == Source::Polygon);
        day < self.now.date().saturating_sub(PATIENCE.days())
            && held.about.answered
            && !undivided(day, held, dividends)
            && self.wanted().all(asked)
            && (self.polygon_key.is_none() || settled())
    }

    fn note_gaps(&self, gaps: &mut Gaps, day: Date, known: impl Fn(&String) -> bool) {
        let lacks = self.symbols.listed.iter().filter(|symbol| !known(symbol));
        gaps.0.insert(day, lacks.cloned().collect());
    }

    /// Whether Polygon's price of that day is another company's. A stock that left has no later prices to tell by.
    fn is_anothers(&self, gaps: &Gaps, symbol: &String, day: Date) -> bool {
        !self.symbols.departed.contains(symbol) && self.symbols.listed.contains(symbol) && gaps.are_between(symbol, day)
    }

    /// Some days in a row, newest first. They are saved before the next ones begin.
    fn complete(&self, days: &[Date], dividends: &Dividends, gaps: &mut Gaps, problems: &mut Vec<String>) {
        let before = problems.len();
        let mut drafts = Vec::new();
        for day in days {
            match self.settle(*day, gaps, problems) {
                Ok(draft) => drafts.push(draft),
                Err(problem) => problems.push(format!("{day}: {problem}")),
            }
        }
        self.settle_levels(&mut drafts, problems);
        let unanswered = self.fill_gaps(&mut drafts);
        self.add_dividends(&mut drafts, dividends);
        let answered = unanswered.is_empty() && problems.len() == before;
        for draft in drafts {
            let day = draft.day;
            if let Err(problem) = self.finish(draft, &unanswered, answered) {
                problems.push(format!("{day}: {problem}"));
            }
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

    /// The weekdays before `end`, newest first, that Polygon or Yahoo may still complete: those on which a symbol lacks
    /// what it has on another day, a price or a settled one, and those whose dividends aren't what Polygon says by now. A
    /// fund that only Yahoo knows is no reason to ask again.
    fn unfinished(&self, end: Date, dividends: &Dividends) -> Result<Vec<Date>, String> {
        let patient = self.now.date().saturating_sub(PATIENCE.days());
        // The dividends of every day are compared, because any earlier run may have failed to pass a change on.
        let since = dividends.since().map_or(patient, |since| since.min(patient));
        let mut files = BTreeMap::new();
        for day in self.now.date().series(-1.day()).take_while(|day| *day >= since) {
            if let Some(file) = self.held(day)? {
                files.insert(day, file);
            }
        }
        // 0 is no price, 1 one from Yahoo, 2 a settled one.
        let state = |day: Date, symbol: &String| {
            let bar = files.get(&day).and_then(|file| file.rows.get(&(day, symbol.clone())));
            bar.map_or(0, |bar| 1 + u8::from(bar.source.settled()))
        };
        let best: Vec<(&String, u8)> = self
            .wanted()
            .map(|symbol| {
                let states = files.range(patient..).map(|(day, _)| state(*day, symbol));
                (symbol, states.max().unwrap_or(0))
            })
            .collect();
        let Some(first) = files.keys().next().copied() else {
            return Ok(Vec::new());
        };
        // A weekday without a file is a holiday, or a day that every run missed.
        let unfinished = |day: &Date| {
            let undivided = || files.get(day).is_some_and(|file| undivided(*day, file, dividends));
            let lacks = || *day >= patient && best.iter().any(|(symbol, best)| state(*day, symbol) < *best);
            day.weekday().to_monday_one_offset() < 6 && (lacks() || undivided())
        };
        let days = end.series(-1.day()).skip(1).take_while(|day| *day >= first);
        Ok(days.filter(unfinished).collect())
    }

    fn held(&self, day: Date) -> Result<Option<PriceFile>, String> {
        let name = file_name(day);
        let file = self.store.read(&name)?;
        file.map(|file| PriceFile::from_parquet(file).map_err(|e| format!("can't read {name}: {e}")))
            .transpose()
    }

    fn wanted(&self) -> impl Iterator<Item = &String> {
        self.symbols.listed.iter().chain(self.levels.keys())
    }

    /// What we hold of that day, and what Polygon says once the day has ended.
    fn settle(&self, day: Date, gaps: &mut Gaps, problems: &mut Vec<String>) -> Result<Draft, String> {
        let held = self.held(day)?;
        let rows = held.iter().flat_map(|file| &file.rows);
        let bars = rows.map(|((_, symbol), bar)| (symbol.clone(), bar.clone())).collect();
        let mut draft = Draft {
            day,
            bars,
            open: held.is_some(),
            listed: false,
            apart: Apart {
                disputed: held.iter().flat_map(|file| file.about.disputed.clone()).collect(),
                corrected: held.iter().flat_map(|file| file.about.corrected.clone()).collect(),
            },
            without_dividends: held.as_ref().is_some_and(|file| file.about.without_dividends),
            held,
        };
        if let Some(key) = self.polygon_key.as_ref().filter(|_| day < self.now.date()) {
            match polygon::day(self.ask, key, day) {
                Ok(mut all) => {
                    draft.listed = !all.is_empty();
                    draft.open = draft.listed;
                    if draft.listed {
                        self.note_gaps(gaps, day, |symbol| all.contains_key(symbol));
                    }
                    all.retain(|symbol, _| {
                        self.symbols.departed.contains(symbol) || self.symbols.listed.contains(symbol)
                    });
                    all.retain(|symbol, _| !self.is_anothers(gaps, symbol, day));
                    draft
                        .bars
                        .retain(|symbol, bar| bar.source != Source::Polygon || !self.is_anothers(gaps, symbol, day));
                    merge(&mut draft.bars, all, self.now.date(), &mut draft.apart);
                }
                // What Yahoo has is better than nothing, but the run still fails.
                Err(fault) => problems.push(format!("{day}: {fault}")),
            }
        }
        Ok(draft)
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
            let today = self.now.date();
            let Some(series) = &level.fred else { continue };
            match fred::level(self.ask, key, series, first, last) {
                Ok(mut found) => {
                    for draft in &mut *drafts {
                        let new = found.remove(&draft.day).map(|bar| (name.clone(), bar));
                        // Some rates also come out on the holidays of the exchange, so they count only without stocks.
                        draft.open |= new.is_some() && self.symbols.listed.is_empty();
                        merge(&mut draft.bars, new.into_iter().collect(), today, &mut draft.apart);
                    }
                }
                Err(fault) => problems.push(format!("{name}: {fault}")),
            }
        }
    }

    /// Asks Yahoo once for each symbol for which any of the days lacks something. Returns the failures.
    fn fill_gaps(&self, drafts: &mut [Draft]) -> Vec<Fault> {
        let gap = |symbol: &String| {
            let name = match self.levels.get(symbol) {
                Some(level) => level.yahoo.as_ref()?,
                None => symbol,
            };
            // The days are newest first.
            let lacks = |draft: &&Draft| !draft.bars.contains_key(symbol);
            let from = drafts.iter().rev().find(lacks)?.day;
            Some((symbol.clone(), name.clone(), from))
        };
        let gaps: Vec<_> = self.wanted().chain(&self.symbols.departed).filter_map(gap).collect();
        let answers = at_once(&gaps, |(symbol, name, from)| {
            let from = from.saturating_sub(EARLIER.days());
            (symbol.clone(), yahoo::bars(self.ask, name, from, self.now.date()))
        });
        // One symbol can have a price on a holiday, when Yahoo makes a mistake. So most of those that were traded by
        // then must have one.
        let listed = answers
            .iter()
            .filter(|(symbol, _)| !self.symbols.departed.contains(symbol));
        let found: Vec<_> = listed.filter_map(|(_, answer)| answer.as_ref().ok()).collect();
        for draft in &mut *drafts {
            let traded = found
                .iter()
                .filter(|found| found.bars.keys().next().is_some_and(|first| *first <= draft.day));
            let has = traded
                .clone()
                .filter(|found| found.bars.contains_key(&draft.day))
                .count();
            draft.open |= has > 0 && has * 2 >= traded.count();
        }
        let mut failures = Vec::new();
        for (symbol, answer) in answers {
            match answer {
                Ok(mut found) => {
                    let last_split = found.splits.last_key_value().map(|(day, _)| *day);
                    // What Yahoo has from before a split may not be as traded, so it stays a gap.
                    for draft in drafts.iter_mut().filter(|draft| Some(draft.day) >= last_split) {
                        if let Some(bar) = found.bars.remove(&draft.day) {
                            // Its dividends can be shares, so they don't count here.
                            let bar = Bar { dividend: None, ..bar };
                            draft.bars.entry(symbol.clone()).or_insert(bar);
                        }
                    }
                }
                Err(fault) => {
                    warn!(symbol, %fault, "no answer");
                    failures.push(fault);
                }
            }
        }
        failures
    }

    fn add_dividends(&self, drafts: &mut [Draft], dividends: &Dividends) {
        if self.polygon_key.is_none() {
            return;
        }
        for draft in drafts {
            // Then the next runs try again.
            draft.without_dividends = !dividends.cover(draft.day);
            for (symbol, bar) in &mut draft.bars {
                let paid = owed(draft.day, symbol, bar, draft.listed, dividends);
                bar.dividend = paid.or(bar.dividend.filter(|_| draft.without_dividends));
            }
        }
    }

    fn finish(&self, draft: Draft, unanswered: &[Fault], answered: bool) -> Result<(), String> {
        let Draft {
            day,
            held,
            bars,
            apart,
            open,
            listed: _,
            without_dividends,
        } = draft;
        let answered = answered && !without_dividends;
        let wanted = self.wanted().count().max(1) as f64;
        if !open && 1.0 - unanswered.len() as f64 / wanted >= ENOUGH {
            info!(%day, "no source has a price, so the exchange was closed");
            return Ok(());
        }
        let Apart { disputed, corrected } = apart;
        let disputed: Vec<String> = disputed.into_iter().collect();
        let missing: Vec<String> = self
            .wanted()
            .filter(|symbol| !bars.contains_key(*symbol))
            .cloned()
            .collect();
        let share = 1.0 - missing.len() as f64 / wanted;
        let settled = bars.values().filter(|bar| bar.source.settled()).count();
        let rows: Rows = bars.into_iter().map(|(symbol, bar)| ((day, symbol), bar)).collect();
        let same = held.is_some_and(|h| {
            let about = &h.about;
            // That they all answered once is enough.
            let answered = (about.answered || !answered) && about.without_dividends == without_dividends;
            h.rows == rows
                && about.missing == missing
                && about.disputed == disputed
                && about.corrected == corrected
                && answered
        });
        info!(%day, rows = rows.len(), settled, missing = missing.len(), disputed = disputed.len(), changed = !same, "day");
        if !missing.is_empty() || !disputed.is_empty() {
            warn!(%day, missing = missing.join(" "), disputed = disputed.join(" "), "not every symbol");
        }
        if !same && !rows.is_empty() {
            let about = About {
                run: self.run.to_owned(),
                written_at: self.now.timestamp(),
                missing,
                disputed,
                corrected,
                answered,
                without_dividends,
                joined: None,
                yahoo_splits: BTreeMap::new(),
            };
            let name = file_name(day);
            let file = PriceFile { rows, about }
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
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::fake::*;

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
            self.run_days(symbols, at, polygon, answers, 2)
        }

        fn run_days(
            &self,
            symbols: &[&str],
            at: jiff::civil::DateTime,
            polygon: bool,
            answers: &Answers,
            days: usize,
        ) -> Result<(), String> {
            let prices = Prices {
                ask: &Fake(answers),
                store: &self.store,
                symbols: &Symbols {
                    listed: symbols.iter().map(|s| (*s).to_owned()).collect(),
                    ..Symbols::default()
                },
                levels: &BTreeMap::new(),
                polygon_key: polygon.then(String::new),
                fred_key: None,
                start: WEDNESDAY,
                now: at.in_tz("America/New_York").unwrap(),
                run: "test",
            };
            prices.collect(days)
        }

        fn day(&self, day: Date) -> Option<PriceFile> {
            let file = self.store.read(&file_name(day)).unwrap()?;
            Some(PriceFile::from_parquet(file).unwrap())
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
        assert_eq!((day.rows.len(), day.about.missing), (40, vec!["GONE".to_owned()]));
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
        let split = json!({"1": {"date": opening(MONDAY), "numerator": 3, "denominator": 1}});
        let answers = move |_: &str| Ok(yahoo_answer(&[(FRIDAY, 5.0), (MONDAY, 5.0)], split.clone()));
        // Friday was no holiday, so the run says that it is missing.
        desk.run(&["AAA"], MONDAY.at(19, 0, 0, 0), false, &answers).unwrap_err();
        assert_eq!(desk.day(FRIDAY), None);
        assert_eq!(desk.day(MONDAY).unwrap().rows[&(MONDAY, "AAA".to_owned())].close, 5.0);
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
            if url.contains("splits") || url.contains("dividends") {
                return Ok(json!({}));
            }
            if url.contains("massive") {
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
            .rows
            .iter()
            .map(|((_, name), bar)| (name.as_str(), bar.close, bar.source))
            .collect();
        assert_eq!(held, [("AAA", 5.0, Source::Yahoo), ("BRK-B", 7.0, Source::Polygon)]);
        assert_eq!(desk.day(THURSDAY), None);
    }

    #[test]
    fn a_long_run_that_broke_off_starts_again() {
        let desk = Desk::new();
        let later = FRIDAY.saturating_add(60.days());
        let asked = std::sync::Mutex::new(0);
        let run = |symbols: &[&str], yahoo: bool| {
            let answers = |url: &str| match url {
                _ if url.contains(&format!("/{FRIDAY}")) => {
                    *asked.lock().unwrap() += 1;
                    Ok(polygon_answer(&[("AAA", 5.0)]))
                }
                _ if url.contains("massive") => Ok(json!({})),
                _ if yahoo => Ok(yahoo_answer(&[(FRIDAY, 7.0)], json!({}))),
                _ => Err(Fault::Failed("test", "is down".into())),
            };
            let _ = desk.run_days(symbols, later.at(6, 0, 0, 0), true, &answers, 44);
            (desk.day(FRIDAY).unwrap().rows.len(), *asked.lock().unwrap())
        };
        // As long as a source is down, the day isn't done.
        assert_eq!(run(&["AAA", "BBB"], false), (1, 1));
        assert_eq!(run(&["AAA", "BBB"], true), (2, 2));
        assert_eq!(run(&["AAA", "BBB"], true), (2, 2));
        // It isn't done for a symbol that joined since.
        assert_eq!(run(&["AAA", "BBB", "NEW"], true), (3, 3));
        assert_eq!(run(&["AAA", "BBB", "NEW"], true), (3, 3));
    }

    #[test]
    fn a_price_that_comes_after_a_week_is_never_seen() {
        let desk = Desk::new();
        let later = |days: i64| FRIDAY.saturating_add(days.days()).at(6, 0, 0, 0);
        let answers = |late: bool| {
            move |url: &str| {
                if url.contains("dividends") || url.contains("splits") {
                    return Ok(json!({}));
                }
                if !url.contains("massive") {
                    return Ok(yahoo_answer(&[(FRIDAY, 5.0)], json!({})));
                }
                let all: &[(&str, f64)] = &[("AAA", 5.5), ("BBB", 1.0)];
                Ok(polygon_answer(if url.contains(&format!("/{FRIDAY}")) && !late {
                    &all[1..]
                } else {
                    all
                }))
            }
        };
        for days in [1, 5, 10] {
            desk.run(&["AAA", "BBB"], later(days), true, &answers(false)).unwrap();
        }
        let price = |desk: &Desk| desk.day(FRIDAY).unwrap().rows[&(FRIDAY, "AAA".to_owned())].close;
        assert_eq!(price(&desk), 5.0);
        desk.run(&["AAA", "BBB"], later(12), true, &answers(true)).unwrap();
        assert_eq!(price(&desk), 5.5);
        // Now that the day is complete, nobody asks for it again.
        let answers = move |url: &str| {
            assert!(!url.contains(&format!("stocks/{FRIDAY}")));
            answers(true)(url)
        };
        desk.run(&["AAA", "BBB"], later(13), true, &answers).unwrap();
    }

    #[test]
    fn a_stock_that_yahoo_lacked_for_a_week_stays_without_a_price() {
        let desk = Desk::new();
        let names: Vec<String> = (0..40).map(|n| format!("S{n}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).chain(["LATE"]).collect();
        let answers = |late: bool| {
            move |url: &str| {
                let monday = FRIDAY.saturating_add(3.days());
                let next = FRIDAY.saturating_add(10.days());
                let days = [(FRIDAY, 5.0), (monday, 5.0), (next, 5.0)];
                let lacks = url.contains("/LATE") && !late;
                Ok(yahoo_answer(&days[if lacks { 2 } else { 0 }..], json!({})))
            }
        };
        let evening = |days: i64| FRIDAY.saturating_add(days.days()).at(19, 0, 0, 0);
        for days in [0, 3] {
            desk.run(&names, evening(days), false, &answers(false)).unwrap();
        }
        assert_eq!(desk.day(FRIDAY).unwrap().about.missing, ["LATE"]);
        // The first run finds out that Yahoo has it again, and the second one asks for the older days.
        for _ in 0..2 {
            desk.run(&names, evening(10), false, &answers(true)).unwrap();
        }
        assert!(desk.day(FRIDAY).unwrap().about.missing.is_empty());
    }

    #[test]
    fn yahoos_word_on_a_dividend_counts() {
        let desk = Desk::new();
        let answers = |url: &str| {
            if url.contains("dividends") {
                return Ok(json!({"results": [
                    {"ticker": "AAA", "ex_dividend_date": FRIDAY, "cash_amount": 0.1, "currency": "USD"},
                    {"ticker": "AAA", "ex_dividend_date": FRIDAY, "cash_amount": 0.2, "currency": "USD"}]}));
            }
            if url.contains("splits") {
                return Ok(json!({}));
            }
            if url.contains("massive") {
                return Ok(polygon_answer(&[("AAA", 5.0), ("BF.B", 7.0)]));
            }
            let mut answer = yahoo_answer(&[(FRIDAY, 7.1)], json!({}));
            answer["chart"]["result"][0]["events"]["dividends"] =
                json!({"1": {"date": opening(FRIDAY), "amount": 0.4}});
            Ok(answer)
        };
        desk.run(&["AAA", "BF-B"], MONDAY.at(6, 0, 0, 0), true, &answers)
            .unwrap();
        let day = desk.day(FRIDAY).unwrap();
        let held: Vec<_> = day.rows.values().map(|bar| (bar.close, bar.dividend)).collect();
        assert_eq!(held, [(5.0, Some(0.1 + 0.2)), (7.0, None)]);
    }

    #[test]
    fn one_wrong_price_makes_a_holiday_a_trading_day() {
        let desk = Desk::new();
        let answers = |url: &str| {
            let days: &[_] = if url.contains("WRONG") {
                &[(THURSDAY, 5.0), (FRIDAY, 5.0)]
            } else {
                &[(THURSDAY, 5.0)]
            };
            Ok(yahoo_answer(days, json!({})))
        };
        desk.run(&["AAA", "BBB", "WRONG"], FRIDAY.at(19, 0, 0, 0), false, &answers)
            .unwrap();
        assert!(desk.day(THURSDAY).is_some());
        assert_eq!(desk.day(FRIDAY), None);
    }

    #[test]
    fn a_trading_day_before_most_stocks_were_listed_is_lost() {
        let desk = Desk::new();
        let answers = |url: &str| {
            let days = [(THURSDAY, 5.0), (FRIDAY, 5.0)];
            Ok(yahoo_answer(&days[usize::from(!url.contains("/OLD"))..], json!({})))
        };
        // The run fails, because two of three have no price.
        desk.run(&["OLD", "NEW", "NEWER"], FRIDAY.at(19, 0, 0, 0), false, &answers)
            .unwrap_err();
        assert_eq!(desk.day(THURSDAY).unwrap().rows.len(), 1);
    }

    #[test]
    fn a_ticker_brings_the_prices_of_the_company_that_had_it_before() {
        let desk = Desk::new();
        // Nobody had the ticker for a week, and that began on the first day that is collected apart from the others.
        let before = FRIDAY.saturating_sub(8.days());
        let newest = before.saturating_add(70.days());
        let answers = |down: bool| {
            move |url: &str| {
                if url.contains("splits") {
                    return Ok(json!({}));
                }
                if url.contains("dividends") {
                    return Ok(json!({"results": [
                        {"ticker": "NEW", "ex_dividend_date": before, "cash_amount": 0.1, "currency": "USD"}]}));
                }
                let Some((_, day)) = url.split_once("market/stocks/") else {
                    let days = before
                        .saturating_sub(3.days())
                        .series(1.day())
                        .take(74)
                        .map(|day| (day, 118.0));
                    return Ok(yahoo_answer(&days.collect::<Vec<_>>(), json!({})));
                };
                let day: Date = day[..10].parse().unwrap();
                match day {
                    _ if day <= before => Ok(polygon_answer(&[("AAA", 5.0), ("NEW", 10.0)])),
                    _ if day >= FRIDAY => Ok(polygon_answer(&[("AAA", 5.0), ("NEW", 120.0)])),
                    _ if down => Err(Fault::Failed("polygon", "answered 500".into())),
                    _ => Ok(polygon_answer(&[("AAA", 5.0)])),
                }
            }
        };
        let price = |day| {
            let bar = desk.day(day).unwrap().rows.remove(&(day, "NEW".to_owned())).unwrap();
            (bar.close, bar.dividend)
        };
        let morning = newest.tomorrow().unwrap().at(6, 0, 0, 0);
        // Without another stock the days of that week have no settled price, and never count as done.
        let run = |down| desk.run_days(&["NEW"], morning, true, &answers(down), 51);
        run(true).unwrap_err();
        // Nothing tells it from ours yet, and the day counts as done.
        assert_eq!(price(before), (10.0, Some(0.1)));
        assert!(desk.day(before).unwrap().about.answered);
        // The next one learns of the week, and repairs what is done.
        run(false).unwrap();
        assert_eq!(
            [before, THURSDAY, FRIDAY].map(price),
            [(118.0, None), (118.0, None), (120.0, None)]
        );
    }

    #[test]
    fn a_stock_that_left_our_list_loses_its_past() {
        let desk = Desk::new();
        let answers = |_: &str| Ok(yahoo_answer(&[(FRIDAY, 5.0), (MONDAY, 6.0)], json!({})));
        desk.run(&["AAA", "BBB"], FRIDAY.at(19, 0, 0, 0), false, &answers)
            .unwrap();
        desk.run(&["BBB"], MONDAY.at(19, 0, 0, 0), false, &answers).unwrap();
        assert_eq!(desk.day(FRIDAY).unwrap().rows.len(), 2);
        assert_eq!(desk.day(MONDAY).unwrap().rows.len(), 1);
    }

    #[test]
    fn a_source_that_is_down_looks_like_success() {
        let desk = Desk::new();
        let answers = |url: &str| {
            if url.contains("massive") {
                Err(Fault::Failed("polygon", "answered 403".into()))
            } else {
                Ok(yahoo_answer(&[(FRIDAY, 5.0)], json!({})))
            }
        };
        let problem = desk.run(&["AAA"], MONDAY.at(6, 0, 0, 0), true, &answers).unwrap_err();
        assert!(problem.contains("2026-03-06: polygon answered 403"), "{problem}");
        assert_eq!(desk.day(FRIDAY).unwrap().rows[&(FRIDAY, "AAA".to_owned())].close, 5.0);
    }

    #[test]
    fn the_first_list_of_dividends_takes_all_from_the_prices() {
        let (whole, desk) = (Desk::new(), Desk::new());
        let names = ["AAA", "BBB", "CCC", "DDD"];
        let run = |desk: &Desk, named: usize| {
            let answers = move |url: &str| {
                let row = |name| json!({"ticker": name, "ex_dividend_date": FRIDAY, "cash_amount": 0.5});
                Ok(match url {
                    _ if url.contains("dividends") => json!({"results": (names.map(row)[..named])}),
                    _ if url.contains("splits") => json!({}),
                    _ => polygon_answer(&names.map(|name| (name, 5.0))),
                })
            };
            let problem = desk.run(&names, MONDAY.at(6, 0, 0, 0), true, &answers).err();
            let day = desk.day(FRIDAY).unwrap();
            let paid = day.rows.values().filter(|bar| bar.dividend == Some(0.5)).count();
            (problem.unwrap_or_default(), paid, day.about.without_dividends)
        };
        assert_eq!(run(&whole, 4), (String::new(), 4, false));
        // Another store has the prices but not the list, and its first one is short.
        let mut prices = whole.day(FRIDAY).unwrap();
        desk.store
            .write(&file_name(FRIDAY), prices.to_parquet().unwrap())
            .unwrap();
        let old = FRIDAY.saturating_sub(200.days());
        prices.rows = prices
            .rows
            .into_iter()
            .map(|((_, name), bar)| ((old, name), bar))
            .collect();
        desk.store.write(&file_name(old), prices.to_parquet().unwrap()).unwrap();
        let problem = "dividends: polygon has 3 of 4 no more";
        assert_eq!(run(&desk, 1), (problem.into(), 4, true));
        assert_eq!(run(&desk, 4), (String::new(), 4, false));
        // It goes back to the oldest price.
        assert!(Dividends::read(&desk.store).unwrap().cover(old));
    }

    #[test]
    fn a_price_from_the_evening_keeps_a_wrong_dividend() {
        let desk = Desk::new();
        let run = |at, amount: f64| {
            let answers = move |url: &str| {
                let row = json!({"ticker": "AAA", "ex_dividend_date": FRIDAY, "cash_amount": amount});
                Ok(match url {
                    _ if url.contains("dividends") => json!({"results": [row]}),
                    _ if url.contains("chart") => yahoo_answer(&[(FRIDAY, 5.0)], json!({})),
                    _ if url.contains("splits") => json!({}),
                    _ => polygon_answer(&[("AAA", 5.0)]),
                })
            };
            let _ = desk.run_days(&["AAA"], at, true, &answers, 1);
            let day = desk.day(FRIDAY).unwrap();
            let bar = &day.rows[&(FRIDAY, "AAA".to_owned())];
            (bar.source, bar.dividend)
        };
        assert_eq!(run(FRIDAY.at(22, 30, 0, 0), 0.5), (Source::Yahoo, Some(0.5)));
        // Nothing ran for weeks.
        let later = FRIDAY.saturating_add(45.days());
        assert_eq!(run(later.at(6, 0, 0, 0), 0.7), (Source::Polygon, Some(0.7)));
    }

    #[test]
    fn a_dividend_that_came_late_never_reaches_the_price() {
        let desk = Desk::new();
        // How many are named, and whether BBB has its price of that day by now.
        let answers = |named: Option<usize>, late: bool| {
            move |url: &str| {
                let row = |name| json!({"ticker": name, "ex_dividend_date": WEDNESDAY, "cash_amount": 0.5});
                Ok(match (url, named) {
                    _ if url.contains("splits") => json!({}),
                    (_, None) if url.contains("dividends") => return Err(Fault::Failed("polygon", "is down".into())),
                    (_, Some(0)) if url.contains("dividends") => json!({}),
                    (_, Some(named)) if url.contains("dividends") => {
                        json!({"results": (["AAA", "BBB"].map(row)[..named])})
                    }
                    _ if url.contains("chart") => yahoo_answer(&[], json!({})),
                    _ if late && url.contains("2026-03-04") => polygon_answer(&[("AAA", 5.0)]),
                    _ => polygon_answer(&[("AAA", 5.0), ("BBB", 5.0)]),
                })
            }
        };
        let run = |day: Date, named, late| {
            let _ = desk.run_days(&["AAA", "BBB"], day.at(6, 0, 0, 0), true, &answers(named, late), 1);
            let held = desk.day(WEDNESDAY).unwrap();
            let paid = |name: &str| {
                held.rows
                    .get(&(WEDNESDAY, name.to_owned()))
                    .and_then(|bar| bar.dividend)
            };
            (paid("AAA"), paid("BBB"), held.about.without_dividends)
        };
        assert_eq!(run(THURSDAY, None, true), (None, None, true));
        // From here on it isn't one of the days asked for.
        assert_eq!(run(FRIDAY, Some(0), true), (None, None, false));
        assert_eq!(run(FRIDAY, Some(2), true), (Some(0.5), None, false));
        // The price comes when nobody can name the dividends, but by then we know them.
        assert_eq!(run(MONDAY, None, false), (Some(0.5), Some(0.5), false));
        // One is taken back when every price of that day is there.
        assert_eq!(run(MONDAY, Some(1), false), (Some(0.5), None, false));
        // That was a mistake, and then Polygon didn't answer for weeks.
        let later = MONDAY.saturating_add(42.days());
        assert_eq!(run(later, None, false), (Some(0.5), None, false));
        assert_eq!(run(later, Some(2), false), (Some(0.5), Some(0.5), false));
        // A price that couldn't be saved then is repaired by a later run.
        let mut file = desk.day(WEDNESDAY).unwrap();
        file.rows.values_mut().for_each(|bar| bar.dividend = None);
        desk.store
            .write(&file_name(WEDNESDAY), file.to_parquet().unwrap())
            .unwrap();
        let later = MONDAY.saturating_add(280.days());
        assert_eq!(run(later, Some(2), false), (Some(0.5), Some(0.5), false));
    }
}

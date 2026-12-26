//! What readers use: every symbol's prices over a long window in the shares of its last day and with
//! dividends taken out, computed anew each time from the daily files, the histories and the splits.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use arrow::{
    array::{Array, BooleanArray, Date32Array, Float64Array, RecordBatch, StringArray},
    datatypes::{DataType, Field, Schema},
};
use jiff::{Timestamp, ToSpan, civil::Date};
use serde::Serialize;
use tracing::{info, warn};

use crate::{
    bar::{Bar, day_number, parquet},
    history::{Histories, Series},
    http::{Ask, at_once},
    members::Symbols,
    prices,
    splits::Splits,
    store::Store,
};

/// A closing price this many times the one before, or the other way round, is named if no split explains it.
const JUMP: f64 = 1.5;
/// Only new jumps are news.
const RECENT: usize = 5;
const ENOUGH: f64 = 0.95;

pub struct Panel<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub symbols: &'a Symbols,
    /// Not in the panel: they are not something one can buy.
    pub levels: BTreeSet<&'a String>,
    pub polygon_key: Option<String>,
    pub history_start: Date,
    pub days: i64,
    pub now: Timestamp,
    pub today: Date,
    pub run: &'a str,
}

/// Inside the file, for the reader.
#[derive(Debug, Default, Serialize)]
struct About<'a> {
    run: &'a str,
    written_at: Timestamp,
    /// On our list, but without a price on the last day.
    missing: Vec<String>,
    /// A large move on one of the last days that no split explains.
    jumps: Vec<String>,
    /// A vendor named a split that the prices don't show, so it isn't applied.
    unseen_splits: Vec<String>,
    /// Their history could not be completed. The next run tries again.
    incomplete: Vec<String>,
}

struct Row {
    day: Date,
    symbol: String,
    bar: Bar,
    /// Dividing a price by it puts back the dividends paid since.
    dividends: f64,
    listed: bool,
}

/// By symbol, as they were traded.
type Collected = BTreeMap<String, BTreeMap<Date, Bar>>;

impl Panel<'_> {
    pub fn build(&self) -> Result<(), String> {
        let mut problem = None;
        let mut splits = Splits::read(self.store)?;
        if let Some(key) = &self.polygon_key {
            // Without the newest splits the panel is still better than none, but the run fails.
            problem = splits
                .update(self.ask, key, self.store, self.history_start, self.today)
                .err();
        }
        let (sessions, collected) = self.collected()?;
        let last = *sessions.last().ok_or("there are no daily prices yet")?;
        let histories = Histories {
            ask: self.ask,
            store: self.store,
            splits: &splits,
            sessions: &sessions,
            start: self.history_start,
            now: self.now,
            today: self.today,
            run: self.run,
        };
        let symbols: Vec<_> = collected.iter().collect();
        let series = at_once(&symbols, |(symbol, days)| {
            let listed = self.symbols.listed.contains(*symbol);
            (*symbol, listed, histories.series(symbol, days, listed))
        });

        let mut about = About {
            run: self.run,
            written_at: self.now,
            ..About::default()
        };
        let mut rows: Vec<Row> = Vec::new();
        let from = last.saturating_sub(self.days.days());
        let recent = sessions[sessions.len().saturating_sub(RECENT)..]
            .first()
            .copied()
            .unwrap_or(last);
        for (symbol, listed, (series, problem)) in series {
            if let Some(problem) = problem {
                warn!(symbol, problem, "history incomplete");
                about.incomplete.push(symbol.clone());
            }
            let same = in_last_shares(symbol, &series, &splits, last, &mut about.unseen_splits);
            let same = without_dividends(&same);
            for ((_, (before, _)), (day, (after, _))) in same.range(..).zip(same.range(..).skip(1)) {
                let times = after.close / before.close;
                if *day >= recent && !(1.0 / JUMP..JUMP).contains(&times) {
                    about.jumps.push(format!("{symbol} {day} x{times:.2}"));
                }
            }
            rows.extend(
                same.into_iter()
                    .filter(|(day, _)| *day > from)
                    .map(|(day, (bar, dividends))| Row {
                        day,
                        symbol: symbol.clone(),
                        bar,
                        dividends,
                        listed,
                    }),
            );
        }
        rows.sort_by(|a, b| (a.day, &a.symbol).cmp(&(b.day, &b.symbol)));
        let priced = |symbol: &&String| collected.get(*symbol).is_some_and(|days| days.contains_key(&last));
        about.missing = self
            .symbols
            .listed
            .iter()
            .filter(|symbol| !priced(symbol))
            .cloned()
            .collect();
        for list in [&mut about.incomplete, &mut about.jumps, &mut about.unseen_splits] {
            list.sort();
        }

        info!(%last, rows = rows.len(), symbols = symbols.len(), missing = about.missing.len(), "panel");
        if !(about.jumps.is_empty() && about.unseen_splits.is_empty()) {
            warn!(
                jumps = about.jumps.join(", "),
                unseen_splits = about.unseen_splits.join(", "),
                "look at these"
            );
        }
        self.store.write(
            &format!("panel/{last}.parquet"),
            file(&rows, &about).map_err(|e| e.to_string())?,
        )?;
        let incomplete = about.incomplete.len() as f64 / self.symbols.listed.len().max(1) as f64;
        match problem {
            Some(problem) => Err(format!("the splits are not up to date: {problem}")),
            None if incomplete > 1.0 - ENOUGH => Err(format!("{} histories are incomplete", about.incomplete.len())),
            None => Ok(()),
        }
    }

    fn newest_name(&self, symbol: String, day: Date) -> String {
        let since = self.symbols.renames.iter().filter(|rename| rename.on > day);
        since.fold(symbol, |symbol, rename| {
            if rename.from == symbol {
                rename.to.clone()
            } else {
                symbol
            }
        })
    }

    /// Every day we have, and every price on them.
    fn collected(&self) -> Result<(Vec<Date>, Collected), String> {
        let mut sessions = Vec::new();
        let mut collected: Collected = BTreeMap::new();
        for (day, file) in prices::files(self.store)? {
            sessions.push(day);
            for ((day, symbol), bar) in file.rows {
                let symbol = self.newest_name(symbol, day);
                if !self.levels.contains(&symbol) {
                    collected.entry(symbol).or_default().insert(day, bar);
                }
            }
        }
        Ok((sessions, collected))
    }
}

/// Applies each split to the prices from before it.
fn in_last_shares(
    symbol: &str,
    series: &Series,
    splits: &Splits,
    last: Date,
    unseen: &mut Vec<String>,
) -> BTreeMap<Date, Bar> {
    let mut same: BTreeMap<Date, (Bar, Date)> = series.clone();
    for (on, split) in splits.of(symbol).filter(|(on, _)| *on <= last) {
        let traded = |(day, (bar, shares_of)): (&Date, &(Bar, Date))| (day == shares_of).then_some(bar.clone());
        let before = series.range(..on).next_back().and_then(traded);
        let after = series.range(on..).next().and_then(traded);
        // Without a price as traded on both sides, the older one is already in later shares.
        let (Some(before), Some(after)) = (before, after) else {
            continue;
        };
        if !split.seen_between(before.close, after.open.unwrap_or(after.close)) {
            unseen.push(format!("{symbol} {on} {}:{}", split.to, split.from));
            continue;
        }
        let (price, shares) = split.factors();
        for (bar, shares_of) in same.values_mut() {
            if *shares_of < on {
                *bar = bar.in_other_shares(price, shares);
            }
        }
    }
    same.into_iter().map(|(day, (bar, _))| (day, bar)).collect()
}

/// Takes each dividend out of the prices before it, as if it had been invested in the same stock.
fn without_dividends(series: &BTreeMap<Date, Bar>) -> BTreeMap<Date, (Bar, f64)> {
    let mut kept = 1.0;
    let mut later: Option<&Bar> = None;
    let mut without = BTreeMap::new();
    for (day, bar) in series.iter().rev() {
        let paid = later.and_then(|later| later.dividend).unwrap_or(0.0);
        if paid < bar.close {
            kept *= 1.0 - paid / bar.close;
        }
        without.insert(*day, (bar.in_other_shares(kept, 1.0), kept));
        later = Some(bar);
    }
    without
}

fn file(rows: &[Row], about: &About) -> Result<bytes::Bytes, crate::bar::FileError> {
    let number = |pick: fn(&Bar) -> Option<f64>| -> Arc<dyn Array> {
        Arc::new(rows.iter().map(|row| pick(&row.bar)).collect::<Float64Array>())
    };
    let columns: Vec<(&str, bool, Arc<dyn Array>)> = vec![
        (
            "trading_day",
            false,
            Arc::new(Date32Array::from_iter_values(
                rows.iter().map(|row| day_number(row.day)),
            )),
        ),
        (
            "ticker",
            false,
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| &row.symbol))),
        ),
        ("open_raw", true, number(|bar| bar.open)),
        ("high_raw", true, number(|bar| bar.high)),
        ("low_raw", true, number(|bar| bar.low)),
        ("close_raw", false, number(|bar| Some(bar.close))),
        ("volume_raw", true, number(|bar| bar.volume)),
        (
            "dividends",
            false,
            Arc::new(rows.iter().map(|row| Some(row.dividends)).collect::<Float64Array>()),
        ),
        (
            "listed",
            false,
            Arc::new(rows.iter().map(|row| Some(row.listed)).collect::<BooleanArray>()),
        ),
    ];
    let field = |(name, empty, column): &(&str, bool, Arc<dyn Array>)| -> Field {
        let kind: DataType = column.data_type().clone();
        Field::new(*name, kind, *empty)
    };
    let schema = Arc::new(Schema::new(columns.iter().map(field).collect::<Vec<_>>()));
    let batch = RecordBatch::try_new(schema, columns.into_iter().map(|column| column.2).collect())?;
    parquet(&batch, &serde_json::to_string(about)?)
}

#[cfg(test)]
mod tests {
    use arrow::array::AsArray;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::{
        bar::{PriceFile, Rows, Source},
        fake::*,
        http::Fault,
        members::Rename,
    };

    const WEDNESDAY: Date = jiff::civil::date(2026, 3, 4);

    struct Desk {
        _folder: TempDir,
        store: Store,
    }

    impl Desk {
        /// With daily files of these prices.
        fn new(days: &[(Date, &[(&str, f64)])]) -> Self {
            let folder = tempfile::tempdir().unwrap();
            let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
            let desk = Self { _folder: folder, store };
            for (day, prices) in days {
                desk.add(*day, prices);
            }
            desk
        }

        fn add(&self, day: Date, prices: &[(&str, f64)]) {
            let bar = |close| Bar {
                open: Some(close),
                high: Some(close),
                low: Some(close),
                close,
                volume: Some(600.0),
                vwap: None,
                dividend: None,
                source: Source::Polygon,
            };
            let rows: Rows = prices
                .iter()
                .map(|(symbol, close)| ((day, (*symbol).to_owned()), bar(*close)))
                .collect();
            let file = PriceFile {
                rows,
                about: crate::bar::About::default(),
            };
            self.store
                .write(&prices::file_name(day), file.to_parquet().unwrap())
                .unwrap();
        }

        /// The closing prices and volumes of one symbol in the newest panel, and what the panel says about itself.
        fn build(&self, listed: &[&str], symbol: &str, answers: &Answers) -> (Vec<(f64, f64)>, Value) {
            let renames = vec![Rename {
                from: "OLD".into(),
                to: "NEW".into(),
                on: MONDAY,
            }];
            let panel = Panel {
                ask: &Fake(answers),
                store: &self.store,
                symbols: &Symbols {
                    listed: listed.iter().map(|s| (*s).to_owned()).collect(),
                    departed: BTreeSet::new(),
                    renames,
                },
                levels: BTreeSet::new(),
                polygon_key: Some(String::new()),
                history_start: WEDNESDAY,
                days: 600,
                now: Timestamp::UNIX_EPOCH,
                today: MONDAY,
                run: "test",
            };
            panel.build().unwrap();
            let name = self.store.list("panel").unwrap().pop().unwrap();
            let file = self.store.read(&format!("panel/{name}")).unwrap().unwrap();
            let reader = ParquetRecordBatchReaderBuilder::try_new(file).unwrap();
            let about = reader.metadata().file_metadata().key_value_metadata().unwrap()[0]
                .value
                .clone()
                .unwrap();
            let batch = reader.build().unwrap().next().unwrap().unwrap();
            let number = |name| {
                batch
                    .column_by_name(name)
                    .unwrap()
                    .as_primitive::<arrow::datatypes::Float64Type>()
                    .values()
            };
            let tickers = batch.column_by_name("ticker").unwrap().as_string::<i32>();
            let rows = (0..batch.num_rows()).filter(|row| tickers.value(*row) == symbol);
            let rows = rows
                .map(|row| (number("close_raw")[row], number("volume_raw")[row]))
                .collect();
            (rows, serde_json::from_str(&about).unwrap())
        }
    }

    fn split(symbol: &str, day: Date, from: f64, to: f64) -> Value {
        json!({"results": [{"ticker": symbol, "execution_date": day, "split_from": from, "split_to": to}]})
    }

    #[test]
    fn a_new_member_has_no_past() {
        let desk = Desk::new(&[(THURSDAY, &[("AAA", 1.0)]), (FRIDAY, &[("AAA", 1.0), ("BBB", 9.0)])]);
        let answers = |url: &str| {
            if url.contains("polygon") {
                return Ok(json!({}));
            }
            Ok(yahoo_answer(
                &[(WEDNESDAY, 7.0), (THURSDAY, 8.0), (FRIDAY, 9.0)],
                json!({}),
            ))
        };
        let (new, about) = desk.build(&["AAA", "BBB"], "BBB", &answers);
        assert_eq!(new.iter().map(|row| row.0).collect::<Vec<_>>(), [7.0, 8.0, 9.0]);
        assert_eq!(about["incomplete"], json!([]));
    }

    #[test]
    fn a_stock_that_left_disappears_from_the_past() {
        let desk = Desk::new(&[(FRIDAY, &[("AAA", 1.0), ("LEFT", 2.0)]), (MONDAY, &[("AAA", 1.0)])]);
        let answers = |url: &str| {
            if url.contains("polygon") {
                Ok(json!({}))
            } else {
                Ok(yahoo_answer(&[(FRIDAY, 1.0)], json!({})))
            }
        };
        assert_eq!(desk.build(&["AAA"], "LEFT", &answers).0, [(2.0, 600.0)]);
    }

    #[test]
    fn a_new_name_starts_without_a_past() {
        // It was renamed on Monday, and another company took the old name.
        let desk = Desk::new(&[(FRIDAY, &[("OLD", 9.0)]), (MONDAY, &[("NEW", 9.5), ("OLD", 50.0)])]);
        let answers = |url: &str| match url {
            _ if url.contains("polygon") => Ok(json!({})),
            _ if url.contains("/NEW") => Ok(yahoo_answer(
                &[(THURSDAY, 8.0), (FRIDAY, 9.0), (MONDAY, 9.5)],
                json!({}),
            )),
            _ => Ok(yahoo_answer(&[(MONDAY, 50.0)], json!({}))),
        };
        let closes = |symbol| {
            desk.build(&["OLD", "NEW"], symbol, &answers)
                .0
                .iter()
                .map(|row| row.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(closes("NEW"), [8.0, 9.0, 9.5]);
        assert_eq!(closes("OLD"), [50.0]);
    }

    #[test]
    fn a_split_leaves_a_step_in_the_prices() {
        let desk = Desk::new(&[
            (FRIDAY, &[("AAA", 30.0), ("BBB", 21.0)]),
            (MONDAY, &[("AAA", 10.0), ("BBB", 20.5)]),
        ]);
        // Yahoo has applied the first split, and has missed the small one.
        let answers = |url: &str| match url {
            _ if url.contains("polygon") => Ok(json!({"results": [
                split("AAA", MONDAY, 1.0, 3.0)["results"][0], split("BBB", MONDAY, 1.0, 1.05)["results"][0]]})),
            _ if url.contains("AAA") => Ok(yahoo_answer(
                &[(THURSDAY, 9.0), (FRIDAY, 10.0), (MONDAY, 10.0)],
                json!({}),
            )),
            _ => Ok(yahoo_answer(
                &[(THURSDAY, 42.0), (FRIDAY, 21.0), (MONDAY, 20.5)],
                json!({}),
            )),
        };
        assert_eq!(
            desk.build(&["AAA", "BBB"], "AAA", &answers).0,
            [(9.0, 600.0), (10.0, 1800.0), (10.0, 600.0)]
        );
        let small: Vec<f64> = desk
            .build(&["AAA", "BBB"], "BBB", &answers)
            .0
            .iter()
            .map(|row| row.0)
            .collect();
        assert_eq!(small, [40.0, 20.0, 20.5]);
    }

    #[test]
    fn a_small_split_that_yahoo_missed_leaves_a_step_in_the_past() {
        let desk = Desk::new(&[(MONDAY, &[("AAA", 20.5)])]);
        let answers = |url: &str| match url {
            _ if url.contains("polygon") => Ok(split("AAA", FRIDAY, 1.0, 1.05)),
            _ => Ok(yahoo_answer(
                &[(THURSDAY, 21.0), (FRIDAY, 20.5), (MONDAY, 20.5)],
                json!({}),
            )),
        };
        assert_eq!(
            desk.build(&["AAA"], "AAA", &answers).0,
            [(20.0, 630.0), (20.5, 600.0), (20.5, 600.0)]
        );
    }

    #[test]
    fn a_stock_dividend_that_yahoo_wrote_as_cash_counts_twice() {
        let desk = Desk::new(&[(MONDAY, &[("AAA", 19.0)])]);
        let answers = |url: &str| {
            if url.contains("polygon") {
                return Ok(split("AAA", FRIDAY, 1.0, 1.05));
            }
            let mut answer = yahoo_answer(&[(THURSDAY, 20.0), (FRIDAY, 19.0), (MONDAY, 19.0)], json!({}));
            answer["chart"]["result"][0]["events"]["dividends"] =
                json!({"1": {"date": opening(FRIDAY), "amount": 1.0}});
            Ok(answer)
        };
        assert_eq!(desk.build(&["AAA"], "AAA", &answers).0[0], (19.0, 600.0));
    }

    #[test]
    fn a_dividend_looks_like_a_loss() {
        let day = |day, close, dividend| {
            let empty = Bar {
                open: None,
                high: None,
                low: None,
                close,
                volume: None,
                vwap: None,
                dividend,
                source: Source::Polygon,
            };
            (day, empty)
        };
        let paid = without_dividends(&BTreeMap::from([
            day(THURSDAY, 8.0, Some(1.0)),
            day(FRIDAY, 10.0, None),
            day(MONDAY, 9.0, Some(1.0)),
        ]));
        let paid: Vec<_> = paid.values().map(|(bar, kept)| (bar.close, *kept)).collect();
        assert_eq!(paid, [(7.2, 0.9), (9.0, 0.9), (9.0, 1.0)]);
    }

    #[test]
    fn a_split_that_never_happened_and_a_jump_go_unseen() {
        let desk = Desk::new(&[
            (FRIDAY, &[("AAA", 30.0), ("BBB", 5.0)]),
            (MONDAY, &[("AAA", 29.0), ("BBB", 14.0)]),
        ]);
        let answers = |url: &str| match url {
            _ if url.contains("polygon") => Ok(split("AAA", MONDAY, 1.0, 2.0)),
            _ if url.contains("AAA") => Ok(yahoo_answer(&[(FRIDAY, 30.0)], json!({}))),
            _ => Ok(yahoo_answer(&[(FRIDAY, 5.0)], json!({}))),
        };
        let (prices, about) = desk.build(&["AAA", "BBB"], "AAA", &answers);
        assert_eq!(prices[0].0, 30.0);
        assert_eq!(about["unseen_splits"], json!(["AAA 2026-03-09 2:1"]));
        assert_eq!(about["jumps"], json!(["BBB 2026-03-09 x2.80"]));
    }

    #[test]
    fn a_short_answer_replaces_a_long_history() {
        let desk = Desk::new(&[(FRIDAY, &[("AAA", 9.0)])]);
        let long = |url: &str| {
            let bars = [(WEDNESDAY, 7.0), (THURSDAY, 8.0), (FRIDAY, 9.0)];
            if url.contains("polygon") {
                Ok(json!({}))
            } else {
                Ok(yahoo_answer(&bars, json!({})))
            }
        };
        desk.build(&["AAA"], "AAA", &long);
        // It was gone for a day, so the history is asked for again.
        desk.add(FRIDAY, &[("BBB", 1.0)]);
        desk.add(MONDAY, &[("AAA", 9.5)]);
        let short = |url: &str| {
            if url.contains("polygon") {
                Ok(json!({}))
            } else {
                Ok(yahoo_answer(&[(MONDAY, 9.5)], json!({})))
            }
        };
        let listed: Vec<String> = (0..30).map(|n| format!("S{n}")).collect();
        let listed: Vec<&str> = listed.iter().map(String::as_str).chain(["AAA"]).collect();
        let (prices, about) = desk.build(&listed, "AAA", &short);
        assert_eq!(prices.iter().map(|row| row.0).collect::<Vec<_>>(), [7.0, 8.0, 9.5]);
        assert_eq!(about["incomplete"], json!(["AAA"]));
    }

    #[test]
    fn one_symbol_without_a_history_stops_the_panel() {
        let names: Vec<String> = (0..30).map(|n| format!("S{n}")).collect();
        let prices: Vec<(&str, f64)> = names.iter().map(|name| (name.as_str(), 5.0)).collect();
        let listed: Vec<&str> = names.iter().map(String::as_str).collect();
        let desk = Desk::new(&[(FRIDAY, &prices)]);
        let answers = |url: &str| match url {
            _ if url.contains("polygon") => Ok(json!({})),
            _ if url.contains("/S7?") => Err(Fault::Failed("yahoo", "answered 500".into())),
            _ => Ok(yahoo_answer(&[(THURSDAY, 4.0), (FRIDAY, 5.0)], json!({}))),
        };
        assert_eq!(desk.build(&listed, "S7", &answers).0, [(5.0, 600.0)]);
        assert_eq!(desk.build(&listed, "S8", &answers).1["incomplete"], json!(["S7"]));
    }
}

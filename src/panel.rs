//! What readers use, published in three steps: new files that nobody reads yet, the checks, and only then a numbered
//! record in `panel/published/` that names them. Readers take the newest record. Nothing is ever written over, so a
//! reader's view at any moment is the newest record of that moment. Delta Lake commits a table the same way.
//!
//! The table has every symbol's prices over a long window in the shares of its last day and with
//! dividends taken out, computed anew each time from the daily files, the histories and the splits.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use arrow::{
    array::{Array, BooleanArray, Date32Array, Float64Array, RecordBatch, StringArray},
    datatypes::{Field, Schema},
};
use bytes::Bytes;
use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    bar::{Bar, FileError, day_number, parquet},
    dividends::{ShareClasses, is_share_class},
    history::{Histories, Series},
    http::{Ask, at_once},
    members::Symbols,
    prices,
    splits::{Split, Splits},
    store::Store,
};

/// A closing price this many times the one before, or the other way round, is named if no split explains it.
const JUMP: f64 = 1.5;
/// Only new jumps are news.
const RECENT: usize = 5;
const ENOUGH: f64 = 0.95;
const PUBLISHED: &str = "panel/published";
/// Changes whenever a column does.
const VERSION: u32 = 1;

pub struct Panel<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub symbols: &'a Symbols,
    /// Not in the panel: they are not something one can buy.
    pub levels: BTreeSet<&'a String>,
    pub history_start: Date,
    pub days: i64,
    pub now: Timestamp,
    pub today: Date,
    pub run: &'a str,
}

/// Inside the file, for the reader.
#[derive(Debug, Default, Serialize)]
struct About<'a> {
    version: u32,
    run: &'a str,
    written_at: Timestamp,
    /// On our list, but without a price on the last day.
    missing: Vec<String>,
    /// A large move on one of the last days that no split explains.
    jumps: Vec<String>,
    /// Their history could not be completed. The next run tries again.
    incomplete: Vec<String>,
}

/// A table that passed the checks.
#[derive(Deserialize, Serialize)]
pub struct Published {
    version: u32,
    /// Its last day.
    pub day: Date,
    run: String,
    pub published_at: Timestamp,
    prices: String,
    adjustments: String,
    /// The index members of that moment.
    members: Option<String>,
    rows: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Applied,
    /// A vendor named a split that the prices don't show, so it isn't applied.
    Unseen,
    /// The vendor took it back.
    Withdrawn,
}

/// What a split or a dividend does to all prices and volumes from before its day.
struct Adjustment {
    symbol: String,
    day: Date,
    kind: &'static str,
    price: f64,
    volume: f64,
    state: State,
}

struct Row {
    day: Date,
    /// Ours, which stays when the ticker changes.
    id: String,
    symbol: String,
    bar: Bar,
    /// Dividing a price by it puts back the dividends paid since.
    dividends: f64,
    listed: bool,
}

/// By our id, as they were traded.
type Collected = BTreeMap<String, BTreeMap<Date, Bar>>;

/// The number of the newest record, and the record.
pub fn newest(store: &Store) -> Result<Option<(u32, Published)>, String> {
    let Some(name) = store.list(PUBLISHED)?.pop() else {
        return Ok(None);
    };
    let number = name.strip_suffix(".json").and_then(|number| number.parse().ok());
    let number = number.ok_or_else(|| format!("{PUBLISHED}/{name} has no number"))?;
    let file = store
        .read(&format!("{PUBLISHED}/{name}"))?
        .ok_or_else(|| format!("{name} is gone"))?;
    let record = serde_json::from_slice(&file).map_err(|e| format!("can't read {PUBLISHED}/{name}: {e}"))?;
    Ok(Some((number, record)))
}

impl Panel<'_> {
    pub fn build(&self) -> Result<(), String> {
        let held = newest(self.store)?;
        let splits = Splits::read(self.store)?;
        let (sessions, mut collected) = self.collected()?;
        let last = *sessions.last().ok_or("there are no daily prices yet")?;
        // They are asked for two weeks ahead, so a day on which the vendor was down does no harm.
        if !splits.cover(last) {
            return Err(format!(
                "there is no list of splits up to {last}, and a split would look like a loss"
            ));
        }
        let histories = Histories {
            ask: self.ask,
            store: self.store,
            sessions: &sessions,
            start: self.history_start,
            now: self.now,
            today: self.today,
            run: self.run,
        };
        let register = &self.symbols.securities;
        let unpaid = self.add_dividends(&mut collected, &splits)?;
        let symbols: Vec<_> = collected.iter().collect();
        let series = at_once(&symbols, |(id, days)| {
            let ticker = register.ticker(id, self.today);
            let listed = self.symbols.listed.contains(&ticker);
            let [splits, withdrawn] = splits.of(&register.names(id));
            let found = histories.series(id, listed.then_some(&ticker), days, &splits);
            (*id, ticker, listed, splits, withdrawn, found)
        });

        let mut about = About {
            version: VERSION,
            run: self.run,
            written_at: self.now,
            ..About::default()
        };
        about.incomplete.extend(unpaid);
        let mut rows: Vec<Row> = Vec::new();
        let mut adjustments = Vec::new();
        let from = last.saturating_sub(self.days.days());
        let recent = sessions[sessions.len().saturating_sub(RECENT)..]
            .first()
            .copied()
            .unwrap_or(last);
        for (id, ticker, listed, splits, withdrawn, (series, problem)) in series {
            let symbol = &ticker;
            if let Some(problem) = problem {
                warn!(symbol, problem, "history incomplete");
                about.incomplete.push(symbol.clone());
            }
            let same = in_last_shares(symbol, &series, &splits, last, &mut adjustments);
            let taken_back = withdrawn
                .into_iter()
                .map(|(on, split)| adjustment(symbol, on, split, State::Withdrawn));
            adjustments.extend(taken_back);
            let same = without_dividends(symbol, &same, &mut adjustments);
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
                        id: id.clone(),
                        symbol: symbol.clone(),
                        bar,
                        dividends,
                        listed,
                    }),
            );
        }
        rows.sort_by(|a, b| (a.day, &a.symbol).cmp(&(b.day, &b.symbol)));
        let priced = |ticker: &&String| {
            let days = collected.get(&register.id(ticker, self.today));
            days.is_some_and(|days| days.contains_key(&last))
        };
        about.missing = self
            .symbols
            .listed
            .iter()
            .filter(|symbol| !priced(symbol))
            .cloned()
            .collect();
        about.incomplete.sort();
        about.incomplete.dedup();
        about.jumps.sort();
        adjustments.sort_by(|a, b| (&a.symbol, a.day, a.kind).cmp(&(&b.symbol, b.day, b.kind)));
        let unseen = adjustments
            .iter()
            .filter(|adjustment| adjustment.state == State::Unseen);
        let unseen: Vec<String> = unseen
            .map(|adjustment| format!("{} {}", adjustment.symbol, adjustment.day))
            .collect();

        info!(%last, rows = rows.len(), symbols = symbols.len(), missing = about.missing.len(), "panel");
        if !(about.jumps.is_empty() && unseen.is_empty()) {
            warn!(
                jumps = about.jumps.join(", "),
                unseen_splits = unseen.join(", "),
                "look at these"
            );
        }
        let mut new = Published {
            version: VERSION,
            day: last,
            run: self.run.into(),
            published_at: self.now,
            prices: format!("panel/{last}/{}.parquet", self.run),
            adjustments: format!("panel/{last}/{}-adjustments.parquet", self.run),
            members: self.symbols.file.clone(),
            rows: rows.len(),
        };
        self.store
            .write(&new.prices, prices_file(&rows, &about).map_err(|e| e.to_string())?)?;
        self.store.write(
            &new.adjustments,
            adjustments_file(&adjustments, &about).map_err(|e| e.to_string())?,
        )?;
        self.publish(&mut new, held, &about)
    }

    /// Those of share classes. Returns the listed ones for which there is no new answer. They keep what we had.
    fn add_dividends(&self, collected: &mut Collected, splits: &Splits) -> Result<Vec<String>, String> {
        let register = &self.symbols.securities;
        let mut ours = ShareClasses::read(self.store)?;
        let mut without = Vec::new();
        for (id, days) in collected {
            let ticker = register.ticker(id, self.today);
            let first = days.keys().next().filter(|_| is_share_class(&ticker));
            let Some(first) = first.copied() else { continue };
            let listed = self.symbols.listed.contains(&ticker);
            if (listed || self.symbols.departed.contains(&ticker))
                && let Err(problem) = ours.update(self.ask, id, &ticker, first, self.today)
            {
                warn!(symbol = ticker, problem, "no new dividends");
                without.extend(listed.then_some(ticker));
            }
            let [splits, _] = splits.of(&register.names(id));
            ours.add_to(id, days, &splits);
        }
        ours.write(self.store)?;
        Ok(without)
    }

    fn publish(&self, new: &mut Published, held: Option<(u32, Published)>, about: &About) -> Result<(), String> {
        let too_many = |count: usize| count as f64 > self.symbols.listed.len() as f64 * (1.0 - ENOUGH);
        let mut problems = Vec::new();
        if too_many(about.missing.len()) {
            problems.push(format!("{} symbols have no price on {}", about.missing.len(), new.day));
        }
        if too_many(about.incomplete.len()) {
            problems.push(format!("{} histories are incomplete", about.incomplete.len()));
        }
        let number = held.as_ref().map_or(1, |(number, _)| number + 1);
        if let Some((_, held)) = held {
            if (new.rows as f64) < held.rows as f64 * ENOUGH {
                problems.push(format!("it has {} rows and the last one has {}", new.rows, held.rows));
            }
            if new.day < held.day {
                problems.push(format!("it ends on {} and the last one on {}", new.day, held.day));
            }
        }
        if !problems.is_empty() {
            return Err(format!("the new table isn't published: {}", problems.join("; ")));
        }
        new.published_at = Timestamp::now();
        // If another run published since we began, the number is taken and this fails.
        let record = serde_json::to_vec(new).map_err(|e| e.to_string())?;
        self.store
            .write(&format!("{PUBLISHED}/{number:08}.json"), record.into())?;
        info!(day = %new.day, number, "published");
        Ok(())
    }

    /// Every day we have, and every price on them.
    fn collected(&self) -> Result<(Vec<Date>, Collected), String> {
        let mut sessions = Vec::new();
        let mut collected: Collected = BTreeMap::new();
        for (day, file) in prices::files(self.store)? {
            sessions.push(day);
            for ((day, symbol), bar) in file.rows {
                if !self.levels.contains(&symbol) {
                    let id = self.symbols.securities.id(&symbol, day);
                    collected.entry(id).or_default().insert(day, bar);
                }
            }
        }
        Ok((sessions, collected))
    }
}

/// Applies each split to the prices that are still in the shares from before it, the newest split first.
fn in_last_shares(
    symbol: &str,
    series: &Series,
    splits: &BTreeMap<Date, Split>,
    last: Date,
    adjustments: &mut Vec<Adjustment>,
) -> BTreeMap<Date, Bar> {
    let mut same = series.clone();
    for (&on, &split) in splits.range(..=last).rev() {
        // The later splits are done. So if this one is real, it is the step between the last price in the old shares
        // and the next one, which can be from a history and from before the split.
        let old = same.iter().rfind(|(_, (_, shares_of))| *shares_of < on);
        let next = old.and_then(|(day, _)| same.range(*day..).nth(1));
        let seen = match (old, next) {
            (Some((_, (old, _))), Some((_, (next, _)))) => {
                split.seen_between(old.close, next.open.unwrap_or(next.close))
            }
            _ => true,
        };
        let state = if seen { State::Applied } else { State::Unseen };
        adjustments.push(adjustment(symbol, on, split, state));
        let (price, shares) = split.factors();
        for (bar, _) in same.values_mut().filter(|(_, shares_of)| seen && *shares_of < on) {
            *bar = bar.in_other_shares(price, shares);
        }
    }
    same.into_iter().map(|(day, (bar, _))| (day, bar)).collect()
}

fn adjustment(symbol: &str, day: Date, split: Split, state: State) -> Adjustment {
    let (price, shares) = split.factors();
    Adjustment {
        symbol: symbol.into(),
        day,
        kind: "split",
        price,
        volume: 1.0 / shares,
        state,
    }
}

/// Takes each dividend out of the prices before it, as if it had been invested in the same stock.
fn without_dividends(
    symbol: &str,
    series: &BTreeMap<Date, Bar>,
    adjustments: &mut Vec<Adjustment>,
) -> BTreeMap<Date, (Bar, f64)> {
    let mut kept = 1.0;
    let mut later: Option<(Date, &Bar)> = None;
    let mut without = BTreeMap::new();
    for (day, bar) in series.iter().rev() {
        if let Some((on, paid)) = later.and_then(|(on, later)| Some((on, later.dividend?)))
            && paid < bar.close
        {
            let price = 1.0 - paid / bar.close;
            kept *= price;
            let symbol = symbol.to_owned();
            adjustments.push(Adjustment {
                symbol,
                day: on,
                kind: "dividend",
                price,
                volume: 1.0,
                state: State::Applied,
            });
        }
        without.insert(*day, (bar.in_other_shares(kept, 1.0), kept));
        later = Some((*day, bar));
    }
    without
}

/// The name, whether it can be empty, and the values.
type Column = (&'static str, bool, Arc<dyn Array>);

fn prices_file(rows: &[Row], about: &About) -> Result<Bytes, FileError> {
    let number = |pick: fn(&Bar) -> Option<f64>| -> Arc<dyn Array> {
        Arc::new(rows.iter().map(|row| pick(&row.bar)).collect::<Float64Array>())
    };
    let columns = vec![
        ("trading_day", false, days(rows.iter().map(|row| row.day))),
        ("id", false, texts(rows.iter().map(|row| row.id.as_str()))),
        ("ticker", false, texts(rows.iter().map(|row| row.symbol.as_str()))),
        ("open_raw", true, number(|bar| bar.open)),
        ("high_raw", true, number(|bar| bar.high)),
        ("low_raw", true, number(|bar| bar.low)),
        ("close_raw", false, number(|bar| Some(bar.close))),
        ("volume_raw", true, number(|bar| bar.volume)),
        ("dividends", false, numbers(rows.iter().map(|row| row.dividends))),
        ("source", false, texts(rows.iter().map(|row| row.bar.source.name()))),
        (
            "listed",
            false,
            Arc::new(rows.iter().map(|row| Some(row.listed)).collect::<BooleanArray>()),
        ),
    ];
    file(columns, about)
}

fn adjustments_file(rows: &[Adjustment], about: &About) -> Result<Bytes, FileError> {
    let state = |row: &Adjustment| match row.state {
        State::Applied => "applied",
        State::Unseen => "unseen",
        State::Withdrawn => "withdrawn",
    };
    let columns = vec![
        ("ticker", false, texts(rows.iter().map(|row| row.symbol.as_str()))),
        ("day", false, days(rows.iter().map(|row| row.day))),
        ("kind", false, texts(rows.iter().map(|row| row.kind))),
        ("price", false, numbers(rows.iter().map(|row| row.price))),
        ("volume", false, numbers(rows.iter().map(|row| row.volume))),
        ("state", false, texts(rows.iter().map(state))),
    ];
    file(columns, about)
}

fn days(days: impl Iterator<Item = Date>) -> Arc<dyn Array> {
    Arc::new(Date32Array::from_iter_values(days.map(day_number)))
}

fn texts<'a>(texts: impl Iterator<Item = &'a str>) -> Arc<dyn Array> {
    Arc::new(StringArray::from_iter_values(texts))
}

fn numbers(numbers: impl Iterator<Item = f64>) -> Arc<dyn Array> {
    Arc::new(Float64Array::from_iter_values(numbers))
}

fn file(columns: Vec<Column>, about: &About) -> Result<Bytes, FileError> {
    let field = |(name, empty, values): &Column| Field::new(*name, values.data_type().clone(), *empty);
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
        securities::Securities,
    };

    fn bar_at(close: f64) -> Bar {
        Bar {
            open: Some(close),
            high: Some(close),
            low: Some(close),
            close,
            volume: Some(600.0),
            vwap: None,
            dividend: None,
            source: Source::Polygon,
        }
    }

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
            let rows: Rows = prices
                .iter()
                .map(|(symbol, close)| ((day, (*symbol).to_owned()), bar_at(*close)))
                .collect();
            let file = PriceFile {
                rows,
                about: crate::bar::About::default(),
            };
            self.store
                .write(&prices::file_name(day), file.to_parquet().unwrap())
                .unwrap();
        }

        fn run(&self, listed: &[&str], answers: &Answers) -> Result<(), String> {
            let mut splits = Splits::read(&self.store).unwrap();
            // The prices job does this, and fails if it can't.
            let _ = splits.update(&Fake(answers), "", &self.store, WEDNESDAY, MONDAY);
            let mut securities = Securities::default();
            for (ticker, cusip, day) in [("OLD", "1", FRIDAY), ("NEW", "1", MONDAY), ("OLD", "2", MONDAY)] {
                securities.see(ticker, &[cusip.to_owned()], false, day).unwrap();
            }
            let panel = Panel {
                ask: &Fake(answers),
                store: &self.store,
                symbols: &Symbols {
                    listed: listed.iter().map(|s| (*s).to_owned()).collect(),
                    securities,
                    ..Symbols::default()
                },
                levels: BTreeSet::new(),
                history_start: WEDNESDAY,
                days: 600,
                now: Timestamp::UNIX_EPOCH,
                today: MONDAY,
                run: &uuid::Uuid::new_v4().to_string(),
            };
            panel.build()
        }

        /// The closing prices and volumes of one symbol in the newest panel, and what the panel says about itself.
        fn build(&self, listed: &[&str], symbol: &str, answers: &Answers) -> (Vec<(f64, f64)>, Value) {
            self.run(listed, answers).unwrap();
            let name = self.store.list(PUBLISHED).unwrap().pop().unwrap();
            let newest = self.store.read(&format!("{PUBLISHED}/{name}")).unwrap().unwrap();
            let newest: Published = serde_json::from_slice(&newest).unwrap();
            let file = self.store.read(&newest.prices).unwrap().unwrap();
            let reader = ParquetRecordBatchReaderBuilder::try_new(file).unwrap();
            let about = reader.metadata().file_metadata().key_value_metadata().unwrap()[0]
                .value
                .clone()
                .unwrap();
            let batch = reader.build().unwrap().next().unwrap().unwrap();
            let mut about: Value = serde_json::from_str(&about).unwrap();
            let file = self.store.read(&newest.adjustments).unwrap().unwrap();
            let states = ParquetRecordBatchReaderBuilder::try_new(file)
                .unwrap()
                .build()
                .unwrap()
                .flat_map(|rows| {
                    let rows = rows.unwrap();
                    let states = rows.column_by_name("state").unwrap().as_string::<i32>();
                    states.iter().map(|state| state.unwrap().to_owned()).collect::<Vec<_>>()
                });
            about["states"] = states.collect();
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
            (rows, about)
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
        // At first nobody told us about it.
        let unknown = move |url: &str| {
            if url.contains("polygon") {
                Ok(json!({}))
            } else {
                answers(url)
            }
        };
        assert_eq!(desk.build(&["AAA"], "AAA", &unknown).0[0], (21.0, 600.0));
        assert_eq!(
            desk.build(&["AAA"], "AAA", &answers).0,
            [(20.0, 630.0), (20.5, 600.0), (20.5, 600.0)]
        );
        // The same if it left our list before the split became known.
        let desk = Desk::new(&[(MONDAY, &[("AAA", 20.5)])]);
        assert_eq!(desk.build(&["AAA"], "AAA", &unknown).0[0], (21.0, 600.0));
        assert_eq!(desk.build(&[], "AAA", &answers).0[0], (20.0, 630.0));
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
                json!({"1": {"date": opening(FRIDAY), "amount": 1.952_381}});
            Ok(answer)
        };
        // One dollar was cash, and one share in twenty the rest.
        let (price, volume) = desk.build(&["AAA"], "AAA", &answers).0[0];
        assert!(
            (price - 20.0 / 1.05 * (1.0 - 1.0 / (20.0 / 1.05))).abs() < 1e-4,
            "{price}"
        );
        assert_eq!(volume, 630.0);
    }

    #[test]
    fn a_stock_dividend_that_became_known_late_counts_twice() {
        let desk = Desk::new(&[
            (THURSDAY, &[("BF-B", 21.0)]),
            (FRIDAY, &[("BF-B", 20.0)]),
            (MONDAY, &[("BF-B", 20.0)]),
        ]);
        let answers = |known: bool| {
            move |url: &str| {
                if url.contains("polygon") {
                    return Ok(if known {
                        split("BF.B", FRIDAY, 1.0, 1.05)
                    } else {
                        json!({})
                    });
                }
                let mut answer = yahoo_answer(&[(THURSDAY, 21.0), (FRIDAY, 20.0), (MONDAY, 20.0)], json!({}));
                answer["chart"]["result"][0]["events"]["dividends"] =
                    json!({"1": {"date": opening(FRIDAY), "amount": 1.0}});
                Ok(answer)
            }
        };
        let thursday = |known| desk.build(&["BF-B"], "BF-B", &answers(known)).0[0];
        // Until the split is known it looks like cash, and that is a dividend that Polygon lacks.
        assert_eq!(thursday(false), (20.0, 600.0));
        assert_eq!(thursday(true), (20.0, 630.0));
        thursday(false);
        // It left our list, and only then the split became known. So nobody asks Yahoo again.
        let mut days = BTreeMap::from([(FRIDAY, bar_at(20.0))]);
        let held = ShareClasses::read(&desk.store).unwrap();
        held.add_to("BF-B", &mut days, &BTreeMap::new());
        assert_eq!(days[&FRIDAY].dividend, Some(1.0));
        held.add_to(
            "BF-B",
            &mut days,
            &BTreeMap::from([(FRIDAY, Split { from: 1.0, to: 1.05 })]),
        );
        assert_eq!(days[&FRIDAY].dividend, None);
        // Polygon's price is a bit different, and the dividend isn't. In other shares it is.
        let mut days = BTreeMap::from([(FRIDAY, bar_at(19.8))]);
        held.add_to("BF-B", &mut days, &BTreeMap::new());
        assert_eq!(days[&FRIDAY].dividend, Some(1.0));
        let mut days = BTreeMap::from([(FRIDAY, bar_at(39.8))]);
        held.add_to(
            "BF-B",
            &mut days,
            &BTreeMap::from([(MONDAY, Split { from: 1.0, to: 2.0 })]),
        );
        assert_eq!(days[&FRIDAY].dividend, Some(2.0));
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
        let paid = without_dividends(
            "AAA",
            &BTreeMap::from([
                day(THURSDAY, 8.0, Some(1.0)),
                day(FRIDAY, 10.0, None),
                day(MONDAY, 9.0, Some(1.0)),
            ]),
            &mut Vec::new(),
        );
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
        assert_eq!(about["states"], json!(["unseen"]));
        assert_eq!(about["jumps"], json!(["BBB 2026-03-09 x2.80"]));
    }

    #[test]
    fn a_new_answer_without_a_day_that_we_had_loses_it() {
        let desk = Desk::new(&[(THURSDAY, &[("AAA", 21.0)])]);
        let yahoo = |days: &'static [(Date, f64)], split: Option<Value>| {
            move |url: &str| match &split {
                Some(split) if url.contains("polygon") => Ok(split.clone()),
                _ if url.contains("polygon") => Ok(json!({})),
                Some(_) => Ok(yahoo_answer(
                    days,
                    json!({"1": {"date": opening(FRIDAY), "numerator": 21, "denominator": 20}}),
                )),
                None => Ok(yahoo_answer(days, json!({}))),
            }
        };
        let first = yahoo(&[(WEDNESDAY, 21.0), (THURSDAY, 21.0)], None);
        desk.build(&["AAA"], "AAA", &first);
        // It was gone for a day, so the history is asked for again. There was a split on that day, and Yahoo lacks
        // Wednesday and has no other day in common with its first answer.
        desk.add(FRIDAY, &[("BBB", 1.0)]);
        desk.add(MONDAY, &[("AAA", 20.0)]);
        let second = yahoo(&[(FRIDAY, 20.0), (MONDAY, 20.0)], Some(split("AAA", FRIDAY, 1.0, 1.05)));
        let expected = [(20.0, 630.0), (20.0, 630.0), (20.0, 600.0), (20.0, 600.0)];
        assert_eq!(desk.build(&["AAA"], "AAA", &second).0, expected);
        assert_eq!(desk.build(&[], "AAA", &second).0, expected);
    }

    #[test]
    fn a_split_that_never_happened_while_it_was_gone_halves_the_past() {
        let desk = Desk::new(&[(THURSDAY, &[("AAA", 30.0)])]);
        let yahoo = |days: &'static [(Date, f64)]| {
            move |url: &str| match url {
                _ if url.contains("polygon") => Ok(split("AAA", FRIDAY, 1.0, 2.0)),
                _ => Ok(yahoo_answer(days, json!({}))),
            }
        };
        desk.build(&["AAA"], "AAA", &yahoo(&[(WEDNESDAY, 30.0), (THURSDAY, 30.0)]));
        desk.add(FRIDAY, &[("BBB", 1.0)]);
        desk.add(MONDAY, &[("AAA", 30.0)]);
        let (rows, about) = desk.build(&["AAA"], "AAA", &yahoo(&[(FRIDAY, 30.0), (MONDAY, 30.0)]));
        assert_eq!(rows, [(30.0, 600.0); 4]);
        assert_eq!(about["states"], json!(["unseen"]));
    }

    #[test]
    fn a_split_that_nobody_told_us_about_looks_like_a_loss() {
        let desk = Desk::new(&[(FRIDAY, &[("AAA", 9.0)])]);
        let answers = |url: &str| {
            if url.contains("splits") {
                Err(crate::http::Fault::Failed("polygon", "can't be reached".into()))
            } else {
                Ok(yahoo_answer(&[(FRIDAY, 9.0)], json!({})))
            }
        };
        let problem = desk.run(&["AAA"], &answers).unwrap_err();
        assert!(problem.contains("no list of splits up to 2026-03-06"), "{problem}");
        assert!(desk.store.list(PUBLISHED).unwrap().is_empty());
    }

    #[test]
    fn a_poor_table_reaches_the_readers() {
        let desk = Desk::new(&[(FRIDAY, &[("AAA", 9.0), ("BBB", 5.0)])]);
        let answers = |url: &str| {
            if url.contains("polygon") {
                Ok(json!({}))
            } else {
                Ok(yahoo_answer(&[(FRIDAY, 9.0)], json!({})))
            }
        };
        desk.run(&["AAA", "BBB"], &answers).unwrap();
        desk.add(MONDAY, &[("AAA", 9.0)]);
        let problem = desk.run(&["AAA", "BBB"], &answers).unwrap_err();
        assert!(
            problem.contains("isn't published: 1 symbols have no price"),
            "{problem}"
        );
        assert_eq!(desk.store.list(PUBLISHED).unwrap(), ["00000001.json"]);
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

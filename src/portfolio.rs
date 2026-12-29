//! What someone who holds a security needs: its whole past as it was traded, with splits and dividends beside it, what
//! it is, and what its currency was worth. One file for each, so nobody has to read the others.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use arrow::{
    array::{Array, ArrayRef, AsArray, Date32Array, Float64Array, RecordBatch, StringArray},
    datatypes::{Date32Type, Field, Float64Type, Schema},
};
use bytes::Bytes;
use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    bar::{Bar, FileError, Source, day_number, numbered_day, open, paid, parquet},
    http::at_once,
    members,
    past::{Adjustment, Past, Pasts, State},
    sources::yahoo::{self, Details, Found},
    splits::Split,
    store::Store,
};

const FILE: &str = "portfolio.json";
const FOLDER: &str = "portfolio";
const RATES: &str = "rates";
const DOLLAR: &str = "USD";
/// How long we take a name or a sector as known, in days.
const KNOWN: i64 = 30;
/// The run fails if a larger share of the symbols couldn't be had.
const TOLERATED: f64 = 0.05;

/// The symbols that somebody holds or watches.
#[derive(Default)]
pub struct Portfolio {
    /// Traded in the USA, so the other jobs collect their prices.
    pub home: BTreeSet<String>,
    /// Traded elsewhere, on other days, as Yahoo writes them: `NESN.SW`.
    pub abroad: BTreeSet<String>,
}

impl Portfolio {
    pub fn read(store: &Store, file: Option<&String>) -> Result<Self, String> {
        let symbols = file.map(|file| symbols(store, file)).transpose()?.unwrap_or_default();
        let (abroad, home) = symbols.into_iter().partition(|symbol| symbol.contains('.'));
        Ok(Self { home, abroad })
    }
}

/// A file with one symbol per line.
pub fn symbols(store: &Store, file: &str) -> Result<BTreeSet<String>, String> {
    let list = store.read(file)?.ok_or_else(|| format!("{file} isn't there"))?;
    let list = std::str::from_utf8(&list).map_err(|e| format!("can't read {file}: {e}"))?;
    let symbols = list.lines().map(str::trim).filter(|line| !line.is_empty());
    Ok(symbols.map(str::to_owned).collect())
}

/// What we know about one symbol besides its prices.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// `None` if we never had a price.
    pub currency: Option<String>,
    pub last: Option<Date>,
    /// Why the last run couldn't bring everything up to date.
    pub problem: Option<String>,
    /// Since when there is one in every run.
    pub failing: Option<Date>,
    #[serde(flatten)]
    pub details: Details,
    /// When we asked for the details.
    asked: Option<Date>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Overview {
    run: String,
    pub written_at: Timestamp,
    pub symbols: BTreeMap<String, Entry>,
    /// The last day of each exchange rate.
    pub rates: BTreeMap<String, Option<Date>>,
}

pub fn overview(store: &Store) -> Result<Option<Overview>, String> {
    store.read_json(FILE)
}

/// The closing price in the file of `symbol` on `day`, if it has one and is in `currency`.
pub fn closing(store: &Store, symbol: &str, day: Date, currency: Option<&str>) -> Result<Option<f64>, String> {
    let file = format!("{FOLDER}/{symbol}.parquet");
    let Some(held) = store.read(&file)? else {
        return Ok(None);
    };
    let (about, rows) = parse(held).map_err(|e| format!("can't read {file}: {e}"))?;
    if Some(about.currency.as_str()) != currency {
        return Ok(None);
    }
    Ok(rows.get(&day).map(|row| row.bar.close))
}

/// Inside each file.
#[derive(Serialize, Deserialize)]
struct About {
    run: String,
    written_at: Timestamp,
    currency: String,
    first: Date,
    last: Date,
}

/// One security on one day, as it was traded.
struct Row {
    bar: Bar,
    /// So many shares one became that day.
    split: Option<f64>,
    /// A part of the company went its own way that day, and the price fell by so many times. The shares stayed.
    spin_off: Option<f64>,
}

type Rows = BTreeMap<Date, Row>;

/// The currency and the last day of what was saved, or why nothing was.
type Answer = Result<(String, Date), String>;

pub struct Job<'a> {
    pub past: Pasts<'a>,
    pub portfolio: &'a Portfolio,
}

impl Job<'_> {
    pub fn collect(&self) -> Result<(), String> {
        let store = self.past.store;
        let mut overview = overview(store)?.unwrap_or_default();
        let mut problems = Vec::new();
        let mut failed = BTreeMap::new();

        let mut lasts = BTreeMap::new();
        match self.past.read(Some(&self.portfolio.home)) {
            Ok(whole) => {
                for symbol in &whole.unpaid {
                    note(&mut failed, symbol, "no new dividends".into());
                }
                for past in whole.symbols {
                    let ticker = past.ticker.clone();
                    let done = match &past.problem {
                        Some(problem) => Err(problem.clone()),
                        None => self.save(FOLDER, &ticker, DOLLAR, at_home(past)),
                    };
                    match done {
                        Ok(last) => _ = lasts.insert(ticker, (DOLLAR.to_owned(), last)),
                        Err(problem) => note(&mut failed, &ticker, problem),
                    }
                }
            }
            Err(problem) => problems.push(problem),
        }
        for (symbol, result) in self.yahoo(&self.portfolio.abroad, FOLDER, |symbol| symbol.to_owned()) {
            match result {
                Ok(found) => _ = lasts.insert(symbol, found),
                Err(problem) => note(&mut failed, &symbol, problem),
            }
        }

        let wanted: BTreeSet<&String> = self.portfolio.home.iter().chain(&self.portfolio.abroad).collect();
        overview.symbols.retain(|symbol, _| wanted.contains(symbol));
        for symbol in &wanted {
            let entry = overview.symbols.entry((*symbol).clone()).or_default();
            entry.problem = failed.get(*symbol).cloned();
            match lasts.remove(*symbol) {
                Some((currency, last)) => (entry.currency, entry.last) = (Some(currency), Some(last)),
                None => _ = entry.problem.get_or_insert("no source has a price".into()),
            }
            entry.failing = entry
                .problem
                .is_some()
                .then(|| entry.failing.unwrap_or(self.past.today));
        }
        let currencies = overview.symbols.values().filter_map(|entry| entry.currency.clone());
        let currencies: BTreeSet<String> = currencies.filter(|currency| currency != DOLLAR).collect();
        overview.rates.retain(|currency, _| currencies.contains(currency));
        for (currency, result) in self.yahoo(&currencies, RATES, |currency| format!("{currency}{DOLLAR}=X")) {
            let last = overview.rates.entry(currency.clone()).or_default();
            match result {
                Ok(found) => *last = Some(found.1),
                Err(problem) => note(&mut failed, &currency, problem),
            }
        }
        self.add_details(&mut overview)?;

        overview.run = self.past.run.into();
        overview.written_at = self.past.now;
        let file = serde_json::to_vec(&overview).map_err(|e| e.to_string())?;
        store.write(FILE, file.into())?;
        info!(
            symbols = wanted.len(),
            rates = currencies.len(),
            failed = failed.len(),
            "portfolio"
        );
        if failed.len() as f64 > wanted.len() as f64 * TOLERATED {
            problems.push(format!("{} of {} symbols couldn't be had", failed.len(), wanted.len()));
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// Asks Yahoo for the whole past of each, and saves it.
    fn yahoo(
        &self,
        names: &BTreeSet<String>,
        folder: &str,
        symbol: impl Fn(&str) -> String + Sync,
    ) -> Vec<(String, Answer)> {
        let past = &self.past;
        let one = |name: &String| {
            let mut found =
                yahoo::bars(past.ask, &symbol(name), past.history_start, past.today).map_err(|e| e.to_string())?;
            if folder == RATES {
                // On a Saturday Yahoo shows one for that day, and later takes it back.
                found.bars.retain(|day, _| day.weekday().to_monday_one_offset() < 6);
            }
            let currency = found.currency.clone().ok_or("Yahoo doesn't know it")?;
            let last = self.save(folder, name, &currency, abroad(found))?;
            Ok((currency, last))
        };
        let names: Vec<&String> = names.iter().collect();
        at_once(&names, |name| ((*name).clone(), one(name)))
    }

    /// Returns the last day. One that we had stays, also if there is no price for it in the new answer.
    fn save(&self, folder: &str, name: &str, currency: &str, traded: Traded) -> Result<Date, String> {
        let file = format!("{folder}/{name}.parquet");
        let held = match self.past.store.read(&file)? {
            Some(held) => from_parquet(held, currency).map_err(|e| format!("can't use {file}: {e}"))?,
            None => Rows::new(),
        };
        let rows = traded.rows(held);
        let days = rows.first_key_value().zip(rows.last_key_value());
        let ((first, _), (last, _)) = days.ok_or("there are no prices")?;
        let about = About {
            run: self.past.run.into(),
            written_at: self.past.now,
            currency: currency.into(),
            first: *first,
            last: *last,
        };
        let made = to_parquet(&rows, &about).map_err(|e| format!("can't make {file}: {e}"))?;
        self.past.store.write(&file, made)?;
        Ok(*last)
    }

    /// An index's list says best what a member is. For the others we ask Yahoo, once a month.
    fn add_details(&self, overview: &mut Overview) -> Result<(), String> {
        let since = self.past.today.saturating_sub(KNOWN.days());
        let old = overview
            .symbols
            .iter()
            .filter(|(_, entry)| entry.asked.is_none_or(|asked| asked < since));
        let old: Vec<String> = old.map(|(symbol, _)| symbol.clone()).collect();
        for (symbol, answer) in at_once(&old, |symbol| (symbol.clone(), yahoo::details(self.past.ask, symbol))) {
            match answer {
                Ok(Some(details)) => {
                    let entry = overview.symbols.entry(symbol).or_default();
                    (entry.details, entry.asked) = (details, Some(self.past.today));
                }
                Ok(None) => warn!(symbol, "Yahoo has no details"),
                Err(fault) => warn!(symbol, %fault, "no details"),
            }
        }
        for member in members::newest(self.past.store)? {
            if let Some(entry) = overview.symbols.get_mut(&member.symbol) {
                entry.details.name.get_or_insert(member.name);
                entry.details.sector = member.sector.or(entry.details.sector.take());
                entry.details.industry = member.industry.or(entry.details.industry.take());
            }
        }
        Ok(())
    }
}

fn note(failed: &mut BTreeMap<String, String>, symbol: &str, problem: String) {
    warn!(symbol, problem, "nothing new");
    failed.insert(symbol.to_owned(), problem);
}

/// `price` says how many times lower the price was after it, and `shares` how many shares one became.
#[derive(Clone, Copy)]
struct Event {
    price: f64,
    shares: f64,
    /// The prices before it are already in the shares of that time.
    in_prices: bool,
}

/// The prices of a source, and what happened to the shares.
struct Traded {
    bars: BTreeMap<Date, Bar>,
    events: BTreeMap<Date, Event>,
}

/// A past counts everything in the shares of its last day.
fn at_home(past: Past) -> Traded {
    let applied = past.splits.iter().filter(|split| split.state == State::Applied);
    let event = |split: &Adjustment| Event {
        price: 1.0 / split.price,
        shares: split.volume,
        in_prices: false,
    };
    Traded {
        events: applied.map(|split| (split.day, event(split))).collect(),
        bars: past.bars,
    }
}

/// Yahoo means to do the same. If its prices still show the step of a split, it didn't.
fn abroad(found: Found) -> Traded {
    let event = |(on, split): (Date, Split)| {
        let before = found.bars.range(..on).next_back();
        let after = found.bars.range(on..).next();
        let in_prices = before.zip(after).is_some_and(|((_, before), (_, after))| {
            split.visible() && split.seen_between(before.close, after.open.unwrap_or(after.close))
        });
        let (price, shares) = split.factors();
        let event = Event {
            price: 1.0 / price,
            shares: 1.0 / shares,
            in_prices,
        };
        (on, event)
    };
    Traded {
        events: found.splits.into_iter().map(event).collect(),
        bars: found.bars,
    }
}

impl Traded {
    /// Everything as it was traded, with the days that only `held` has.
    fn rows(self, held: Rows) -> Rows {
        let mut rows = held;
        // The new answer says nothing about the splits from before it begins or after it ends.
        let ends = self.bars.keys().next().zip(self.bars.keys().next_back());
        let is_outside = |day: &Date| ends.is_none_or(|(first, last)| day <= first || day > last);
        let outside = rows.iter().filter(|(day, _)| is_outside(day));
        let outside: Vec<_> = outside.map(|(day, row)| (*day, row.split, row.spin_off)).collect();
        for row in rows.values_mut() {
            (row.split, row.spin_off) = (None, None);
        }
        let mut left = self.events.clone();
        let (mut price, mut shares) = (1.0, 1.0);
        for (day, bar) in self.bars.iter().rev() {
            while let Some(event) = left.last_entry().filter(|event| event.key() > day) {
                let event = event.remove();
                if !event.in_prices {
                    price *= event.price;
                    shares *= event.shares;
                }
            }
            let row = Row {
                bar: bar.in_other_shares(price, shares),
                split: None,
                spin_off: None,
            };
            rows.insert(*day, row);
        }
        for (on, event) in self.events {
            // Its own day, or the next one with a price.
            if let Some((_, row)) = rows.range_mut(on..).next() {
                let times = |held: Option<f64>, new: f64| Some(held.unwrap_or(1.0) * new);
                if event.shares == 1.0 {
                    row.spin_off = times(row.spin_off, event.price);
                } else {
                    row.split = times(row.split, event.shares);
                }
            }
        }
        for (day, split, spin_off) in outside {
            if let Some(row) = rows
                .get_mut(&day)
                .filter(|row| row.split.is_none() && row.spin_off.is_none())
            {
                (row.split, row.spin_off) = (split, spin_off);
            }
        }
        rows
    }
}

/// What was saved.
fn from_parquet(file: Bytes, currency: &str) -> Result<Rows, FileError> {
    let (about, rows) = parse(file)?;
    if about.currency != currency {
        return Err(FileError::Column("currency: it is another one now"));
    }
    Ok(rows)
}

fn parse(file: Bytes) -> Result<(About, Rows), FileError> {
    let (about, batches) = open(file)?;
    let about: About = serde_json::from_str(&about)?;
    let mut rows = Rows::new();
    for batch in batches {
        let batch = batch?;
        let column = |name| batch.column_by_name(name).ok_or(FileError::Column(name));
        let days = column("day")?
            .as_primitive_opt::<Date32Type>()
            .ok_or(FileError::Column("day"))?;
        let maybe = |name: &'static str| {
            let Some(column) = batch.column_by_name(name) else {
                return Ok(None);
            };
            let column = column
                .as_primitive_opt::<Float64Type>()
                .ok_or(FileError::Column(name))?;
            Ok::<_, FileError>(Some(column))
        };
        let (highs, lows, volumes) = (maybe("high")?, maybe("low")?, maybe("volume")?);
        let value =
            |column: Option<&Float64Array>, at| column.and_then(|column| column.is_valid(at).then(|| column.value(at)));
        let required = |name| maybe(name)?.ok_or(FileError::Column(name));
        let closes = required("close")?;
        let number = |name| {
            let column = required(name)?;
            Ok::<_, FileError>(move |at| column.is_valid(at).then(|| column.value(at)))
        };
        let (dividend, split, spin_off) = (number("dividend")?, number("split")?, number("spin_off")?);
        let sources = column("source")?
            .as_string_opt::<i32>()
            .ok_or(FileError::Column("source"))?;
        for at in 0..batch.num_rows() {
            let bar = Bar {
                open: None,
                high: paid(value(highs, at)),
                low: paid(value(lows, at)),
                close: closes.value(at),
                volume: value(volumes, at),
                vwap: None,
                dividend: dividend(at),
                source: Source::named(sources.value(at)).ok_or(FileError::Column("source"))?,
            };
            let row = Row {
                bar,
                split: split(at),
                spin_off: spin_off(at),
            };
            rows.insert(numbered_day(days.value(at)).ok_or(FileError::Column("day"))?, row);
        }
    }
    Ok((about, rows))
}

fn to_parquet(rows: &Rows, about: &About) -> Result<Bytes, FileError> {
    let number =
        |pick: fn(&Row) -> Option<f64>| -> ArrayRef { Arc::new(rows.values().map(pick).collect::<Float64Array>()) };
    let columns: [(&str, bool, ArrayRef); 9] = [
        (
            "day",
            false,
            Arc::new(Date32Array::from_iter_values(rows.keys().map(|day| day_number(*day)))),
        ),
        ("close", false, number(|row| Some(row.bar.close))),
        ("high", true, number(|row| row.bar.high)),
        ("low", true, number(|row| row.bar.low)),
        ("volume", true, number(|row| row.bar.volume)),
        ("dividend", true, number(|row| row.bar.dividend)),
        ("split", true, number(|row| row.split)),
        ("spin_off", true, number(|row| row.spin_off)),
        (
            "source",
            false,
            Arc::new(StringArray::from_iter_values(
                rows.values().map(|row| row.bar.source.name()),
            )),
        ),
    ];
    let field = |(name, empty, column): &(&str, bool, ArrayRef)| Field::new(*name, column.data_type().clone(), *empty);
    let schema = Arc::new(Schema::new(columns.iter().map(field).collect::<Vec<_>>()));
    let columns = columns.into_iter().map(|(_, _, column)| column).collect();
    parquet(&RecordBatch::try_new(schema, columns)?, &serde_json::to_string(about)?)
}

#[cfg(test)]
mod tests {
    use arrow::{
        array::AsArray,
        datatypes::{DataType, Float64Type},
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::{bar::PriceFile, bar::Source, fake::*, http::Fault, members::Symbols, prices, splits::Splits};

    fn run(store: &Store, portfolio: &Portfolio, answers: &Answers) -> Result<(), String> {
        let ask = Fake(answers);
        Splits::read(store)
            .unwrap()
            .update(&ask, "", store, WEDNESDAY, MONDAY)
            .unwrap();
        update_dividends(store, answers).unwrap();
        let symbols = Symbols {
            listed: portfolio.home.clone(),
            ..Symbols::default()
        };
        let past = Pasts {
            ask: &ask,
            store,
            symbols: &symbols,
            levels: BTreeSet::new(),
            history_start: WEDNESDAY,
            now: Timestamp::UNIX_EPOCH,
            today: MONDAY,
            run: "test",
        };
        Job { past, portfolio }.collect()
    }

    /// The closing prices, dividends and splits in a file.
    fn rows(store: &Store, name: &str) -> Vec<[Option<f64>; 3]> {
        let file = store.read(name).unwrap().unwrap();
        let batch = open(file).unwrap().1.next().unwrap().unwrap();
        let column = |name| batch.column_by_name(name).unwrap().as_primitive::<Float64Type>().iter();
        column("close")
            .zip(column("dividend"))
            .zip(column("split"))
            .map(|((close, dividend), split)| [close, dividend, split])
            .collect()
    }

    fn split_in_two(day: Date) -> Value {
        json!({"1": {"date": opening(day), "numerator": 2, "denominator": 1}})
    }

    #[test]
    fn a_split_that_yahoo_left_in_its_prices_looks_like_a_loss() {
        let bar = |close: f64| Bar {
            open: None,
            high: None,
            low: None,
            close,
            volume: None,
            vwap: None,
            dividend: None,
            source: Source::Yahoo,
        };
        for before in [100.0, 50.0] {
            let found = Found {
                bars: [(THURSDAY, bar(before)), (FRIDAY, bar(50.0))].into(),
                splits: [(FRIDAY, Split { from: 1.0, to: 2.0 })].into(),
                currency: None,
                newest: None,
            };
            let rows = super::abroad(found).rows(Rows::new());
            let seen = |rows: &Rows| rows.values().map(|row| (row.bar.close, row.split)).collect::<Vec<_>>();
            let split = [(100.0, None), (50.0, Some(2.0)), (51.0, None)];
            assert_eq!(seen(&rows), split[..2]);
            // The next answer begins after the split.
            let later = Traded {
                bars: [(MONDAY, bar(51.0))].into(),
                events: BTreeMap::new(),
            };
            let rows = later.rows(rows);
            assert_eq!(seen(&rows), split);
            // And one ends before it.
            let earlier = Traded {
                bars: [(THURSDAY, bar(100.0))].into(),
                events: BTreeMap::new(),
            };
            assert_eq!(seen(&earlier.rows(rows)), split);
        }
    }

    #[test]
    fn two_splits_in_a_row_both_count_for_the_prices_before_them() {
        let bar = |close: f64, volume: f64| Bar {
            open: None,
            high: None,
            low: None,
            close,
            volume: Some(volume),
            vwap: None,
            dividend: None,
            source: Source::Yahoo,
        };
        let event = |from, to| {
            let (price, shares) = Split { from, to }.factors();
            Event {
                price,
                shares,
                in_prices: false,
            }
        };
        let traded = Traded {
            bars: [(WEDNESDAY, bar(100.0, 100.0)), (FRIDAY, bar(50.0, 100.0))].into(),
            events: [(THURSDAY, event(1.0, 2.0)), (MONDAY, event(1.0, 5.0))].into(),
        };
        let rows = traded.rows(Rows::new());
        assert_eq!(rows[&WEDNESDAY].bar.close, 10.0);
        assert_eq!(rows[&WEDNESDAY].bar.volume, Some(1000.0));
        assert_eq!(rows[&FRIDAY].bar.close, 10.0);
        assert_eq!(rows[&FRIDAY].bar.volume, Some(500.0));
    }

    #[test]
    fn symbols_reads_a_list_and_names_a_missing_file() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        store.write("symbols.txt", "  AAA  \n\n  BBB.SW  \n".into()).unwrap();
        assert_eq!(
            symbols(&store, "symbols.txt").unwrap(),
            ["AAA".to_owned(), "BBB.SW".to_owned()].into()
        );
        let missing = "missing-symbols.txt";
        let problem = symbols(&store, missing).unwrap_err();
        assert!(problem.contains(missing), "{problem}");
    }

    #[test]
    fn portfolio_read_sorts_symbols_by_market_and_is_empty_without_a_file() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        store.write("portfolio.txt", "AAA\nNESN.SW\n".into()).unwrap();
        let file = "portfolio.txt".to_owned();
        let portfolio = Portfolio::read(&store, Some(&file)).unwrap();
        assert_eq!(portfolio.home, ["AAA".to_owned()].into());
        assert_eq!(portfolio.abroad, ["NESN.SW".to_owned()].into());
        let portfolio = Portfolio::read(&store, None).unwrap();
        assert!(portfolio.home.is_empty());
        assert!(portfolio.abroad.is_empty());
    }

    #[test]
    fn a_split_changes_what_was_paid_before_it() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        for (day, close) in [(THURSDAY, 100.0), (FRIDAY, 50.0), (MONDAY, 51.0)] {
            let bar = Bar {
                open: None,
                high: None,
                low: None,
                close,
                volume: None,
                vwap: None,
                dividend: None,
                source: Source::Polygon,
            };
            let rows = [((day, "AAA".to_owned()), bar)].into();
            let file = PriceFile {
                rows,
                about: crate::bar::About::default(),
            };
            store
                .write(&prices::file_name(day), file.to_parquet().unwrap())
                .unwrap();
        }
        let portfolio = Portfolio {
            home: ["AAA".to_owned()].into(),
            abroad: ["BBB.SW".to_owned()].into(),
        };
        let past = [(THURSDAY, 50.0), (FRIDAY, 50.0), (MONDAY, 51.0)];
        let answers = |days: usize| {
            move |url: &str| match url {
                _ if url.contains("massive") => Ok(json!({"results": [{"ticker": "AAA", "execution_date": FRIDAY,
                    "split_from": 1, "split_to": 2, "ex_dividend_date": THURSDAY, "cash_amount": 4.0}]})),
                _ if url.contains("search") => {
                    Ok(json!({"quotes": [{"symbol": "BBB.SW", "sector": "Healthcare", "quoteType": "EQUITY"}]}))
                }
                _ if url.contains("CHFUSD") => Ok(yahoo_answer(&[(MONDAY, 1.123_456_7)], json!({}))),
                _ if url.contains("BBB.SW") => {
                    let mut answer = yahoo_answer(&past[3 - days..], split_in_two(FRIDAY));
                    answer["chart"]["result"][0]["meta"]["currency"] = json!("CHF");
                    Ok(answer)
                }
                _ => Ok(yahoo_answer(&past, split_in_two(FRIDAY))),
            }
        };
        // Yahoo doesn't say what a currency's prices are in here, so there is no rate yet.
        assert!(run(&store, &portfolio, &answers(3)).is_err());
        let traded = [
            [Some(100.0), Some(4.0), None],
            [Some(50.0), None, Some(2.0)],
            [Some(51.0), None, None],
        ];
        assert_eq!(rows(&store, "portfolio/AAA.parquet"), traded);
        let abroad = traded.map(|[close, _, split]| [close, None, split]);
        assert_eq!(rows(&store, "portfolio/BBB.SW.parquet"), abroad);
        let overview = overview(&store).unwrap().unwrap();
        let entry = &overview.symbols["BBB.SW"];
        assert_eq!(entry.details.sector.as_deref(), Some("Health Care"));
        assert_eq!((entry.currency.as_deref(), entry.last), (Some("CHF"), Some(MONDAY)));

        assert_eq!(entry.details.kind.as_deref(), Some("EQUITY"));

        // Yahoo answers with a part of the past, then without a day in the middle, and then with nothing.
        assert!(run(&store, &portfolio, &answers(1)).is_err());
        assert_eq!(rows(&store, "portfolio/BBB.SW.parquet"), abroad);
        let gap = |url: &str| match url {
            _ if url.contains("BBB.SW") => {
                let mut answer = yahoo_answer(&[past[0], past[2]], split_in_two(FRIDAY));
                answer["chart"]["result"][0]["meta"]["currency"] = json!("CHF");
                Ok(answer)
            }
            _ => answers(3)(url),
        };
        assert!(run(&store, &portfolio, &gap).is_err());
        assert_eq!(rows(&store, "portfolio/BBB.SW.parquet"), abroad);
        let down = |url: &str| match url {
            _ if url.contains("massive") => Ok(json!({})),
            _ => Err(Fault::Failed("test", "is down".into())),
        };
        assert!(run(&store, &portfolio, &down).is_err());
        assert_eq!(rows(&store, "portfolio/BBB.SW.parquet"), abroad);
    }

    /// Writes a file with only the columns that were there before the day's range and volume.
    fn write_old_file(store: &Store, name: &str, rows: &[(Date, f64, Source)]) {
        let empty = || Arc::new(Float64Array::from(vec![None; rows.len()])) as ArrayRef;
        let columns: Vec<ArrayRef> = vec![
            Arc::new(Date32Array::from_iter_values(
                rows.iter().map(|(day, _, _)| day_number(*day)),
            )),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|(_, close, _)| *close))),
            empty(),
            empty(),
            empty(),
            Arc::new(StringArray::from_iter_values(
                rows.iter().map(|(_, _, source)| source.name()),
            )),
        ];
        let schema = Arc::new(Schema::new(vec![
            Field::new("day", DataType::Date32, false),
            Field::new("close", DataType::Float64, false),
            Field::new("dividend", DataType::Float64, true),
            Field::new("split", DataType::Float64, true),
            Field::new("spin_off", DataType::Float64, true),
            Field::new("source", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(schema, columns).unwrap();
        let about = About {
            run: "old".into(),
            written_at: Timestamp::UNIX_EPOCH,
            currency: DOLLAR.into(),
            first: rows.first().unwrap().0,
            last: rows.last().unwrap().0,
        };
        let file = parquet(&batch, &serde_json::to_string(&about).unwrap()).unwrap();
        store.write(name, file).unwrap();
    }

    #[test]
    fn a_file_without_the_day_s_range_is_read_and_filled() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let name = "portfolio/AAA.parquet";
        write_old_file(
            &store,
            name,
            &[(WEDNESDAY, 100.0, Source::Polygon), (THURSDAY, 101.0, Source::Polygon)],
        );

        let answers: &Answers = &|_| Err(Fault::Failed("test", "no internet".into()));
        let ask = Fake(answers);
        let symbols = Symbols::default();
        let past = Pasts {
            ask: &ask,
            store: &store,
            symbols: &symbols,
            levels: BTreeSet::new(),
            history_start: WEDNESDAY,
            now: Timestamp::UNIX_EPOCH,
            today: MONDAY,
            run: "test",
        };
        let job = Job {
            past,
            portfolio: &Portfolio::default(),
        };
        let traded = Traded {
            bars: [(
                FRIDAY,
                Bar {
                    open: None,
                    high: Some(104.0),
                    low: Some(100.0),
                    close: 102.0,
                    volume: Some(600.0),
                    vwap: None,
                    dividend: None,
                    source: Source::Yahoo,
                },
            )]
            .into(),
            events: BTreeMap::new(),
        };
        assert_eq!(job.save(FOLDER, "AAA", DOLLAR, traded).unwrap(), FRIDAY);

        let file = store.read(name).unwrap().unwrap();
        let batch = open(file).unwrap().1.next().unwrap().unwrap();
        let schema = batch.schema();
        let names: Vec<_> = schema.fields().iter().map(|field| field.name().as_str()).collect();
        assert_eq!(
            names,
            [
                "day", "close", "high", "low", "volume", "dividend", "split", "spin_off", "source"
            ]
        );
        let numbers = |name: &str| {
            batch
                .column_by_name(name)
                .unwrap()
                .as_primitive::<Float64Type>()
                .iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(numbers("close"), [Some(100.0), Some(101.0), Some(102.0)]);
        assert_eq!(numbers("high"), [None, None, Some(104.0)]);
        assert_eq!(numbers("low"), [None, None, Some(100.0)]);
        assert_eq!(numbers("volume"), [None, None, Some(600.0)]);
        let sources = batch.column_by_name("source").unwrap().as_string::<i32>();
        assert_eq!(
            sources.iter().collect::<Vec<_>>(),
            [Some("polygon"), Some("polygon"), Some("yahoo")]
        );
    }
}

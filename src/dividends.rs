//! Every dividend on the market since we began, in Polygon's words: how much, who gets it, and when it is paid. The
//! prices take their dividends from here, and whoever holds a stock can tell which money has to come on a day.

use std::{collections::BTreeMap, sync::Arc};

use arrow::{
    array::{Array, ArrayRef, AsArray, Date32Array, Float64Array, RecordBatch, StringArray},
    datatypes::{DataType, Date32Type, Field, Float64Type, Schema},
};
use bytes::Bytes;
use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::{
    bar::{FileError, PriceFile, day_number, numbered_day, open, parquet},
    http::Ask,
    sources::polygon,
    splits::lost_many,
    store::Store,
};

const FILE: &str = "dividends.parquet";
/// Polygon corrects and completes the last days. This is less than the time for which the prices look for a change.
const AGAIN: i64 = 20;
/// Only what is newer can be taken back. So if a list lacks one by mistake, there are days enough to get it again.
const OPEN: i64 = 10;
/// Now and then the money comes before the day on which the price falls.
const AHEAD: i64 = 14;
/// Of a thousand dividends, one is paid later than this. So the first list already has what is paid today.
const OWED: i64 = 100;

#[derive(Clone, Debug, PartialEq)]
pub struct Dividend {
    pub symbol: String,
    /// Who buys on this day or later doesn't get it.
    pub ex: Date,
    pub amount: f64,
    pub currency: Option<String>,
    /// Such as `recurring` or `special`.
    pub kind: Option<String>,
    pub declared: Option<Date>,
    /// Who holds the stock at the end of this day gets it.
    pub record: Option<Date>,
    pub paid: Option<Date>,
}

impl Dividend {
    pub fn in_dollars(&self) -> bool {
        self.currency.as_deref().is_none_or(|currency| currency == "USD")
    }
}

/// It is inside the file, so a reader knows what its silence means.
#[derive(Default, Deserialize, Serialize)]
struct About {
    run: String,
    written_at: Timestamp,
    /// We asked for all dividends from the first to the second of these days, by the day in `ex`.
    since: Option<Date>,
    through: Option<Date>,
}

#[derive(Default)]
pub struct Dividends {
    about: About,
    /// A stock can pay two on one day.
    rows: BTreeMap<(Date, String), Vec<Dividend>>,
}

/// Where the list comes from, and for whom.
pub struct Request<'a> {
    pub ask: &'a dyn Ask,
    pub key: &'a str,
    /// The first day whose dividends are needed.
    pub first: Date,
    pub today: Date,
    pub now: Timestamp,
    pub run: &'a str,
    /// Whether a symbol is on our list.
    pub ours: &'a dyn Fn(&str) -> bool,
}

impl Dividends {
    pub fn read(store: &Store) -> Result<Self, String> {
        match store.read(FILE)? {
            Some(file) => Self::from_parquet(file).map_err(|e| format!("can't read {FILE}: {e}")),
            None => Ok(Self::default()),
        }
    }

    /// Without a list, what the prices already took from Polygon is what its first one is compared with.
    pub fn begin(&mut self, files: &[(Date, PriceFile)]) {
        let paid = files.iter().flat_map(|(_, file)| &file.rows);
        for ((ex, symbol), bar) in paid {
            let Some(amount) = bar.dividend else { continue };
            let dividend = Dividend {
                symbol: symbol.clone(),
                ex: *ex,
                amount,
                currency: None,
                kind: None,
                declared: None,
                record: None,
                paid: None,
            };
            self.rows.insert((*ex, symbol.clone()), vec![dividend]);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Whether we have a whole list for that day.
    pub fn cover(&self, day: Date) -> bool {
        self.about.since.is_some_and(|since| since <= day) && self.about.through.is_some_and(|through| day <= through)
    }

    /// The dollars that each share pays to those who had it before that day.
    pub fn on(&self, day: Date, symbol: &str) -> Option<f64> {
        let rows = self.rows.get(&(day, symbol.to_owned()))?;
        let dollars: Vec<f64> = rows
            .iter()
            .filter(|row| row.in_dollars())
            .map(|row| row.amount)
            .collect();
        (!dollars.is_empty()).then(|| dollars.iter().sum())
    }

    /// Asks for what is new, and saves it. If the list suddenly lacks many of the open days, it takes none back, fails the
    /// run, and the newest days stay without a whole list. That ends when those days are no longer open.
    pub fn update(&mut self, request: &Request, store: &Store) -> Result<(), String> {
        let Request { ask, key, today, .. } = *request;
        let first = request.first.min(today.saturating_sub(OWED.days()));
        let known = self.about.since.is_some_and(|since| since <= first);
        let through = self.about.through.filter(|_| known);
        let from = through.map_or(first, |day| day.min(today.saturating_sub(AGAIN.days())));
        let found = polygon::dividends(ask, key, from, today.saturating_add(AHEAD.days()))
            .map_err(|fault| fault.to_string())?;
        info!(%from, found = found.len(), "dividends");
        let mut new: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for row in found {
            new.entry((row.ex, row.symbol.clone())).or_default().push(row);
        }
        let open = (today.saturating_sub(OPEN.days()), String::new());
        // Ours are few among all, so they are also counted alone.
        let short = [&|_: &str| true, request.ours]
            .into_iter()
            .find_map(|counts: &dyn Fn(&str) -> bool| {
                let held = self.rows.range(&open..);
                let held = held.filter(|((_, symbol), _)| counts(symbol));
                let lost_of_had = held.map(|(key, rows)| {
                    let named = new.get(key).map_or(0, Vec::len);
                    (rows.len().saturating_sub(named), rows.len())
                });
                let (lost, had) = lost_of_had.fold((0, 0), |sum, one| (sum.0 + one.0, sum.1 + one.1));
                lost_many(lost, had).then(|| format!("polygon has {lost} of {had} no more"))
            });
        if short.is_none() {
            self.rows.split_off(&open);
            let since = self.about.since.map_or(first, |since| since.min(first));
            // From before it there is only what `begin` took from the prices.
            self.rows = self.rows.split_off(&(since, String::new()));
            self.about.since = Some(since);
            self.about.through = Some(today);
        }
        for (key, rows) in new {
            let held = self.rows.entry(key).or_default();
            if held.is_empty() || (short.is_none() && rows.len() >= held.len()) {
                *held = rows;
            }
        }
        self.about.run = request.run.to_owned();
        self.about.written_at = request.now;
        let file = self.to_parquet().map_err(|e| format!("can't make {FILE}: {e}"))?;
        store.write(FILE, file)?;
        short.map_or(Ok(()), Err)
    }

    fn to_parquet(&self) -> Result<Bytes, FileError> {
        let rows = || self.rows.values().flatten();
        let text =
            |pick: fn(&Dividend) -> Option<&str>| -> ArrayRef { Arc::new(rows().map(pick).collect::<StringArray>()) };
        let day = |pick: fn(&Dividend) -> Option<Date>| -> ArrayRef {
            Arc::new(rows().map(|row| pick(row).map(day_number)).collect::<Date32Array>())
        };
        let columns: [(&str, bool, ArrayRef); 8] = [
            ("day", false, day(|row| Some(row.ex))),
            ("symbol", false, text(|row| Some(&row.symbol))),
            (
                "amount",
                false,
                Arc::new(rows().map(|row| Some(row.amount)).collect::<Float64Array>()),
            ),
            ("currency", true, text(|row| row.currency.as_deref())),
            ("kind", true, text(|row| row.kind.as_deref())),
            ("declared", true, day(|row| row.declared)),
            ("record", true, day(|row| row.record)),
            ("paid", true, day(|row| row.paid)),
        ];
        let field =
            |(name, empty, column): &(&str, bool, ArrayRef)| Field::new(*name, column.data_type().clone(), *empty);
        let schema = Arc::new(Schema::new(columns.iter().map(field).collect::<Vec<_>>()));
        let columns = columns.into_iter().map(|(_, _, column)| column).collect();
        parquet(
            &RecordBatch::try_new(schema, columns)?,
            &serde_json::to_string(&self.about)?,
        )
    }

    fn from_parquet(file: Bytes) -> Result<Self, FileError> {
        let (about, batches) = open(file)?;
        let mut list = Self {
            about: serde_json::from_str(&about)?,
            rows: BTreeMap::new(),
        };
        for batch in batches {
            let batch = batch?;
            let column = |name, kind: DataType| {
                let column = batch.column_by_name(name).filter(|column| *column.data_type() == kind);
                column.ok_or(FileError::Column(name))
            };
            let text = |name| Ok::<_, FileError>(column(name, DataType::Utf8)?.as_string::<i32>());
            let day = |name| Ok::<_, FileError>(column(name, DataType::Date32)?.as_primitive::<Date32Type>());
            let (symbol, currency, kind) = (text("symbol")?, text("currency")?, text("kind")?);
            let (ex, declared, record, paid) = (day("day")?, day("declared")?, day("record")?, day("paid")?);
            let amount = column("amount", DataType::Float64)?.as_primitive::<Float64Type>();
            for row in 0..batch.num_rows() {
                let date = |days: &Date32Array| days.is_valid(row).then(|| numbered_day(days.value(row))).flatten();
                let word = |words: &StringArray| words.is_valid(row).then(|| words.value(row).to_owned());
                let dividend = Dividend {
                    symbol: symbol.value(row).into(),
                    ex: date(ex).ok_or(FileError::Column("day"))?,
                    amount: amount.value(row),
                    currency: word(currency),
                    kind: word(kind),
                    declared: date(declared),
                    record: date(record),
                    paid: date(paid),
                };
                let key = (dividend.ex, dividend.symbol.clone());
                list.rows.entry(key).or_default().push(dividend);
            }
        }
        Ok(list)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::fake::*;

    fn desk() -> (TempDir, Store) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        (folder, store)
    }

    fn update(store: &Store, first: Date, today: Date, answers: &Answers) -> (String, Dividends) {
        let request = Request {
            ask: &Fake(answers),
            key: "",
            first,
            today,
            now: Timestamp::UNIX_EPOCH,
            run: "",
            ours: &|symbol| symbol.starts_with("OUR"),
        };
        let problem = Dividends::read(store).unwrap().update(&request, store).err();
        (problem.unwrap_or_default(), Dividends::read(store).unwrap())
    }

    #[test]
    fn a_reader_cant_tell_which_money_comes_on_a_day() {
        let (_folder, store) = desk();
        let row = json!({"id": "E1", "ticker": "BRK.B", "ex_dividend_date": WEDNESDAY, "record_date": THURSDAY,
            "pay_date": MONDAY, "declaration_date": "2026-02-02", "cash_amount": 0.25, "currency": "USD",
            "distribution_type": "special", "frequency": 0});
        let abroad = json!({"ticker": "BRK.B", "ex_dividend_date": WEDNESDAY, "cash_amount": 9.0, "currency": "CAD"});
        let answers = |_: &str| Ok(json!({"results": [row, abroad]}));
        let (problem, list) = update(&store, THURSDAY, FRIDAY, &answers);
        assert_eq!(problem, "");
        let rows: Vec<&Dividend> = list.rows.values().flatten().collect();
        let first = Dividend {
            symbol: "BRK-B".into(),
            ex: WEDNESDAY,
            amount: 0.25,
            currency: Some("USD".into()),
            kind: Some("special".into()),
            declared: Some(jiff::civil::date(2026, 2, 2)),
            record: Some(THURSDAY),
            paid: Some(MONDAY),
        };
        assert_eq!(rows[0], &first);
        assert_eq!(
            (rows.len(), rows[1].paid, list.on(WEDNESDAY, "BRK-B")),
            (2, None, Some(0.25))
        );
        // The file says for which days its silence means that nobody pays.
        assert!(list.cover(FRIDAY.saturating_sub(OWED.days())) && list.cover(FRIDAY));
        assert!(!list.cover(FRIDAY.saturating_sub(101.days())) && !list.cover(MONDAY));
    }

    #[test]
    fn a_short_list_of_dividends_makes_the_others_losses() {
        let (_folder, store) = desk();
        let run = |day: Date, ours: &[&str], others: usize| {
            let row = |name: &str| json!({"ticker": name, "ex_dividend_date": FRIDAY, "cash_amount": 0.5});
            let others = (0..others).map(|n| format!("S{n}"));
            let names = ours.iter().map(|name| (*name).to_owned()).chain(others);
            let answer: Value = json!({"results": names.map(|name| row(&name)).collect::<Vec<_>>()});
            let (problem, list) = update(&store, FRIDAY, day, &move |_: &str| Ok(answer.clone()));
            let paid = |name: &str| list.on(FRIDAY, name).unwrap_or_default();
            (problem, list.rows.len(), paid("OUR1"), list.cover(day))
        };
        let next = MONDAY.saturating_add(1.day());
        // One pays twice.
        let ours = ["OUR1", "OUR1", "OUR2", "OUR3"];
        assert_eq!(run(MONDAY, &ours, 60), (String::new(), 63, 1.0, true));
        // An empty list, one that lacks many, and one that lacks only ours. Each adds what is new, and takes nothing.
        assert_eq!(
            run(next, &[], 0),
            ("polygon named no dividend at all".into(), 63, 1.0, false)
        );
        let problem = "polygon has 11 of 64 no more";
        assert_eq!(
            run(next, &["OUR1", "OUR2", "OUR3", "OUR4"], 50),
            (problem.into(), 64, 1.0, false)
        );
        assert_eq!(
            run(next, &["OUR4"], 60),
            ("polygon has 4 of 5 no more".into(), 64, 1.0, false)
        );
        // A few are taken back now and then.
        assert_eq!(
            run(next, &["OUR1", "OUR1", "OUR2", "OUR3"], 58),
            (String::new(), 61, 1.0, true)
        );
        // Three that pay twice, and the list has one of each two.
        let twice = ["OUR1", "OUR2", "OUR3", "OUR1", "OUR2", "OUR3"];
        assert_eq!(run(next, &twice, 58), (String::new(), 61, 1.0, true));
        let problem = "polygon has 3 of 6 no more";
        assert_eq!(run(next, &twice[..3], 58), (problem.into(), 61, 1.0, true));
        // It says more about one than we had, but such a list isn't believed in anything that we have.
        let problem = "polygon has 4 of 6 no more";
        assert_eq!(run(next, &["OUR1"; 3], 58), (problem.into(), 61, 1.0, true));
        // The last day on which this one is open, and the next. Then it stays, whatever the list says, and the run is well
        // again. A corrected one still counts.
        let later = |days: i64| FRIDAY.saturating_add(days.days());
        assert_eq!(
            run(later(10), &["OUR1"], 58),
            ("polygon has 5 of 6 no more".into(), 61, 1.0, false)
        );
        assert_eq!(run(later(11), &["OUR1"], 20), (String::new(), 61, 1.0, true));
        assert_eq!(
            run(later(12), &["OUR1", "OUR1", "OUR1"], 20),
            (String::new(), 61, 1.5, true)
        );
    }

    #[test]
    fn what_the_first_list_was_compared_with_looks_like_polygons_word() {
        let (_folder, store) = desk();
        let bar = |dividend| crate::bar::Bar {
            open: None,
            high: None,
            low: None,
            close: 5.0,
            volume: None,
            vwap: None,
            dividend,
            source: crate::bar::Source::Polygon,
        };
        let old = FRIDAY.saturating_sub(101.days());
        let rows = [
            (old, "OUR1", Some(0.5)),
            (FRIDAY, "OUR1", None),
            (FRIDAY, "OUR2", Some(0.5)),
        ];
        let rows = rows.map(|(day, symbol, dividend)| ((day, symbol.to_owned()), bar(dividend)));
        let file = PriceFile {
            rows: rows.into(),
            about: crate::bar::About::default(),
        };
        let mut list = Dividends::default();
        list.begin(&[(FRIDAY, file)]);
        assert_eq!((list.on(old, "OUR1"), list.rows.len()), (Some(0.5), 2));
        let request = Request {
            ask: &Fake(&|_: &str| Ok(json!({}))),
            key: "",
            first: FRIDAY,
            today: FRIDAY,
            now: Timestamp::UNIX_EPOCH,
            run: "",
            ours: &|_| true,
        };
        list.update(&request, &store).unwrap();
        // Only what Polygon said is left.
        assert_eq!(list.rows.keys().next().unwrap().1, "ELSE");
        assert_eq!(list.rows.len(), 1);
    }

    #[test]
    fn a_longer_past_leaves_a_hole_that_nobody_sees() {
        let (_folder, store) = desk();
        let asked = |first: Date, today: Date| {
            let url = std::sync::Mutex::new(String::new());
            let answers = |asked: &str| {
                *url.lock().unwrap() = asked.to_owned();
                Ok(json!({}))
            };
            update(&store, first, today, &answers);
            let url = url.into_inner().unwrap();
            url.split_once("gte=").unwrap().1[..10].parse::<Date>().unwrap()
        };
        assert_eq!(asked(FRIDAY, FRIDAY), FRIDAY.saturating_sub(OWED.days()));
        assert_eq!(asked(FRIDAY, MONDAY), MONDAY.saturating_sub(AGAIN.days()));
        let year = MONDAY.saturating_sub(365.days());
        assert_eq!(asked(year, MONDAY), year);
        assert_eq!(asked(MONDAY, MONDAY), MONDAY.saturating_sub(AGAIN.days()));
        // After a long outage it goes on where it was.
        assert_eq!(asked(MONDAY, MONDAY.saturating_add(40.days())), MONDAY);
    }
}

//! Every dividend on the market since we began, in Polygon's words: how much, who gets it, and when it is paid. The
//! prices don't have them, so no price is ever wrong because a dividend came late. And whoever holds a stock can tell which money has to come on a day.

use std::{collections::BTreeMap, ops::Range, sync::Arc};

use arrow::{
    array::{Array, ArrayRef, AsArray, Date32Array, Float64Array, RecordBatch, StringArray},
    datatypes::{DataType, Date32Type, Field, Float64Type, Schema},
};
use bytes::Bytes;
use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    bar::{FileError, day_number, numbered_day, open, parquet},
    http::Ask,
    sources::polygon,
    splits::lost_many,
    store::Store,
};

const FILE: &str = "dividends.parquet";
/// Every request goes back so far from the last whole list. Then a correction always arrives, and what some lists lack by
/// mistake comes back with a later one, however long the pause. Of a thousand dividends, one is paid later than this.
const BACK: i64 = 100;
/// Only what is newer can be taken back. So what a list lacks by mistake is asked for again for as long.
const OPEN: i64 = 50;
/// A list that lacks many of these days fails the run. So that ends by itself.
const NEW: i64 = 10;
/// For how many days a table can do without a new list.
const DOWN: i64 = 4;
/// Most are known by then. It is also why the money can be there before the day on which the price falls.
const AHEAD: i64 = 14;

#[derive(Clone, Debug, PartialEq)]
pub struct Dividend {
    /// Polygon's. If it comes back under another day, the day was corrected.
    pub id: Option<String>,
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

type Rows = BTreeMap<(Date, String), Vec<Dividend>>;

#[derive(Default)]
pub struct Dividends {
    about: About,
    /// A stock can pay two on one day.
    rows: Rows,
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

    /// Whether a table of those days can be made. Of our dividends, 1 in 40 is announced less than two days ahead, so a few
    /// days on which the vendor was down do little harm. After five, one in ten would be missing.
    pub fn cover(&self, first: Date, last: Date) -> bool {
        self.about.since.is_some_and(|since| since <= first)
            && self
                .about
                .through
                .is_some_and(|through| last <= through.saturating_add(DOWN.days()))
    }

    pub fn through(&self) -> Option<Date> {
        self.about.through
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

    /// Asks for what is new, and saves it. What a list lacks is taken out. If it suddenly lacks many of the newest days,
    /// nothing is taken out, the run fails, and the list isn't whole for them.
    pub fn update(&mut self, request: &Request, store: &Store) -> Result<(), String> {
        let Request { ask, key, today, .. } = *request;
        let first = request.first.min(today.saturating_sub(BACK.days()));
        let known = self.about.since.is_some_and(|since| since <= first);
        let through = self.about.through.filter(|_| known);
        let from = through.map_or(first, |day| day.saturating_sub(BACK.days()));
        let found = polygon::dividends(ask, key, from, today.saturating_add(AHEAD.days()))
            .map_err(|fault| fault.to_string())?;
        info!(%from, found = found.len(), "dividends");
        let mut new = Rows::new();
        for row in found {
            new.entry((row.ex, row.symbol.clone())).or_default().push(row);
        }
        // A corrected day can be far from the one it had, and then the old one isn't among those asked for.
        let named: BTreeMap<_, _> = new
            .iter()
            .flat_map(|(key, rows)| rows.iter().filter_map(move |row| Some((row.id.as_ref()?, key))))
            .collect();
        self.rows.retain(|key, held| {
            let moved = |row: &Dividend| {
                row.id
                    .as_ref()
                    .and_then(|id| named.get(id))
                    .is_some_and(|day| *day != key)
            };
            held.retain(|row| !moved(row));
            !held.is_empty()
        });
        let [open, newest, tomorrow] = [-OPEN, -NEW, 1].map(|days| (today.saturating_add(days.days()), String::new()));
        let short = self.lost(&new, &newest..&tomorrow, request.ours);
        if short.is_none() {
            let older = self.lost(&new, &open..&newest, request.ours);
            if let Some(problem) = &older {
                warn!(problem, "it keeps the older ones");
            }
            self.rows.split_off(if older.is_none() { &open } else { &newest });
            self.about.since = Some(self.about.since.map_or(first, |since| since.min(first)));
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

    /// Whether the new list lacks many of what we have for some days. Ours are few among all, so they are also counted
    /// alone.
    fn lost(&self, new: &Rows, days: Range<&(Date, String)>, ours: &dyn Fn(&str) -> bool) -> Option<String> {
        let lost_of = |counts: &dyn Fn(&str) -> bool| {
            let held = self.rows.range::<(Date, String), _>(days.clone());
            let held = held.filter(|((_, symbol), _)| counts(symbol));
            held.fold((0, 0), |(lost, had), (key, rows)| {
                let named = new.get(key).map_or(0, Vec::len);
                (lost + rows.len().saturating_sub(named), had + rows.len())
            })
        };
        let (lost, had) = [lost_of(&|_| true), lost_of(ours)]
            .into_iter()
            .find(|(lost, had)| lost_many(*lost, *had))?;
        Some(format!("polygon has {lost} of {had} no more"))
    }

    fn to_parquet(&self) -> Result<Bytes, FileError> {
        let rows = || self.rows.values().flatten();
        let text =
            |pick: fn(&Dividend) -> Option<&str>| -> ArrayRef { Arc::new(rows().map(pick).collect::<StringArray>()) };
        let day = |pick: fn(&Dividend) -> Option<Date>| -> ArrayRef {
            Arc::new(rows().map(|row| pick(row).map(day_number)).collect::<Date32Array>())
        };
        let columns: [(&str, bool, ArrayRef); 9] = [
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
            ("id", true, text(|row| row.id.as_deref())),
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
            let [id, symbol, currency, kind] = [text("id")?, text("symbol")?, text("currency")?, text("kind")?];
            let (ex, declared, record, paid) = (day("day")?, day("declared")?, day("record")?, day("paid")?);
            let amount = column("amount", DataType::Float64)?.as_primitive::<Float64Type>();
            for row in 0..batch.num_rows() {
                let date = |days: &Date32Array| days.is_valid(row).then(|| numbered_day(days.value(row))).flatten();
                let word = |words: &StringArray| words.is_valid(row).then(|| words.value(row).to_owned());
                let dividend = Dividend {
                    id: word(id),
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
            id: Some("E1".into()),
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
        let first = FRIDAY.saturating_sub(BACK.days());
        assert!(list.cover(first, FRIDAY.saturating_add(DOWN.days())));
        assert!(!list.cover(first.yesterday().unwrap(), FRIDAY));
        assert!(!list.cover(first, FRIDAY.saturating_add(5.days())));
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
            (problem, list.rows.len(), paid("OUR1"), list.about.through == Some(day))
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
    fn a_corrected_day_counts_a_dividend_twice() {
        let (_folder, store) = desk();
        let old = |days: i64| MONDAY.saturating_sub(days.days());
        let run = |days: &[Date]| {
            let row = |(n, day): (usize, &Date)| json!({"ticker": format!("S{n}"), "ex_dividend_date": day, "cash_amount": 0.5});
            let answer: Value = json!({"results": days.iter().enumerate().map(row).collect::<Vec<_>>()});
            let (problem, list) = update(&store, old(200), MONDAY, &move |_: &str| Ok(answer.clone()));
            let held: Vec<Date> = list.rows.keys().map(|(day, _)| *day).collect();
            (problem, held)
        };
        assert_eq!(run(&[old(40)]), (String::new(), vec![old(40)]));
        assert_eq!(run(&[old(38)]), (String::new(), vec![old(38)]));
        // If the older ones suddenly lack many, they stay.
        assert_eq!(run(&[old(38), old(30), old(30), old(30)]).1.len(), 4);
        assert_eq!(
            run(&[old(38)]),
            (String::new(), vec![old(38), old(30), old(30), old(30)])
        );
        // Its day is corrected so late that the old one is no longer asked for.
        let row = |day: Date| json!({"results": [{"id": "E1", "ticker": "LATE", "ex_dividend_date": day, "cash_amount": 0.5}]});
        for day in [old(120), old(60)] {
            let (_, list) = update(&store, old(200), MONDAY, &|_: &str| Ok(row(day)));
            let late: Vec<Date> = list
                .rows
                .keys()
                .filter(|key| key.1 == "LATE")
                .map(|key| key.0)
                .collect();
            assert_eq!(late, [day]);
        }
        // What is still to come doesn't hide that the newest are gone.
        let to_come = [MONDAY.saturating_add(3.days()); 40];
        let newest = [old(1); 3];
        assert_eq!(run(&[&newest[..], &to_come].concat()).0, "");
        assert_eq!(
            run(&[&[old(40); 3][..], &to_come].concat()).0,
            "polygon has 3 of 3 no more"
        );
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
        assert_eq!(asked(FRIDAY, FRIDAY), FRIDAY.saturating_sub(BACK.days()));
        assert_eq!(asked(FRIDAY, MONDAY), FRIDAY.saturating_sub(BACK.days()));
        let year = MONDAY.saturating_sub(365.days());
        assert_eq!(asked(year, MONDAY), year);
        assert_eq!(asked(MONDAY, MONDAY), MONDAY.saturating_sub(BACK.days()));
        // What the lists before a pause lacked by mistake is asked for again, however long it was.
        let later = MONDAY.saturating_add(140.days());
        assert_eq!(asked(MONDAY, later), MONDAY.saturating_sub(BACK.days()));
    }
}

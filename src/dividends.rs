//! Every dividend on the market since we began, in Polygon's words: how much, who gets it, and when it is paid. The
//! prices don't have them, so no price is ever wrong because a dividend came late. And whoever holds a stock can tell which money has to come on a day.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::Arc,
};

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

pub(crate) const FILE: &str = "dividends.parquet";
/// Every request goes back so far from the last whole list. Then a correction always arrives, and what some lists lack by
/// mistake comes back with a later one, however long the pause. Of a thousand dividends, one is paid later than this.
const BACK: i64 = 100;
/// So often it asks for all of them, from the first day on. So no mistake of a list stays for good, not even one in the
/// very first.
const ALL: i64 = 30;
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
    pub id: String,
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
    fn key(&self) -> (Date, String, String) {
        (self.ex, self.symbol.clone(), self.id.clone())
    }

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
    /// When we last asked for all of them.
    all: Option<Date>,
}

/// By day, symbol and id, because a stock can pay two on one day.
type Rows = BTreeMap<(Date, String, String), Dividend>;

#[derive(Default)]
pub struct Dividends {
    about: About,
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

    pub fn between(&self, first: Date, last: Date) -> impl Iterator<Item = &Dividend> {
        self.rows
            .range((first, String::new(), String::new())..)
            .map(|(_, row)| row)
            .take_while(move |row| row.ex <= last)
    }

    /// The dollars that each share pays to those who had it before that day.
    pub fn on(&self, day: Date, symbol: &str) -> Option<f64> {
        let rows = self.rows.range((day, symbol.to_owned(), String::new())..);
        let dollars: Vec<f64> = rows
            .take_while(|(key, _)| key.0 == day && key.1 == symbol)
            .filter(|(_, row)| row.in_dollars())
            .map(|(_, row)| row.amount)
            .collect();
        (!dollars.is_empty()).then(|| dollars.iter().sum())
    }

    /// Asks for what is new, and saves it. What a list lacks is taken out. If it suddenly lacks many of the newest or the coming days,
    /// nothing is taken out, the run fails, and the list isn't whole for them.
    pub fn update(&mut self, request: &Request, store: &Store) -> Result<(), String> {
        let Request { ask, key, today, .. } = *request;
        // The list only ever grows, so that it has no hole. It begins a bit early, in case that the day of the oldest one
        // that we need is corrected.
        let needed = request.first.saturating_sub(AHEAD.days());
        let since = self.about.since.unwrap_or(needed);
        let first = needed.min(since).min(today.saturating_sub(BACK.days()));
        let known = self.about.since == Some(first);
        let lately = self.about.all.is_some_and(|day| today < day.saturating_add(ALL.days()));
        let through = self.about.through.filter(|_| known && lately);
        let from = through.map_or(first, |day| day.saturating_sub(BACK.days()));
        let found = polygon::dividends(ask, key, from, today.saturating_add(AHEAD.days()))
            .map_err(|fault| fault.to_string())?;
        info!(%from, found = found.len(), "dividends");
        // A day that is corrected between two pages is on both.
        let new: BTreeMap<String, Dividend> = found.into_iter().map(|row| (row.id.clone(), row)).collect();
        let known: BTreeSet<&String> = self.rows.values().map(|row| &row.id).collect();
        // If Polygon ever numbers them anew, each new number stands for one that is the same in all else.
        let what = |row: &Dividend| {
            let named = (row.symbol.clone(), row.currency.clone(), row.kind.clone());
            (
                row.amount.to_bits(),
                named,
                [Some(row.ex), row.declared, row.record, row.paid],
            )
        };
        let mut renamed: BTreeMap<_, usize> = BTreeMap::new();
        for row in new.values().filter(|row| !known.contains(&row.id)) {
            *renamed.entry(what(row)).or_default() += 1;
        }
        let mut gone = BTreeSet::new();
        for row in self.rows.values().filter(|row| !new.contains_key(&row.id)) {
            match renamed.get_mut(&what(row)) {
                Some(left) if *left > 0 => *left -= 1,
                _ => {
                    gone.insert(row.id.clone());
                }
            }
        }

        // Whether it lacks many of what we have for some days. Ours are few among all, so they are also counted alone.
        let lacks_many = |days: Range<Date>| {
            let held: Vec<&Dividend> = self.rows.values().filter(|row| days.contains(&row.ex)).collect();
            let lost_of = |counts: &dyn Fn(&str) -> bool| {
                let held = held.iter().filter(|row| counts(&row.symbol));
                (held.clone().filter(|row| gone.contains(&row.id)).count(), held.count())
            };
            let both = [lost_of(&|_| true), lost_of(request.ours)];
            let (lost, had) = both.into_iter().find(|(lost, had)| lost_many(*lost, *had))?;
            Some(format!("polygon has {lost} of {had} no more"))
        };
        let [open, newest, tomorrow] = [-OPEN, -NEW, 1].map(|days| today.saturating_add(days.days()));
        // Somebody on the market pays on each trading day.
        let recent = new.values().any(|row| (newest..tomorrow).contains(&row.ex));
        let none = (!recent).then(|| "polygon names none of the last days".to_owned());
        let short = none
            .or_else(|| lacks_many(newest..tomorrow))
            .or_else(|| lacks_many(tomorrow..Date::MAX));
        let older = lacks_many(open..newest);
        if let Some(problem) = &older {
            warn!(problem, "it keeps the older ones");
        }
        let settled = if older.is_none() { open } else { newest };
        let kept = self
            .rows
            .iter()
            .filter(|(_, row)| gone.contains(&row.id) && (short.is_some() || row.ex < settled));
        let kept: Rows = kept.map(|(key, row)| (key.clone(), row.clone())).collect();
        self.rows = kept
            .into_iter()
            .chain(new.into_values().map(|row| (row.key(), row)))
            .collect();
        if short.is_none() {
            self.about.since = Some(first);
            self.about.through = Some(today);
            if from <= first {
                self.about.all = Some(today);
            }
        }
        self.about.run = request.run.to_owned();
        self.about.written_at = request.now;
        let file = self.to_parquet().map_err(|e| format!("can't make {FILE}: {e}"))?;
        store.write(FILE, file)?;
        short.map_or(Ok(()), Err)
    }

    fn to_parquet(&self) -> Result<Bytes, FileError> {
        let rows = || self.rows.values();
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
            ("id", false, text(|row| Some(&row.id))),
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
                    id: id.value(row).into(),
                    symbol: symbol.value(row).into(),
                    ex: date(ex).ok_or(FileError::Column("day"))?,
                    amount: amount.value(row),
                    currency: word(currency),
                    kind: word(kind),
                    declared: date(declared),
                    record: date(record),
                    paid: date(paid),
                };
                list.rows.insert(dividend.key(), dividend);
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
        // Somebody else pays on each day.
        let answers = |url: &str| {
            let mut answer = answers(url)?;
            let rows = answer.get_mut("results").and_then(Value::as_array_mut);
            if let Some(rows) = rows.filter(|rows| !rows.is_empty()) {
                rows.push(json!({"id": "NOW", "ticker": "NOW", "ex_dividend_date": today, "cash_amount": 0.1}));
            }
            Ok(answer)
        };
        let request = Request {
            ask: &Fake(&answers),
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
        let abroad = json!({"id": "E2", "ticker": "BRK.B", "ex_dividend_date": WEDNESDAY, "cash_amount": 9.0, "currency": "CAD"});
        let answers = |_: &str| Ok(json!({"results": [row, abroad]}));
        let (problem, list) = update(&store, THURSDAY, FRIDAY, &answers);
        assert_eq!(problem, "");
        let rows: Vec<&Dividend> = list.rows.values().collect();
        let first = Dividend {
            id: "E1".into(),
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
            (rows.len() - 1, rows[1].paid, list.on(WEDNESDAY, "BRK-B")),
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
            (
                problem,
                list.rows.len() - 1,
                paid("OUR1"),
                list.about.through == Some(day),
            )
        };
        let next = MONDAY.saturating_add(1.day());
        // One pays twice.
        let ours = ["OUR1", "OUR1", "OUR2", "OUR3"];
        assert_eq!(run(MONDAY, &ours, 60), (String::new(), 64, 1.0, true));
        // An empty list, one that lacks many, and one that lacks only ours. Each adds what is new, and takes nothing.
        assert_eq!(
            run(next, &[], 0),
            ("polygon named no dividend at all".into(), 64, 1.0, false)
        );
        let problem = "polygon has 11 of 65 no more";
        assert_eq!(
            run(next, &["OUR1", "OUR2", "OUR3", "OUR4"], 50),
            (problem.into(), 65, 1.0, false)
        );
        assert_eq!(
            run(next, &["OUR4"], 60),
            ("polygon has 4 of 5 no more".into(), 65, 1.0, false)
        );
        // A few are taken back now and then.
        assert_eq!(
            run(next, &["OUR1", "OUR1", "OUR2", "OUR3"], 58),
            (String::new(), 62, 1.0, true)
        );
        // Three that pay twice, and the list has one of each two.
        let twice = ["OUR1", "OUR2", "OUR3", "OUR1", "OUR2", "OUR3"];
        assert_eq!(run(next, &twice, 58), (String::new(), 64, 1.0, true));
        let problem = "polygon has 3 of 6 no more";
        assert_eq!(run(next, &twice[..3], 58), (problem.into(), 64, 1.0, true));
        // A third one of OUR1 is new.
        let problem = "polygon has 4 of 6 no more";
        assert_eq!(run(next, &["OUR1"; 3], 58), (problem.into(), 65, 1.5, true));
        // The last day on which this one is open, and the next. Then it stays, whatever the list says, and the run is well
        // again. One that is new for so old a day comes beside it.
        let later = |days: i64| FRIDAY.saturating_add(days.days());
        assert_eq!(
            run(later(10), &["OUR1"], 58),
            ("polygon has 6 of 7 no more".into(), 65, 1.5, false)
        );
        assert_eq!(run(later(11), &["OUR1"], 20), (String::new(), 65, 1.5, true));
        assert_eq!(run(later(12), &["OUR1"; 4], 20), (String::new(), 66, 2.0, true));
    }

    #[test]
    fn a_corrected_day_counts_a_dividend_twice() {
        let (_folder, store) = desk();
        let old = |days: i64| MONDAY.saturating_sub(days.days());
        let run = |days: &[Date]| {
            let row = |(n, day): (usize, &Date)| json!({"ticker": format!("S{n}"), "ex_dividend_date": day, "cash_amount": 0.5});
            let answer: Value = json!({"results": days.iter().enumerate().map(row).collect::<Vec<_>>()});
            let (problem, list) = update(&store, old(200), MONDAY, &move |_: &str| Ok(answer.clone()));
            let held: Vec<Date> = list
                .rows
                .values()
                .filter(|row| row.id != "NOW")
                .map(|row| row.ex)
                .collect();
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
        // Its day is corrected so late that the old one is no longer asked for. Then it only gets another id.
        let row = |id, day: Date| json!({"results": [{"id": id, "ticker": "LATE", "ex_dividend_date": day, "cash_amount": 0.5}]});
        for (id, day) in [("E1", old(120)), ("E1", old(60)), ("E2", old(60))] {
            let (_, list) = update(&store, old(200), MONDAY, &|_: &str| Ok(row(id, day)));
            let late: Vec<Date> = list
                .rows
                .keys()
                .filter(|key| key.1 == "LATE")
                .map(|key| key.0)
                .collect();
            assert_eq!(late, [day]);
        }
        // One of two equal ones gets another id, and one is on two pages.
        let equal = |ids: &[&str]| {
            let row = |id: &&str| json!({"id": id, "ticker": "TWO", "ex_dividend_date": old(60), "cash_amount": 0.5});
            let answer = json!({"results": ids.iter().map(row).collect::<Vec<_>>()});
            let (_, list) = update(&store, old(200), MONDAY, &|_: &str| Ok(answer.clone()));
            list.on(old(60), "TWO")
        };
        assert_eq!(equal(&["A", "B", "B"]), Some(1.0));
        assert_eq!(equal(&["C"]), Some(1.0));
        // It has older ones only, and nothing that we have shows it.
        let (_empty, empty) = desk();
        let answers =
            |_: &str| Ok(json!({"results": [{"ticker": "AAA", "ex_dividend_date": old(40), "cash_amount": 0.5}]}));
        let request = Request {
            ask: &Fake(&answers),
            key: "",
            first: MONDAY,
            today: MONDAY,
            now: Timestamp::UNIX_EPOCH,
            run: "",
            ours: &|_| true,
        };
        let problem = Dividends::default().update(&request, &empty).unwrap_err();
        assert_eq!(problem, "polygon names none of the last days");
        // What is still to come doesn't hide that the newest are gone, nor the other way around.
        let to_come = [MONDAY.saturating_add(3.days()); 40];
        let newest = [old(1); 3];
        assert_eq!(run(&[&newest[..], &to_come].concat()).0, "");
        assert_eq!(run(&newest).0, "polygon has 40 of 40 no more");
        assert_eq!(
            run(&[&[old(40); 3][..], &to_come].concat()).0,
            "polygon has 3 of 4 no more"
        );
    }

    #[test]
    fn an_answer_whose_second_page_is_broken_looks_whole() {
        let (_folder, store) = desk();
        let answers = |url: &str| {
            Ok(match url {
                _ if url.ends_with("page2") => json!({"status": "ERROR", "results": []}),
                _ => {
                    let host = url.split_once("stocks/").unwrap().0;
                    let row = json!({"ticker": "AAA", "ex_dividend_date": FRIDAY, "cash_amount": 0.5});
                    json!({"results": [row], "next_url": format!("{host}page2")})
                }
            })
        };
        let (problem, list) = update(&store, FRIDAY, MONDAY, &answers);
        assert!(
            problem.contains("can't read") && list.about.through.is_none(),
            "{problem}"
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
        let earlier = year.saturating_sub(AHEAD.days());
        assert_eq!(asked(year, MONDAY), earlier);
        assert_eq!(asked(MONDAY, MONDAY), MONDAY.saturating_sub(BACK.days()));
        // What the lists before a pause lacked by mistake is asked for again, however long it was, and at times all.
        let later = MONDAY.saturating_add(29.days());
        assert_eq!(asked(year, later), MONDAY.saturating_sub(BACK.days()));
        assert_eq!(asked(year, later.tomorrow().unwrap()), earlier);
        // However late the first day that is needed, there is no hole after the last list.
        let later = later.saturating_add(300.days());
        assert_eq!(asked(later, later), earlier);
    }
}

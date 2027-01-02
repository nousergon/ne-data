//! In which prices and volumes the newest table differs from another one, such as that of an older collector. Our other
//! columns say where a price came from, which another collector can't know.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    ops::Bound::{Excluded, Included},
    path::Path,
};

use arrow::{
    array::{Array, AsArray},
    datatypes::{Date32Type, Float64Type},
};
use bytes::Bytes;
use jiff::civil::Date;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use tracing::{info, warn};

use crate::{
    bar::{FileError, numbered_day},
    panel,
    past::{Adjustment, State},
    store::Store,
};

/// How far apart two numbers may be: vendors round prices, and count late trades differently.
const ALLOWED: f64 = 0.0005;
/// Closing prices this close in dollars are rounding, not a difference in basis.
const ROUNDING: f64 = 0.005;
const NUMBERS: [(&str, f64); 5] = [
    ("open_raw", ALLOWED),
    ("high_raw", ALLOWED),
    ("low_raw", ALLOWED),
    ("close_raw", ALLOWED),
    ("volume_raw", 0.01),
];

type Table = BTreeMap<(String, Date), [Option<f64>; 5]>;

/// Where a symbol differs.
#[derive(Debug, PartialEq)]
pub struct Difference {
    pub symbol: String,
    pub what: &'static str,
    pub days: usize,
    pub first: Date,
    pub last: Date,
    /// Ours divided by theirs on the day on which they are furthest apart.
    pub times: Option<f64>,
    /// Why a closing price differs, when the numbers prove it.
    pub why: Option<String>,
}

/// What the comparison found, as it is logged.
pub struct Compared {
    pub same: usize,
    /// How many symbols differ.
    pub symbols: usize,
    pub unexplained: usize,
    pub ours: Option<String>,
    pub theirs: Option<String>,
    pub differences: Vec<Difference>,
}

pub fn run(store: &Store, other: &Path) -> Result<(), String> {
    compared(store, other).map(drop)
}

/// Compares and logs each difference and the result.
pub fn compared(store: &Store, other: &Path) -> Result<Compared, String> {
    let (_, newest) = panel::newest(store)?.ok_or("no table was ever published")?;
    let ours = store.read(&newest.prices)?.ok_or("the newest table is gone")?;
    let ours = table(ours).map_err(|e| format!("can't read {}: {e}", newest.prices))?;
    let file = store
        .read(&newest.adjustments)?
        .ok_or_else(|| format!("{} is gone", newest.adjustments))?;
    let adjustments = panel::adjustments(file).map_err(|e| format!("can't read {}: {e}", newest.adjustments))?;
    let theirs = fs::read(other).map_err(|e| format!("can't read {}: {e}", other.display()))?;
    let theirs = table(theirs.into()).map_err(|e| format!("can't read {}: {e}", other.display()))?;
    let (same, differences) = compare(&ours, &theirs, &adjustments);
    for one in &differences {
        warn!(
            symbol = one.symbol,
            what = one.what,
            days = one.days,
            first = %one.first,
            last = %one.last,
            times = one.times,
            why = one.why.as_deref(),
            "differs"
        );
    }
    let last = |table: &Table| table.keys().map(|(_, day)| *day).max().map(|day| day.to_string());
    let symbols: BTreeSet<_> = differences.iter().map(|one| &one.symbol).collect();
    let found = Compared {
        same,
        symbols: symbols.len(),
        unexplained: unexplained(&ours, &theirs, &differences),
        ours: last(&ours),
        theirs: last(&theirs),
        differences,
    };
    info!(
        same,
        symbols = found.symbols,
        unexplained = found.unexplained,
        ours = found.ours.as_deref(),
        theirs = found.theirs.as_deref(),
        "compared"
    );
    Ok(found)
}

fn unexplained(ours: &Table, theirs: &Table, differences: &[Difference]) -> usize {
    let ours: BTreeSet<_> = ours.keys().map(|(symbol, _)| symbol).collect();
    let theirs: BTreeSet<_> = theirs.keys().map(|(symbol, _)| symbol).collect();
    // Only rounding and a difference our adjustments fully explain take a symbol out of `unexplained`.
    // `other size` is a hint, not proof.
    let proven = |why: &str| why == "rounding" || (why.starts_with("they lack:") && !why.contains("other size"));
    // A close difference already implies that both tables have the symbol.
    ours.symmetric_difference(&theirs).count()
        + differences
            .iter()
            .filter(|one| one.what == "close_raw" && one.why.as_deref().is_none_or(|why| !proven(why)))
            .count()
}

/// How many numbers are the same, and the rest by symbol. Only the days that both cover count, but every symbol does.
fn compare<'a>(ours: &'a Table, theirs: &'a Table, adjustments: &[Adjustment]) -> (usize, Vec<Difference>) {
    let first = |table: &Table| table.keys().map(|(_, day)| *day).min();
    let since = first(ours).max(first(theirs));
    let mut same = 0;
    let mut found: BTreeMap<(&'a String, &'static str), Difference> = BTreeMap::new();
    // The keys come in the order of their days.
    let mut note = |key: &'a (String, Date), what: &'static str, times: Option<f64>| {
        let (symbol, day) = key;
        let one = found.entry((symbol, what)).or_insert_with(|| Difference {
            symbol: symbol.clone(),
            what,
            days: 0,
            first: *day,
            last: *day,
            times,
            why: None,
        });
        one.days += 1;
        one.last = *day;
        let off = |times: Option<f64>| times.map_or(0.0, |times| times.ln().abs());
        if off(times) > off(one.times) {
            one.times = times;
        }
    };
    for (key, ours) in ours.iter().filter(|(key, _)| Some(key.1) >= since) {
        let Some(theirs) = theirs.get(key) else {
            note(key, "only ours", None);
            continue;
        };
        for (at, (name, tolerated)) in NUMBERS.into_iter().enumerate() {
            match (ours[at], theirs[at]) {
                (Some(ours), Some(theirs)) if (ours - theirs).abs() > tolerated * theirs.abs() => {
                    note(key, name, Some(ours / theirs));
                }
                (Some(_), Some(_)) | (None, None) => same += 1,
                _ => note(key, name, None),
            }
        }
    }
    for key in theirs
        .keys()
        .filter(|key| Some(key.1) >= since && !ours.contains_key(key))
    {
        note(key, "only theirs", None);
    }
    for one in found.values_mut().filter(|one| one.what == "close_raw") {
        one.why = explain(&one.symbol, ours, theirs, adjustments);
    }
    (same, found.into_values().collect())
}

/// Allow for representation error at exactly half a cent.
pub fn within_rounding(ours: f64, theirs: f64) -> bool {
    (ours - theirs).abs() <= ROUNDING + f64::EPSILON * ours.abs().max(theirs.abs())
}

/// Why a symbol's closing prices differ, when its adjustments and the prices prove it. `other size` is only a hint,
/// not proof, so a symbol with it still counts as unexplained.
fn explain(symbol: &str, ours: &Table, theirs: &Table, adjustments: &[Adjustment]) -> Option<String> {
    let range = (symbol.to_owned(), Date::MIN)..=(symbol.to_owned(), Date::MAX);
    let mut common = Vec::new();
    let mut rounding = true;
    for (key, values) in ours.range(range) {
        let Some(other) = theirs.get(key) else {
            continue;
        };
        let (ours, theirs) = match (values[3], other[3]) {
            (Some(a), Some(b)) => (a, b),
            (None, None) => continue,
            _ => return None,
        };
        rounding &= within_rounding(ours, theirs);
        common.push((key.1, ours / theirs));
    }
    let &(_, ratio) = common.last()?;
    if rounding {
        return Some("rounding".into());
    }
    if (ratio - 1.0).abs() > ALLOWED {
        return None;
    }
    let by_day: BTreeMap<Date, Vec<&Adjustment>> = adjustments
        .iter()
        .filter(|one| one.symbol == symbol && one.state == State::Applied)
        .fold(BTreeMap::new(), |mut by_day, one| {
            by_day.entry(one.day).or_default().push(one);
            by_day
        });
    let mut lack = Vec::new();
    let mut other = Vec::new();
    for pair in common.windows(2) {
        let (before_day, before) = pair[0];
        let (day, after) = pair[1];
        let step = before / after;
        if !step.is_finite() || step <= 0.0 {
            return None;
        }
        if (step - 1.0).abs() <= ALLOWED {
            continue;
        }
        let group: Vec<&Adjustment> = by_day
            .range((Excluded(before_day), Included(day)))
            .flat_map(|(_, ones)| ones.iter().copied())
            .collect();
        let name = |one: &Adjustment| format!("{} {}", one.kind, one.day);
        let consecutive = ours
            .range((
                Excluded((symbol.to_owned(), before_day)),
                Excluded((symbol.to_owned(), day)),
            ))
            .next()
            .is_none();
        if let [one] = group.as_slice()
            && one.day == day
            && consecutive
            && (step / one.price - 1.0).abs() > ALLOWED
        {
            other.push(name(one));
        } else {
            lack.extend(missing(&group, step)?.into_iter().map(name));
        }
    }
    match (lack.is_empty(), other.is_empty()) {
        (true, true) => None,
        (false, true) => Some(format!("they lack: {}", lack.join(", "))),
        (true, false) => Some(format!("other size: {}", other.join(", "))),
        (false, false) => Some(format!(
            "they lack: {}; other size: {}",
            lack.join(", "),
            other.join(", ")
        )),
    }
}

/// Across a gap, only a unique combination of factors proves which adjustments are missing.
fn missing<'a>(group: &[&'a Adjustment], step: f64) -> Option<Vec<&'a Adjustment>> {
    // Bound the search if a long gap covers many adjustments.
    if group.len() > 16 {
        return None;
    }
    let selected = |mask: usize| {
        group
            .iter()
            .enumerate()
            .filter_map(move |(i, &one)| (mask & (1 << i) != 0).then_some(one))
    };
    let mut matches = (1..(1 << group.len())).filter(|&mask| {
        let factor: f64 = selected(mask).map(|one| one.price).product();
        (step / factor - 1.0).abs() <= ALLOWED
    });
    let mask = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(selected(mask).collect())
}

fn table(file: Bytes) -> Result<Table, FileError> {
    let mut table = Table::new();
    for batch in ParquetRecordBatchReaderBuilder::try_new(file)?.build()? {
        let batch = batch?;
        let days = batch
            .column_by_name("trading_day")
            .and_then(|c| c.as_primitive_opt::<Date32Type>());
        let days = days.ok_or(FileError::Column("trading_day"))?;
        let tickers = batch.column_by_name("ticker").and_then(|c| c.as_string_opt::<i32>());
        let tickers = tickers.ok_or(FileError::Column("ticker"))?;
        let mut numbers = Vec::new();
        for (name, _) in NUMBERS {
            let column = batch
                .column_by_name(name)
                .and_then(|c| c.as_primitive_opt::<Float64Type>());
            numbers.push(column.ok_or(FileError::Column(name))?);
        }
        for row in 0..batch.num_rows() {
            let day = numbered_day(days.value(row)).ok_or(FileError::Column("trading_day"))?;
            let mut values = [None; 5];
            for (value, column) in values.iter_mut().zip(&numbers) {
                *value = column.is_valid(row).then(|| column.value(row));
            }
            table.insert((tickers.value(row).to_owned(), day), values);
        }
    }
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::*;

    fn closes_table(symbol: &str, closes: &[(Date, f64)]) -> Table {
        closes
            .iter()
            .map(|(day, close)| ((symbol.to_owned(), *day), [None, None, None, Some(*close), None]))
            .collect()
    }

    fn adjustment(symbol: &str, day: Date, kind: &'static str, price: f64) -> Adjustment {
        Adjustment {
            symbol: symbol.to_owned(),
            day,
            kind,
            price,
            volume: 1.0,
            state: State::Applied,
        }
    }

    fn why(ours: &Table, theirs: &Table, adjustments: &[Adjustment]) -> Option<String> {
        let (_, found) = compare(ours, theirs, adjustments);
        found
            .into_iter()
            .find(|one| one.what == "close_raw")
            .and_then(|one| one.why)
    }

    #[test]
    fn a_dividend_they_lack_is_named() {
        let days = [WEDNESDAY, THURSDAY, FRIDAY, MONDAY];
        let ours = closes_table(
            "DIV",
            &[(days[0], 9.0), (days[1], 9.0), (days[2], 10.0), (days[3], 10.0)],
        );
        let theirs = closes_table(
            "DIV",
            &[(days[0], 10.0), (days[1], 10.0), (days[2], 10.0), (days[3], 10.0)],
        );
        let adjustments = [adjustment("DIV", FRIDAY, "dividend", 0.9)];
        assert_eq!(
            why(&ours, &theirs, &adjustments).as_deref(),
            Some("they lack: dividend 2026-03-06")
        );
    }

    #[test]
    fn a_split_of_another_size_is_named() {
        let ours = closes_table("SPL", &[(FRIDAY, 10.0), (MONDAY, 10.0)]);
        let theirs = closes_table("SPL", &[(FRIDAY, 15.0), (MONDAY, 10.0)]);
        let adjustments = [adjustment("SPL", MONDAY, "split", 1.0 / 3.0)];
        assert_eq!(
            why(&ours, &theirs, &adjustments).as_deref(),
            Some("other size: split 2026-03-09")
        );
    }

    #[test]
    fn another_size_is_a_hint_and_still_counts_as_unexplained() {
        let ours = closes_table("HINT", &[(FRIDAY, 10.0), (MONDAY, 10.0)]);
        let theirs = closes_table("HINT", &[(FRIDAY, 15.0), (MONDAY, 10.0)]);
        let adjustments = [adjustment("HINT", MONDAY, "split", 1.0 / 3.0)];
        let (_, found) = compare(&ours, &theirs, &adjustments);
        assert_eq!(unexplained(&ours, &theirs, &found), 1);
    }

    #[test]
    fn a_dividend_and_a_split_are_both_named() {
        let ours = closes_table(
            "BOTH",
            &[(WEDNESDAY, 9.0), (THURSDAY, 10.0), (FRIDAY, 10.0), (MONDAY, 20.0)],
        );
        let theirs = closes_table(
            "BOTH",
            &[(WEDNESDAY, 20.0), (THURSDAY, 20.0), (FRIDAY, 20.0), (MONDAY, 20.0)],
        );
        let adjustments = [
            adjustment("BOTH", THURSDAY, "dividend", 0.9),
            adjustment("BOTH", MONDAY, "split", 0.5),
        ];
        assert_eq!(
            why(&ours, &theirs, &adjustments).as_deref(),
            Some("they lack: dividend 2026-03-05, split 2026-03-09")
        );
    }

    #[test]
    fn a_symbol_can_have_both_reasons() {
        let ours = closes_table("BOTH2", &[(THURSDAY, 9.0), (FRIDAY, 10.0), (MONDAY, 10.0)]);
        let theirs = closes_table("BOTH2", &[(THURSDAY, 15.0), (FRIDAY, 15.0), (MONDAY, 10.0)]);
        let adjustments = [
            adjustment("BOTH2", FRIDAY, "dividend", 0.9),
            adjustment("BOTH2", MONDAY, "split", 0.5),
        ];
        assert_eq!(
            why(&ours, &theirs, &adjustments).as_deref(),
            Some("they lack: dividend 2026-03-06; other size: split 2026-03-09")
        );
    }

    #[test]
    fn closing_prices_within_half_a_cent_are_rounding() {
        let ours = closes_table("RND", &[(WEDNESDAY, 1.010)]);
        let theirs = closes_table("RND", &[(WEDNESDAY, 1.005)]);
        assert_eq!(why(&ours, &theirs, &[]).as_deref(), Some("rounding"));
    }

    #[test]
    fn an_extra_day_does_not_hide_a_proven_reason() {
        let ours = closes_table(
            "EXTRA",
            &[(WEDNESDAY, 9.0), (THURSDAY, 10.0), (FRIDAY, 10.0), (MONDAY, 10.0)],
        );
        let theirs = closes_table("EXTRA", &[(WEDNESDAY, 10.0), (THURSDAY, 10.0), (FRIDAY, 10.0)]);
        let adjustments = [adjustment("EXTRA", THURSDAY, "dividend", 0.9)];
        assert_eq!(
            why(&ours, &theirs, &adjustments).as_deref(),
            Some("they lack: dividend 2026-03-05")
        );
    }

    #[test]
    fn an_extra_day_is_not_a_missing_symbol() {
        let mut ours = closes_table("AAA", &[(FRIDAY, 10.0), (MONDAY, 10.0)]);
        let theirs = closes_table("AAA", &[(FRIDAY, 10.0)]);
        ours.extend(closes_table("BBB", &[(FRIDAY, 10.0), (MONDAY, 10.0)]));
        let (_, found) = compare(&ours, &theirs, &[]);
        assert_eq!(unexplained(&ours, &theirs, &found), 1);
    }

    #[test]
    fn a_missing_close_cannot_be_rounding() {
        let ours = closes_table("AAA", &[(FRIDAY, 10.0), (MONDAY, 10.0)]);
        let mut theirs = ours.clone();
        theirs.insert(("AAA".into(), FRIDAY), [None; 5]);
        let (_, found) = compare(&ours, &theirs, &[]);
        assert_eq!(unexplained(&ours, &theirs, &found), 1);
    }

    #[test]
    fn a_missing_split_does_not_implicate_a_dividend_on_the_same_day() {
        let ours = closes_table("AAA", &[(FRIDAY, 5.0), (MONDAY, 10.0)]);
        let theirs = closes_table("AAA", &[(FRIDAY, 10.0), (MONDAY, 10.0)]);
        let adjustments = [
            adjustment("AAA", MONDAY, "dividend", 0.9),
            adjustment("AAA", MONDAY, "split", 0.5),
        ];
        assert_eq!(
            why(&ours, &theirs, &adjustments).as_deref(),
            Some("they lack: split 2026-03-09")
        );
    }

    #[test]
    fn two_possible_splits_leave_the_step_unexplained() {
        let ours = closes_table("AAA", &[(THURSDAY, 5.0), (MONDAY, 10.0)]);
        let theirs = closes_table("AAA", &[(THURSDAY, 10.0), (MONDAY, 10.0)]);
        let adjustments = [
            adjustment("AAA", FRIDAY, "split", 0.5),
            adjustment("AAA", MONDAY, "split", 0.5),
        ];
        assert_eq!(why(&ours, &theirs, &adjustments), None);
    }

    #[test]
    fn a_day_missing_from_either_table_does_not_prove_another_size() {
        let ours = closes_table("GAP", &[(THURSDAY, 10.0), (FRIDAY, 5.0), (MONDAY, 5.0)]);
        let theirs = closes_table("GAP", &[(THURSDAY, 15.0), (MONDAY, 5.0)]);
        for day in [FRIDAY, MONDAY] {
            let adjustments = [adjustment("GAP", day, "split", 0.5)];
            assert_eq!(why(&ours, &theirs, &adjustments), None);
        }

        let ours = closes_table("GAP", &[(THURSDAY, 20.0), (MONDAY, 20.0)]);
        let theirs = closes_table("GAP", &[(THURSDAY, 22.0), (FRIDAY, 22.0), (MONDAY, 20.0)]);
        let adjustments = [adjustment("GAP", FRIDAY, "split", 20.0 / 21.0)];
        assert_eq!(why(&ours, &theirs, &adjustments), None);
    }

    #[test]
    fn one_step_that_nothing_explains_hides_every_why() {
        let ours = closes_table("MIX", &[(WEDNESDAY, 10.0), (THURSDAY, 9.0), (FRIDAY, 10.0)]);
        let theirs = closes_table("MIX", &[(WEDNESDAY, 10.0), (THURSDAY, 10.0), (FRIDAY, 10.0)]);
        let adjustments = [adjustment("MIX", FRIDAY, "dividend", 0.9)];
        assert_eq!(why(&ours, &theirs, &adjustments), None);
    }

    #[test]
    fn a_price_that_differs_counts_as_the_same() {
        let row = |symbol: &str, day: Date, price: f64| ((symbol.to_owned(), day), [Some(price); 5]);
        let ours: Table = [
            row("AAA", WEDNESDAY, 1.0),
            row("AAA", THURSDAY, 5.0),
            row("AAA", FRIDAY, 10.0),
            row("BBB", FRIDAY, 1.0),
        ]
        .into();
        // It begins a day later.
        let theirs: Table = [
            row("AAA", THURSDAY, 5.001),
            row("AAA", FRIDAY, 5.0),
            row("CCC", FRIDAY, 1.0),
        ]
        .into();
        let (same, found) = compare(&ours, &theirs, &[]);
        let found: Vec<_> = found
            .iter()
            .map(|one| (&*one.symbol, one.what, one.days, one.times))
            .collect();
        assert_eq!(same, 5);
        assert_eq!(found[0], ("AAA", "close_raw", 1, Some(2.0)));
        assert_eq!(
            found[5..],
            [("BBB", "only ours", 1, None), ("CCC", "only theirs", 1, None)]
        );
    }
}

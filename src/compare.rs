//! In which prices and volumes the newest table differs from another one, such as that of an older collector. Our other
//! columns say where a price came from, which another collector can't know.

use std::{
    cmp::Ordering,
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
struct Difference {
    symbol: String,
    what: &'static str,
    days: usize,
    first: Date,
    last: Date,
    /// Ours divided by theirs on the day on which they are furthest apart.
    times: Option<f64>,
    /// Why a closing price differs, when the numbers prove it.
    why: Option<String>,
}

pub fn run(store: &Store, other: &Path) -> Result<(), String> {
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
        if let Some(why) = &one.why {
            warn!(
                symbol = one.symbol,
                what = one.what,
                days = one.days,
                first = %one.first,
                last = %one.last,
                times = one.times,
                why = why.as_str(),
                "differs"
            );
        } else {
            warn!(
                symbol = one.symbol,
                what = one.what,
                days = one.days,
                first = %one.first,
                last = %one.last,
                times = one.times,
                "differs"
            );
        }
    }
    let last = |table: &Table| table.keys().map(|(_, day)| *day).max().map(|day| day.to_string());
    let symbols: BTreeSet<_> = differences.iter().map(|one| &one.symbol).collect();
    let unexplained: BTreeSet<_> = differences
        .iter()
        .filter(|one| {
            (one.what == "close_raw" && one.why.is_none()) || one.what == "only ours" || one.what == "only theirs"
        })
        .map(|one| &one.symbol)
        .collect();
    info!(
        same,
        symbols = symbols.len(),
        unexplained = unexplained.len(),
        ours = last(&ours),
        theirs = last(&theirs),
        "compared"
    );
    Ok(())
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
    let close_symbols: BTreeSet<String> = found
        .iter()
        .filter(|((_, what), _)| *what == "close_raw")
        .map(|((symbol, _), _)| (*symbol).clone())
        .collect();
    if !close_symbols.is_empty() {
        let ours_closes = closes(ours);
        let theirs_closes = closes(theirs);
        for symbol in close_symbols {
            let why = explain(
                &symbol,
                ours_closes.get(symbol.as_str()).map_or(&[][..], Vec::as_slice),
                theirs_closes.get(symbol.as_str()).map_or(&[][..], Vec::as_slice),
                adjustments,
            );
            if let Some(one) = found
                .values_mut()
                .find(|one| one.symbol == symbol && one.what == "close_raw")
            {
                one.why = why;
            }
        }
    }
    (same, found.into_values().collect())
}

fn closes<'a>(table: &'a Table) -> BTreeMap<&'a str, Vec<(Date, f64)>> {
    let mut closes: BTreeMap<&'a str, Vec<(Date, f64)>> = BTreeMap::new();
    for ((symbol, day), values) in table {
        if let Some(close) = values[3] {
            closes.entry(symbol.as_str()).or_default().push((*day, close));
        }
    }
    closes
}

/// Why a symbol's closing prices differ, when its adjustments and the prices prove it.
fn explain(symbol: &str, ours: &[(Date, f64)], theirs: &[(Date, f64)], adjustments: &[Adjustment]) -> Option<String> {
    let mut common = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < ours.len() && j < theirs.len() {
        match ours[i].0.cmp(&theirs[j].0) {
            Ordering::Equal => {
                let (day, ours_close) = ours[i];
                let theirs_close = theirs[j].1;
                if theirs_close == 0.0 {
                    return None;
                }
                common.push((day, ours_close, theirs_close, ours_close / theirs_close));
                i += 1;
                j += 1;
            }
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
        }
    }
    if common.is_empty() {
        return None;
    }
    if common
        .iter()
        .all(|(_, ours, theirs, _)| (ours - theirs).abs() <= ROUNDING)
    {
        return Some("rounding".into());
    }
    let (Some(&(ours_day, ours_last)), Some(&(theirs_day, theirs_last))) = (ours.last(), theirs.last()) else {
        return None;
    };
    if ours_day != theirs_day || (ours_last - theirs_last).abs() > ALLOWED * theirs_last.abs() {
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
    let mut explained = false;
    for pair in common.windows(2) {
        let (before_day, _, _, before) = pair[0];
        let (day, _, _, after) = pair[1];
        let step = before / after;
        if (step - 1.0).abs() <= ALLOWED {
            continue;
        }
        let group: Vec<&Adjustment> = by_day
            .range((Excluded(before_day), Included(day)))
            .flat_map(|(_, ones)| ones.iter().copied())
            .collect();
        if group.is_empty() {
            return None;
        }
        let expected: f64 = group.iter().map(|one| one.price).product();
        let same = (step / expected - 1.0).abs() <= ALLOWED;
        for one in group {
            let item = (one.day, one.kind, format!("{} {}", one.kind, one.day));
            if same {
                lack.push(item);
            } else {
                other.push(item);
            }
        }
        explained = true;
    }
    if !explained {
        return None;
    }
    lack.sort();
    other.sort();
    let mut parts = Vec::new();
    if !lack.is_empty() {
        let names: Vec<_> = lack.into_iter().map(|(_, _, name)| name).collect();
        parts.push(format!("they lack: {}", names.join(", ")));
    }
    if !other.is_empty() {
        let names: Vec<_> = other.into_iter().map(|(_, _, name)| name).collect();
        parts.push(format!("other size: {}", names.join(", ")));
    }
    Some(parts.join("; "))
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
        let ours = closes_table("RND", &[(WEDNESDAY, 1.0), (THURSDAY, 1.0), (FRIDAY, 1.0)]);
        let theirs = closes_table("RND", &[(WEDNESDAY, 1.004), (THURSDAY, 1.004), (FRIDAY, 1.004)]);
        assert_eq!(why(&ours, &theirs, &[]).as_deref(), Some("rounding"));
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

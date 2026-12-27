//! In which prices and volumes the newest table differs from another one, such as that of an older collector. Our other
//! columns say where a price came from, which another collector can't know.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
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
    store::Store,
};

/// How far apart two numbers may be: vendors round prices, and count late trades differently.
const NUMBERS: [(&str, f64); 5] = [
    ("open_raw", 0.0005),
    ("high_raw", 0.0005),
    ("low_raw", 0.0005),
    ("close_raw", 0.0005),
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
}

pub fn run(store: &Store, other: &Path) -> Result<(), String> {
    let (_, newest) = panel::newest(store)?.ok_or("no table was ever published")?;
    let ours = store.read(&newest.prices)?.ok_or("the newest table is gone")?;
    let ours = table(ours).map_err(|e| format!("can't read {}: {e}", newest.prices))?;
    let theirs = fs::read(other).map_err(|e| format!("can't read {}: {e}", other.display()))?;
    let theirs = table(theirs.into()).map_err(|e| format!("can't read {}: {e}", other.display()))?;
    let (same, differences) = compare(&ours, &theirs);
    for one in &differences {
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
    let last = |table: &Table| table.keys().map(|(_, day)| *day).max().map(|day| day.to_string());
    let symbols: BTreeSet<_> = differences.iter().map(|one| &one.symbol).collect();
    info!(
        same,
        symbols = symbols.len(),
        ours = last(&ours),
        theirs = last(&theirs),
        "compared"
    );
    Ok(())
}

/// How many numbers are the same, and the rest by symbol. Only the days that both cover count, but every symbol does.
fn compare<'a>(ours: &'a Table, theirs: &'a Table) -> (usize, Vec<Difference>) {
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
    (same, found.into_values().collect())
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
        let (same, found) = compare(&ours, &theirs);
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

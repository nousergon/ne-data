//! Is the list of splits new, and is a split that a vendor named still not in the prices? For a few days that is normal;
//! after sixty it is forgotten.

use arrow::{array::AsArray, datatypes::Date32Type};
use jiff::ToSpan;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::Deserialize;

use super::{Problem, Stored};
use crate::bar::numbered_day;

/// A split that the prices don't show is normal for a few days.
const RECENT: i64 = 5;
/// After this it is forgotten.
const FORGOTTEN: i64 = 60;
const PUBLISHED: &str = "panel/published";

#[derive(Deserialize)]
struct Record {
    adjustments: String,
}

pub fn check(stored: &Stored) -> Result<Vec<Problem>, String> {
    let mut problems = unseen(stored)?;
    let newest = stored.today.saturating_sub(RECENT.days());
    match stored.splits() {
        Ok(list) => {
            if let Some(asked) = list.asked().filter(|asked| *asked < newest) {
                problems.insert(0, format!("the list of splits is from {asked}").into());
            }
        }
        Err(error) => problems.push(error.into()),
    }
    Ok(problems)
}

fn unseen(stored: &Stored) -> Result<Vec<Problem>, String> {
    let Some(name) = stored.store.list(PUBLISHED)?.pop() else {
        return Ok(Vec::new());
    };
    let path = format!("{PUBLISHED}/{name}");
    let record: Record = stored
        .store
        .read_json(&path)?
        .ok_or_else(|| format!("{name} is gone"))?;
    let file = stored
        .store
        .read(&record.adjustments)?
        .ok_or_else(|| format!("{} is gone", record.adjustments))?;
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)
        .map_err(|e| format!("can't read {}: {e}", record.adjustments))?;
    let newest = stored.today.saturating_sub(RECENT.days());
    let oldest = stored.today.saturating_sub(FORGOTTEN.days());
    let mut problems = Vec::new();
    for batch in reader
        .build()
        .map_err(|e| format!("can't read {}: {e}", record.adjustments))?
    {
        let batch = batch.map_err(|e| format!("can't read {}: {e}", record.adjustments))?;
        let days = batch
            .column_by_name("day")
            .and_then(|column| column.as_primitive_opt::<Date32Type>())
            .ok_or("the adjustments file has no usable day")?;
        let text = |name| {
            batch
                .column_by_name(name)
                .and_then(|column| column.as_string_opt::<i32>())
                .ok_or_else(|| format!("the adjustments file has no usable {name}"))
        };
        let (tickers, states) = (text("ticker")?, text("state")?);
        let kinds = batch
            .column_by_name("kind")
            .and_then(|column| column.as_string_opt::<i32>());
        for row in 0..batch.num_rows() {
            if states.value(row) != "unseen" {
                continue;
            }
            if kinds.is_some_and(|kinds| kinds.value(row) != "split") {
                continue;
            }
            let ticker = tickers.value(row);
            if !stored.listed.contains(ticker) {
                continue;
            }
            let day = numbered_day(days.value(row)).ok_or("the adjustments file has a day that isn't one")?;
            if day < oldest || day > newest {
                continue;
            }
            problems.push(Problem::at(
                ticker,
                Some(day),
                format!("{ticker} has an unseen split on {day}"),
            ));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::{
        array::{Array, Date32Array, Float64Array, RecordBatch, StringArray},
        datatypes::{DataType, Field, Schema},
    };
    use jiff::civil::Date;
    use serde_json::json;

    use super::{super::tests::Desk, *};
    use crate::{
        bar::{day_number, parquet},
        fake::*,
    };

    fn adjustments_file(rows: &[(&str, Date, &str, &str)]) -> bytes::Bytes {
        let schema = Arc::new(Schema::new(vec![
            Field::new("ticker", DataType::Utf8, false),
            Field::new("day", DataType::Date32, false),
            Field::new("kind", DataType::Utf8, false),
            Field::new("price", DataType::Float64, false),
            Field::new("volume", DataType::Float64, false),
            Field::new("state", DataType::Utf8, false),
        ]));
        let columns: Vec<Arc<dyn Array>> = vec![
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.0))),
            Arc::new(Date32Array::from_iter_values(rows.iter().map(|row| day_number(row.1)))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.2))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|_| 1.0))),
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|_| 1.0))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.3))),
        ];
        let batch = RecordBatch::try_new(schema, columns).unwrap();
        parquet(&batch, "{}").unwrap()
    }

    fn publish(desk: &Desk, number: u32, adjustments: &str) {
        let record = json!({"version": 1, "day": MONDAY, "run": "", "published_at": "2026-03-09T12:00:00Z",
            "prices": "", "adjustments": adjustments, "contributions": "", "members": null, "rows": 1});
        desk.store
            .write(&format!("panel/published/{number:08}.json"), record.to_string().into())
            .unwrap();
    }

    #[test]
    fn a_list_of_splits_that_stopped_looks_new() {
        let desk = Desk::new(&[]);
        for (day, problems) in [
            (MONDAY.saturating_sub(5.days()), 0),
            (MONDAY.saturating_sub(6.days()), 1),
        ] {
            let list = json!({"through": day, "by_symbol": {}, "withdrawn": {}});
            desk.store.write("splits.json", list.to_string().into()).unwrap();
            assert_eq!(desk.check(check, MONDAY).len(), problems);
        }
    }

    #[test]
    fn a_split_that_never_happened_is_forgotten() {
        let desk = Desk::new(&["AAA"]);
        let old = MONDAY.saturating_sub(61.days());
        let late = MONDAY.saturating_sub(10.days());
        let new = MONDAY.saturating_sub(3.days());
        let file = adjustments_file(&[
            ("AAA", old, "split", "unseen"),
            ("AAA", late, "split", "unseen"),
            ("AAA", new, "split", "unseen"),
            ("AAA", late, "split", "applied"),
            ("AAA", late, "split", "withdrawn"),
            ("AAA", late, "dividend", "unseen"),
            ("BBB", late, "split", "unseen"),
        ]);
        desk.store.write("panel/adjustments.parquet", file).unwrap();
        let empty = adjustments_file(&[]);
        desk.store.write("panel/empty.parquet", empty).unwrap();
        // The newest record names the file to read.
        publish(&desk, 1, "panel/empty.parquet");
        publish(&desk, 2, "panel/adjustments.parquet");
        let problem = format!("AAA has an unseen split on {late}");
        assert_eq!(desk.check(check, MONDAY), [problem.as_str()]);
        desk.store.write("splits.json", "broken".into()).unwrap();
        let lines = desk.warnings("splits", check, MONDAY);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["problem"], problem);
        assert_eq!(lines[0]["day"], json!(late));
        assert_eq!(lines[1]["problem"], "can't read splits.json");
    }
}

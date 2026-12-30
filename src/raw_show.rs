//! Shows what a vendor sent on a day, from the evidence that `raw` kept. It asks no source and writes nothing.

use std::io::{self, Write};

use arrow::{
    array::{Array, AsArray},
    datatypes::{DataType, TimeUnit, TimestampMillisecondType},
};
use bytes::Bytes;
use jiff::{Timestamp, civil::Date};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use serde::Serialize;

use crate::{bar::FileError, store::Store};

struct Answer {
    at: Timestamp,
    source: String,
    url: String,
    body: Bytes,
}

#[derive(Serialize)]
struct Listing<'a> {
    at: Timestamp,
    source: &'a str,
    url: &'a str,
    size: usize,
}

/// Prints the newest answer whose address contains `url`, byte for byte, or lists every match.
pub fn run(store: &Store, day: Date, url: &str, list: bool) -> Result<(), String> {
    let matches = matching(store, day, url)?;
    let newest = matches.last().ok_or_else(|| format!("no matching answer on {day}"))?;
    let stdout = io::stdout();
    let mut out = stdout.lock();
    if list {
        for answer in &matches {
            writeln!(out, "{}", listing(answer)?).map_err(|e| e.to_string())?;
        }
    } else {
        out.write_all(&newest.body).map_err(|e| e.to_string())?;
    }
    out.flush().map_err(|e| e.to_string())
}

fn listing(answer: &Answer) -> Result<String, String> {
    serde_json::to_string(&Listing {
        at: answer.at,
        source: &answer.source,
        url: &answer.url,
        size: answer.body.len(),
    })
    .map_err(|e| e.to_string())
}

fn matching(store: &Store, day: Date, url: &str) -> Result<Vec<Answer>, String> {
    let mut matches = Vec::new();
    visit(store, day, url, |_, at, source, url, body| {
        matches.push(Answer {
            at,
            source: source.to_owned(),
            url: url.to_owned(),
            body: Bytes::copy_from_slice(body),
        });
    })?;
    matches.sort_by_key(|answer| answer.at);
    Ok(matches)
}

/// Borrow each match while its batch is in memory. Errors name only the folder or file.
pub(crate) fn visit(
    store: &Store,
    day: Date,
    url: &str,
    mut visit: impl FnMut(&str, Timestamp, &str, &str, &[u8]),
) -> Result<(), String> {
    #[cfg(test)]
    tests::VISITS.set(tests::VISITS.get() + 1);
    let folder = format!("raw/{day}");
    for name in store.list(&folder).map_err(|_| format!("can't list {folder}"))? {
        if !name.ends_with(".parquet") {
            continue;
        }
        let path = format!("{folder}/{name}");
        let error = || format!("can't read {path}");
        let file = store.read(&path).map_err(|_| error())?.ok_or_else(error)?;
        answers(file, url, |at, source, url, body| visit(&path, at, source, url, body)).map_err(|_| error())?;
    }
    Ok(())
}

/// Reads few rows at a time so that the bodies of a batch stay within 32-bit offsets.
const BATCH: usize = 16;

fn answers(file: Bytes, url: &str, mut visit: impl FnMut(Timestamp, &str, &str, &[u8])) -> Result<(), FileError> {
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)?.with_batch_size(BATCH);
    for batch in reader.build()? {
        let batch = batch?;
        let column = |name: &'static str| batch.column_by_name(name).ok_or(FileError::Column(name));
        let clock = DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into()));
        let times = column("at")?
            .as_primitive_opt::<TimestampMillisecondType>()
            .filter(|column| *column.data_type() == clock)
            .ok_or(FileError::Column("at"))?;
        let sources = column("source")?
            .as_string_opt::<i32>()
            .ok_or(FileError::Column("source"))?;
        let urls = column("url")?.as_string_opt::<i32>().ok_or(FileError::Column("url"))?;
        let bodies = column("body")?
            .as_binary_opt::<i32>()
            .ok_or(FileError::Column("body"))?;
        for row in 0..batch.num_rows() {
            if urls.is_null(row) {
                return Err(FileError::Column("url"));
            }
            if !urls.value(row).contains(url) {
                continue;
            }
            if times.is_null(row) || sources.is_null(row) || bodies.is_null(row) {
                return Err(FileError::Column("answer"));
            }
            let at = Timestamp::from_millisecond(times.value(row)).map_err(|_| FileError::Column("at"))?;
            visit(at, sources.value(row), urls.value(row), bodies.value(row));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use arrow::{
        array::{BinaryArray, RecordBatch, StringArray, TimestampMillisecondArray},
        datatypes::{Field, Schema},
    };
    use parquet::arrow::ArrowWriter;

    use super::*;
    use crate::bar::compressed;

    thread_local! {
        pub(crate) static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(crate) fn keep(store: &Store, name: &str, rows: &[(&str, &str, &str, &[u8])]) {
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "at",
                DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
                false,
            ),
            Field::new("source", DataType::Utf8, false),
            Field::new("url", DataType::Utf8, false),
            Field::new("body", DataType::Binary, false),
        ]));
        let at = rows
            .iter()
            .map(|row| row.0.parse::<Timestamp>().unwrap().as_millisecond());
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(TimestampMillisecondArray::from_iter_values(at).with_timezone("UTC")),
                Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.1))),
                Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.2))),
                Arc::new(BinaryArray::from_iter_values(rows.iter().map(|row| row.3))),
            ],
        )
        .unwrap();
        let mut writer = ArrowWriter::try_new(Vec::new(), schema, Some(compressed().build())).unwrap();
        writer.write(&batch).unwrap();
        store.write(name, writer.into_inner().unwrap().into()).unwrap();
    }

    #[test]
    fn the_evidence_differs_from_what_was_sent() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let day = jiff::civil::date(2026, 3, 6);
        let sent: &[u8] = b"  {\n  \"price\": 1.0\n}\n";
        keep(
            &store,
            "raw/2026-03-06/first.parquet",
            &[
                (
                    "2026-03-06T10:00:00Z",
                    "polygon",
                    "https://example.com/old?symbol=ABC",
                    b"old",
                ),
                (
                    "2026-03-06T11:00:00Z",
                    "yahoo",
                    "https://example.com/quote?symbol=ABC",
                    b"wrong",
                ),
            ],
        );
        keep(
            &store,
            "raw/2026-03-06/second.parquet",
            &[
                (
                    "2026-03-06T12:00:00Z",
                    "polygon",
                    "https://example.com/quote?symbol=ABC",
                    sent,
                ),
                ("2026-03-06T13:00:00Z", "polygon", "https://example.com/other", b"other"),
            ],
        );
        let matches = matching(&store, day, "ABC").unwrap();
        assert_eq!(matches.len(), 3);
        assert_eq!(matches.last().unwrap().body.as_ref(), sent);
        assert_ne!(matches.last().unwrap().body.as_ref(), br#"{"price":1.0}"#);

        let url = "https://example.com/quote?symbol=ABC&apiKey=private";
        for list in [false, true] {
            let error = run(&store, day, url, list).unwrap_err();
            assert_eq!(error, "no matching answer on 2026-03-06");
        }
    }

    #[test]
    fn a_list_names_the_time_source_address_and_size_of_each_match() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let day = jiff::civil::date(2026, 3, 6);
        keep(
            &store,
            "raw/2026-03-06/one.parquet",
            &[
                (
                    "2026-03-06T10:00:00Z",
                    "polygon",
                    "https://example.com/a?symbol=ABC",
                    b"four",
                ),
                (
                    "2026-03-06T11:00:00Z",
                    "yahoo",
                    "https://example.com/b?symbol=ABC",
                    b"seven!!",
                ),
            ],
        );
        let matches = matching(&store, day, "ABC").unwrap();
        let lines: Vec<serde_json::Value> = matches
            .iter()
            .map(|answer| serde_json::from_str(&listing(answer).unwrap()).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["at"], "2026-03-06T10:00:00Z");
        assert_eq!(lines[0]["source"], "polygon");
        assert_eq!(lines[0]["url"], "https://example.com/a?symbol=ABC");
        assert_eq!(lines[0]["size"], 4);
        assert_eq!(lines[1]["size"], 7);
    }
}

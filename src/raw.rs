//! Keeps every answer as the vendor sent it, with the time, before anybody reads it. If our reading was wrong, or the
//! vendor changes its past, this is the evidence, and what we knew on any day can be worked out again.

use std::sync::{Arc, Mutex};

use arrow::{
    array::{BinaryArray, RecordBatch, StringArray, TimestampMillisecondArray},
    datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit},
};
use bytes::Bytes;
use jiff::{Timestamp, civil::Date};
use parquet::arrow::ArrowWriter;
use url::Url;

use crate::{
    bar::{FileError, compressed},
    http::{Ask, Fault, Key},
    store::Store,
};

/// Answers are compressed in groups of this size, so that a long run fits in memory.
const GROUP: usize = 16 << 20;

/// The SEC keeps these for ever, each at an address of its own, and they never change.
const PERMANENT: &str = "https://www.sec.gov/Archives/edgar/data/";

struct Answer {
    at: Timestamp,
    source: &'static str,
    url: String,
    body: Bytes,
}

struct Kept {
    waiting: Vec<Answer>,
    file: ArrowWriter<Vec<u8>>,
    problem: Option<FileError>,
}

pub struct Recorder<A> {
    ask: A,
    kept: Mutex<Kept>,
}

impl<A: Ask> Ask for Recorder<A> {
    fn get(&self, source: &'static str, url: &str, key: Key) -> Result<Bytes, Fault> {
        let body = self.ask.get(source, url, key)?;
        if !url.starts_with(PERMANENT)
            && let Ok(mut kept) = self.kept.lock()
        {
            let url = match key {
                Key::InAddress => Url::parse(url).ok().and_then(|url| url.host_str().map(str::to_owned)),
                _ => Some(url.to_owned()),
            };
            kept.waiting.push(Answer {
                at: Timestamp::now(),
                source,
                url: url.unwrap_or_default(),
                body: body.clone(),
            });
            if kept.waiting.iter().map(|answer| answer.body.len()).sum::<usize>() > GROUP {
                kept.pack();
            }
        }
        Ok(body)
    }
}

impl<A> Recorder<A> {
    pub fn new(ask: A) -> Result<Self, FileError> {
        let file = ArrowWriter::try_new(Vec::new(), schema(), Some(compressed().build()))?;
        Ok(Self {
            ask,
            kept: Mutex::new(Kept {
                waiting: Vec::new(),
                file,
                problem: None,
            }),
        })
    }

    /// Also after a run that failed: that is when it is needed most.
    pub fn save(self, store: &Store, today: Date, run: &str) -> Result<(), String> {
        let mut kept = self
            .kept
            .into_inner()
            .map_err(|_| "a thread broke off while it kept an answer")?;
        kept.pack();
        if let Some(problem) = kept.problem {
            return Err(format!("can't keep the raw answers: {problem}"));
        }
        if kept.file.flushed_row_groups().is_empty() {
            return Ok(());
        }
        let file = kept
            .file
            .into_inner()
            .map_err(|e| format!("can't keep the raw answers: {e}"))?;
        store.write(&format!("raw/{today}/{run}.parquet"), file.into())
    }
}

impl Kept {
    fn pack(&mut self) {
        let answers = std::mem::take(&mut self.waiting);
        if !answers.is_empty()
            && let Err(problem) = write(&mut self.file, &answers)
        {
            self.problem = Some(problem);
        }
    }
}

fn schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new(
            "at",
            DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
            false,
        ),
        Field::new("source", DataType::Utf8, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("body", DataType::Binary, false),
    ]))
}

fn write(file: &mut ArrowWriter<Vec<u8>>, answers: &[Answer]) -> Result<(), FileError> {
    let at = answers.iter().map(|answer| answer.at.as_millisecond());
    let rows = RecordBatch::try_new(
        schema(),
        vec![
            Arc::new(TimestampMillisecondArray::from_iter_values(at).with_timezone("UTC")),
            Arc::new(StringArray::from_iter_values(
                answers.iter().map(|answer| answer.source),
            )),
            Arc::new(StringArray::from_iter_values(answers.iter().map(|answer| &answer.url))),
            Arc::new(BinaryArray::from_iter_values(answers.iter().map(|answer| &answer.body))),
        ],
    )?;
    file.write(&rows)?;
    Ok(file.flush()?)
}

#[cfg(test)]
mod tests {
    use arrow::array::AsArray;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    use serde_json::json;

    use super::*;
    use crate::fake::*;

    #[test]
    fn what_the_vendor_sent_is_gone_and_the_key_is_kept() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let answers = |_: &str| Ok(json!({"a": 1}));
        let recorder = Recorder::new(Fake(&answers)).unwrap();
        recorder
            .get("fred", "https://example.com/a", Key::Parameter("api_key", "secret"))
            .unwrap();
        recorder
            .get("a feed", "https://feed.example/secret", Key::InAddress)
            .unwrap();
        recorder.save(&store, FRIDAY, "run").unwrap();
        let file = store.read(&format!("raw/{FRIDAY}/run.parquet")).unwrap().unwrap();
        let rows = ParquetRecordBatchReaderBuilder::try_new(file)
            .unwrap()
            .build()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(rows.column(2).as_string::<i32>().value(0), "https://example.com/a");
        assert_eq!(rows.column(2).as_string::<i32>().value(1), "feed.example");
        assert_eq!(rows.column(3).as_binary::<i32>().value(0), br#"{"a":1}"#);
    }
}

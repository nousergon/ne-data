//! One symbol's prices on one day, and the file that holds a day of them.

use std::{collections::BTreeMap, sync::Arc};

use arrow::{
    array::{Array, AsArray, Date32Array, Float64Array, RecordBatch, StringArray},
    datatypes::{DataType, Date32Type, Field, Float64Type, Schema},
    error::ArrowError,
};
use bytes::Bytes;
use jiff::{Timestamp, civil::Date};
use parquet::{
    arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder},
    basic::{Compression, ZstdLevel},
    file::{metadata::KeyValue, properties::WriterProperties},
};
use serde::{Deserialize, Serialize};

const ABOUT: &str = "collector";
const NUMBERS: [&str; 6] = ["open", "high", "low", "close", "volume", "vwap"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Fred,
    Polygon,
    Yahoo,
}

impl Source {
    /// Yahoo corrects its prices after the evening. The other two publish once the day is settled.
    pub fn settled(self) -> bool {
        self != Self::Yahoo
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Fred => "fred",
            Self::Polygon => "polygon",
            Self::Yahoo => "yahoo",
        }
    }

    fn named(name: &str) -> Option<Self> {
        [Self::Fred, Self::Polygon, Self::Yahoo]
            .into_iter()
            .find(|source| source.name() == name)
    }
}

/// Prices as they were traded that day. A later split changes nothing here.
#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    pub open: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub close: f64,
    pub volume: Option<f64>,
    pub vwap: Option<f64>,
    pub source: Source,
}

pub type Bars = BTreeMap<String, Bar>;

/// What a reader needs to decide whether the day is good enough. It is inside the file, so the two can't disagree.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct About {
    pub run: String,
    pub written_at: Timestamp,
    /// Wanted, but no source had it.
    pub missing: Vec<String>,
    /// A source named a price too far from the one we hold, so ours was kept.
    pub disputed: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DayFile {
    pub day: Date,
    pub bars: Bars,
    pub about: About,
}

#[derive(Debug, thiserror::Error)]
pub enum FileError {
    #[error("{0}")]
    Arrow(#[from] ArrowError),
    #[error("{0}")]
    Parquet(#[from] parquet::errors::ParquetError),
    #[error("{0}")]
    About(#[from] serde_json::Error),
    #[error("the file has no usable {0}")]
    Column(&'static str),
}

fn days_since_1970(day: Date) -> i32 {
    day.duration_since(jiff::civil::date(1970, 1, 1))
        .as_hours()
        .div_euclid(24) as i32
}

impl DayFile {
    pub fn to_parquet(&self) -> Result<Bytes, FileError> {
        let number = |pick: fn(&Bar) -> Option<f64>| -> Arc<dyn Array> {
            Arc::new(self.bars.values().map(pick).collect::<Float64Array>())
        };
        let picks: [fn(&Bar) -> Option<f64>; 6] = [
            |b| b.open,
            |b| b.high,
            |b| b.low,
            |b| Some(b.close),
            |b| b.volume,
            |b| b.vwap,
        ];
        let mut fields = vec![
            Field::new("day", DataType::Date32, false),
            Field::new("symbol", DataType::Utf8, false),
        ];
        fields.extend(NUMBERS.map(|name| Field::new(name, DataType::Float64, name != "close")));
        fields.push(Field::new("source", DataType::Utf8, false));
        let mut columns: Vec<Arc<dyn Array>> = vec![
            Arc::new(Date32Array::from(vec![days_since_1970(self.day); self.bars.len()])),
            Arc::new(StringArray::from_iter_values(self.bars.keys())),
        ];
        columns.extend(picks.map(number));
        columns.push(Arc::new(StringArray::from_iter_values(
            self.bars.values().map(|b| b.source.name()),
        )));

        let schema = Arc::new(Schema::new(fields));
        let properties = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::default()))
            .set_key_value_metadata(Some(vec![KeyValue::new(
                ABOUT.into(),
                serde_json::to_string(&self.about)?,
            )]))
            .build();
        let mut writer = ArrowWriter::try_new(Vec::new(), schema.clone(), Some(properties))?;
        writer.write(&RecordBatch::try_new(schema, columns)?)?;
        Ok(writer.into_inner()?.into())
    }

    pub fn from_parquet(day: Date, file: Bytes) -> Result<Self, FileError> {
        let reader = ParquetRecordBatchReaderBuilder::try_new(file)?;
        let about = reader
            .metadata()
            .file_metadata()
            .key_value_metadata()
            .and_then(|all| all.iter().find(|entry| entry.key == ABOUT)?.value.clone())
            .ok_or(FileError::Column("description"))?;
        let about = serde_json::from_str(&about)?;
        let mut bars = Bars::new();
        for batch in reader.build()? {
            let batch = batch?;
            let days = batch
                .column_by_name("day")
                .and_then(|c| c.as_primitive_opt::<Date32Type>());
            let days = days.ok_or(FileError::Column("day"))?;
            if days.iter().any(|held| held != Some(days_since_1970(day))) {
                return Err(FileError::Column("day"));
            }
            let text = |name| {
                let column = batch.column_by_name(name).and_then(|c| c.as_string_opt::<i32>());
                column.ok_or(FileError::Column(name))
            };
            let mut numbers = Vec::new();
            for name in NUMBERS {
                let column = batch
                    .column_by_name(name)
                    .and_then(|c| c.as_primitive_opt::<Float64Type>());
                numbers.push(column.ok_or(FileError::Column(name))?);
            }
            let (symbols, sources) = (text("symbol")?, text("source")?);
            for row in 0..batch.num_rows() {
                let number = |column: usize| numbers[column].is_valid(row).then(|| numbers[column].value(row));
                let bar = Bar {
                    open: number(0),
                    high: number(1),
                    low: number(2),
                    close: number(3).ok_or(FileError::Column("close"))?,
                    volume: number(4),
                    vwap: number(5),
                    source: Source::named(sources.value(row)).ok_or(FileError::Column("source"))?,
                };
                bars.insert(symbols.value(row).to_owned(), bar);
            }
        }
        Ok(Self { day, bars, about })
    }
}

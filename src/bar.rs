//! One symbol's prices on one day, and the file that holds many of them.

use std::{collections::BTreeMap, sync::Arc};

use arrow::{
    array::{Array, AsArray, Date32Array, Float64Array, RecordBatch, StringArray},
    datatypes::{DataType, Date32Type, Field, Float64Type, Schema},
    error::ArrowError,
};
use bytes::Bytes;
use jiff::{Timestamp, ToSpan, civil::Date};
use parquet::{
    arrow::{
        ArrowWriter,
        arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder},
    },
    basic::{Compression, ZstdLevel},
    file::{
        metadata::KeyValue,
        properties::{WriterProperties, WriterPropertiesBuilder},
    },
};
use serde::{Deserialize, Serialize};

use crate::{splits::Split, store::Store};

const ABOUT: &str = "collector";
const NUMBERS: [&str; 7] = ["open", "high", "low", "close", "volume", "vwap", "dividend"];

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

    pub fn named(name: &str) -> Option<Self> {
        [Self::Fred, Self::Polygon, Self::Yahoo]
            .into_iter()
            .find(|source| source.name() == name)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    pub open: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub close: f64,
    pub volume: Option<f64>,
    pub vwap: Option<f64>,
    /// Paid on each share, and no longer to those who buy from this day on. A daily file lacks it.
    pub dividend: Option<f64>,
    pub source: Source,
}

impl Bar {
    /// `price` and `shares` are how many times as much one share was worth, and how many times fewer there were.
    pub fn in_other_shares(&self, price: f64, shares: f64) -> Self {
        Self {
            open: self.open.map(|n| n * price),
            high: self.high.map(|n| n * price),
            low: self.low.map(|n| n * price),
            close: self.close * price,
            volume: self.volume.map(|n| n / shares),
            vwap: self.vwap.map(|n| n * price),
            dividend: self.dividend.map(|n| n * price),
            source: self.source,
        }
    }
}

/// A vendor writes 0 where it has no price, as for a money market fund, which has only a value at the end of the day. Below
/// 0 is a rate.
pub fn paid(price: Option<f64>) -> Option<f64> {
    price.filter(|price| *price != 0.0)
}

pub type Bars = BTreeMap<String, Bar>;

/// What a reader needs to decide whether the day is good enough. It is inside the file, so the two can't disagree.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct About {
    pub run: String,
    pub written_at: Timestamp,
    /// Wanted, but no source had it.
    pub missing: Vec<String>,
    /// Two sources, or two answers of one, were more than 5% apart.
    pub disputed: Vec<String>,
    /// Those of which a settled price was replaced by another settled one, and when.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub corrected: BTreeMap<String, Date>,
    /// Every source answered. So what is missing isn't there, and wasn't only late.
    #[serde(default)]
    pub answered: bool,
    /// Polygon's list of that day's prices came.
    #[serde(default)]
    pub listed: bool,
    /// Only a history has this and the next one. The day on which its prices meet those that we collected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined: Option<Date>,
    /// The splits that Yahoo named.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub yahoo_splits: BTreeMap<Date, Split>,
}

pub type Rows = BTreeMap<(Date, String), Bar>;

#[derive(Clone, Debug, PartialEq)]
pub struct PriceFile {
    pub rows: Rows,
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

const FIRST: Date = jiff::civil::date(1970, 1, 1);

pub fn day_number(day: Date) -> i32 {
    (day.duration_since(FIRST).as_hours() / 24) as i32
}

pub fn compressed() -> WriterPropertiesBuilder {
    WriterProperties::builder().set_compression(Compression::ZSTD(ZstdLevel::default()))
}

/// A file that says what it is in the metadata entry `collector`.
pub fn parquet(rows: &RecordBatch, about: &str) -> Result<Bytes, FileError> {
    let properties = compressed()
        .set_key_value_metadata(Some(vec![KeyValue::new(ABOUT.into(), about.to_owned())]))
        .build();
    let mut writer = ArrowWriter::try_new(Vec::new(), rows.schema(), Some(properties))?;
    writer.write(rows)?;
    Ok(writer.into_inner()?.into())
}

/// What it says it is, and its rows.
pub fn open(file: Bytes) -> Result<(String, ParquetRecordBatchReader), FileError> {
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)?;
    let entries = reader.metadata().file_metadata().key_value_metadata();
    let about = entries.and_then(|all| all.iter().find(|entry| entry.key == ABOUT)?.value.clone());
    Ok((about.ok_or(FileError::Column("description"))?, reader.build()?))
}

/// The number of a day since 1970, as a day.
pub fn numbered_day(number: i32) -> Option<Date> {
    FIRST.checked_add(number.days()).ok()
}

impl PriceFile {
    pub fn to_parquet(&self) -> Result<Bytes, FileError> {
        let number = |pick: fn(&Bar) -> Option<f64>| -> Arc<dyn Array> {
            Arc::new(self.rows.values().map(pick).collect::<Float64Array>())
        };
        let picks: [fn(&Bar) -> Option<f64>; 7] = [
            |b| b.open,
            |b| b.high,
            |b| b.low,
            |b| Some(b.close),
            |b| b.volume,
            |b| b.vwap,
            |b| b.dividend,
        ];
        let mut fields = vec![
            Field::new("day", DataType::Date32, false),
            Field::new("symbol", DataType::Utf8, false),
        ];
        fields.extend(NUMBERS.map(|name| Field::new(name, DataType::Float64, name != "close")));
        fields.push(Field::new("source", DataType::Utf8, false));
        let mut columns: Vec<Arc<dyn Array>> = vec![
            Arc::new(Date32Array::from_iter_values(
                self.rows.keys().map(|key| day_number(key.0)),
            )),
            Arc::new(StringArray::from_iter_values(self.rows.keys().map(|key| &key.1))),
        ];
        columns.extend(picks.map(number));
        columns.push(Arc::new(StringArray::from_iter_values(
            self.rows.values().map(|b| b.source.name()),
        )));

        let schema = Arc::new(Schema::new(fields));
        parquet(
            &RecordBatch::try_new(schema, columns)?,
            &serde_json::to_string(&self.about)?,
        )
    }

    pub fn read(store: &Store, name: &str) -> Result<Option<Self>, String> {
        let Some(file) = store.read(name)? else { return Ok(None) };
        Self::from_parquet(file)
            .map(Some)
            .map_err(|e| format!("can't read {name}: {e}"))
    }

    pub fn from_parquet(file: Bytes) -> Result<Self, FileError> {
        let (about, batches) = open(file)?;
        let about = serde_json::from_str(&about)?;
        let mut rows = Rows::new();
        for batch in batches {
            let batch = batch?;
            let days = batch
                .column_by_name("day")
                .and_then(|c| c.as_primitive_opt::<Date32Type>());
            let days = days.ok_or(FileError::Column("day"))?;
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
                    open: paid(number(0)),
                    high: paid(number(1)),
                    low: paid(number(2)),
                    close: number(3).ok_or(FileError::Column("close"))?,
                    volume: number(4),
                    vwap: paid(number(5)),
                    dividend: number(6),
                    source: Source::named(sources.value(row)).ok_or(FileError::Column("source"))?,
                };
                let day = numbered_day(days.value(row)).ok_or(FileError::Column("day"))?;
                rows.insert((day, symbols.value(row).to_owned()), bar);
            }
        }
        Ok(Self { rows, about })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_that_a_vendor_lacks_is_0_or_a_rate_below_0_is_lost() {
        let bar = |none| Bar {
            open: none,
            high: none,
            low: none,
            close: 1.0,
            volume: Some(0.0),
            vwap: none,
            dividend: None,
            source: Source::Yahoo,
        };
        let day = jiff::civil::date(2026, 3, 6);
        let file = |none| PriceFile {
            rows: [((day, "FUND".to_owned()), bar(none))].into(),
            about: About::default(),
        };
        // Older files have it.
        let rate = file(Some(-0.1));
        assert_eq!(PriceFile::from_parquet(rate.to_parquet().unwrap()).unwrap(), rate);
        let read = PriceFile::from_parquet(file(Some(0.0)).to_parquet().unwrap()).unwrap();
        assert_eq!(read, file(None));

        let mut answer = crate::fake::yahoo_answer(&[(day, 1.0)], serde_json::json!({}));
        for name in ["open", "high", "low"] {
            answer["chart"]["result"][0]["indicators"]["quote"][0][name] = serde_json::json!([0.0]);
        }
        let answers = move |_: &str| Ok(answer.clone());
        let found = crate::sources::yahoo::bars(&crate::fake::Fake(&answers), "FUND", day, day).unwrap();
        let found = &found.bars[&day];
        assert_eq!(
            (found.open, found.high, found.low, found.close),
            (None, None, None, 1.0)
        );

        let row = serde_json::json!({"T": "FUND", "o": 0.0, "h": 0.0, "l": 0.0, "c": 1.0, "v": 0.0, "vw": 0.0});
        let answers = move |_: &str| Ok(serde_json::json!({"results": [row.clone()]}));
        let found = crate::sources::polygon::day(&crate::fake::Fake(&answers), "", day).unwrap();
        let polygons = Bar {
            source: Source::Polygon,
            ..bar(None)
        };
        assert_eq!(found["FUND"], polygons);
    }

    #[test]
    fn a_split_changes_only_the_close() {
        let bar = Bar {
            open: Some(4.0),
            high: Some(8.0),
            low: Some(2.0),
            close: 12.0,
            volume: Some(16.0),
            vwap: Some(6.0),
            dividend: Some(0.8),
            source: Source::Polygon,
        };
        assert_eq!(
            bar.in_other_shares(0.25, 0.25),
            Bar {
                open: Some(1.0),
                high: Some(2.0),
                low: Some(0.5),
                close: 3.0,
                volume: Some(64.0),
                vwap: Some(1.5),
                dividend: Some(0.2),
                source: Source::Polygon,
            }
        );

        let empty = Bar {
            open: None,
            high: None,
            low: None,
            close: 12.0,
            volume: None,
            vwap: None,
            dividend: None,
            source: Source::Fred,
        };
        assert_eq!(
            empty.in_other_shares(0.25, 0.25),
            Bar {
                open: None,
                high: None,
                low: None,
                close: 3.0,
                volume: None,
                vwap: None,
                dividend: None,
                source: Source::Fred,
            }
        );
    }
}

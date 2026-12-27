//! The file with every number that a company filed. Each row has two times: when the SEC took the filing in, and when
//! we first saw the number. So a reader can ask what was known at any moment, and nothing is ever corrected in place.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::Arc,
};

use arrow::{
    array::{
        Array, ArrayRef, AsArray, Date32Array, Float64Array, Int32Array, RecordBatch, StringArray,
        TimestampMillisecondArray,
    },
    datatypes::{DataType, Date32Type, Field, Float64Type, Int32Type, Schema, TimeUnit, TimestampMillisecondType},
};
use bytes::Bytes;
use jiff::{Timestamp, civil::Date};

use crate::{
    bar::{FileError, day_number, numbered_day, open, parquet},
    sources::sec::{Fact, Receipt},
};

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub fact: Fact,
    /// `None` if the SEC doesn't say. Then only the day on which it was filed is known.
    pub accepted: Option<Timestamp>,
    pub seen: Timestamp,
}

type Key = (String, String, Date, Option<Date>, String, u64);

/// The same number of the same filing. If the SEC changes what a filing says, that is a new row.
fn key(fact: &Fact) -> Key {
    let Fact {
        concept,
        unit,
        start,
        end,
        value,
        accession,
        ..
    } = fact;
    (
        concept.clone(),
        unit.clone(),
        *end,
        *start,
        accession.clone(),
        value.to_bits(),
    )
}

#[derive(Default)]
pub struct Facts(BTreeMap<Key, Row>);

impl Facts {
    /// Adds what we didn't have, and says how many that were. A number that the SEC no longer lists stays, and so does
    /// the time at which we saw it.
    pub fn add(&mut self, facts: Vec<Fact>, receipts: &BTreeMap<String, Receipt>, now: Timestamp) -> usize {
        let mut new = 0;
        for fact in facts {
            let accepted = receipts.get(&fact.accession).map(|receipt| receipt.accepted);
            match self.0.entry(key(&fact)) {
                Entry::Vacant(place) => {
                    place.insert(Row {
                        fact,
                        accepted,
                        seen: now,
                    });
                    new += 1;
                }
                // The SEC hadn't said it yet.
                Entry::Occupied(mut held) if held.get().accepted.is_none() && accepted.is_some() => {
                    held.get_mut().accepted = accepted;
                    new += 1;
                }
                Entry::Occupied(_) => {}
            }
        }
        new
    }

    /// The filings that we have numbers of.
    pub fn accessions(&self) -> BTreeSet<&str> {
        self.0.values().map(|row| row.fact.accession.as_str()).collect()
    }

    /// The day and the form of the newest filing among those that count.
    pub fn newest(&self, counts: fn(&str) -> bool) -> Option<(Date, String)> {
        let filings = self.0.values().filter(|row| counts(&row.fact.form));
        let newest = filings.map(|row| (row.fact.filed, &row.fact.form)).max()?;
        Some((newest.0, newest.1.clone()))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn to_parquet(&self, about: &str) -> Result<Bytes, FileError> {
        let rows = || self.0.values();
        let text = |pick: fn(&Row) -> Option<&str>| -> ArrayRef { Arc::new(rows().map(pick).collect::<StringArray>()) };
        let day = |pick: fn(&Row) -> Option<Date>| -> ArrayRef {
            Arc::new(rows().map(|row| pick(row).map(day_number)).collect::<Date32Array>())
        };
        let time = |pick: fn(&Row) -> Option<Timestamp>| -> ArrayRef {
            let times = rows().map(|row| pick(row).map(Timestamp::as_millisecond));
            Arc::new(times.collect::<TimestampMillisecondArray>().with_timezone("UTC"))
        };
        let columns: [(&str, bool, ArrayRef); 12] = [
            ("concept", false, text(|row| Some(&row.fact.concept))),
            ("unit", false, text(|row| Some(&row.fact.unit))),
            ("start", true, day(|row| row.fact.start)),
            ("end", false, day(|row| Some(row.fact.end))),
            (
                "value",
                false,
                Arc::new(rows().map(|row| Some(row.fact.value)).collect::<Float64Array>()),
            ),
            ("accession", false, text(|row| Some(&row.fact.accession))),
            ("form", false, text(|row| Some(&row.fact.form))),
            (
                "year",
                true,
                Arc::new(rows().map(|row| row.fact.year).collect::<Int32Array>()),
            ),
            ("period", true, text(|row| row.fact.period.as_deref())),
            ("filed", false, day(|row| Some(row.fact.filed))),
            ("accepted", true, time(|row| row.accepted)),
            ("seen", false, time(|row| Some(row.seen))),
        ];
        let field =
            |(name, empty, column): &(&str, bool, ArrayRef)| Field::new(*name, column.data_type().clone(), *empty);
        let schema = Arc::new(Schema::new(columns.iter().map(field).collect::<Vec<_>>()));
        let columns = columns.into_iter().map(|(_, _, column)| column).collect();
        parquet(&RecordBatch::try_new(schema, columns)?, about)
    }

    pub fn from_parquet(file: Bytes) -> Result<Self, FileError> {
        let mut facts = Self::default();
        for batch in open(file)?.1 {
            let batch = batch?;
            let column = |name, kind: DataType| {
                let column = batch.column_by_name(name).filter(|column| *column.data_type() == kind);
                column.ok_or(FileError::Column(name))
            };
            let text = |name| Ok::<_, FileError>(column(name, DataType::Utf8)?.as_string::<i32>());
            let day = |name| Ok::<_, FileError>(column(name, DataType::Date32)?.as_primitive::<Date32Type>());
            let clock = DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into()));
            let time =
                |name| Ok::<_, FileError>(column(name, clock.clone())?.as_primitive::<TimestampMillisecondType>());
            let (concept, unit, accession, form) = (text("concept")?, text("unit")?, text("accession")?, text("form")?);
            let (start, end, filed, period) = (day("start")?, day("end")?, day("filed")?, text("period")?);
            let value = column("value", DataType::Float64)?.as_primitive::<Float64Type>();
            let year = column("year", DataType::Int32)?.as_primitive::<Int32Type>();
            let (accepted, seen) = (time("accepted")?, time("seen")?);
            for row in 0..batch.num_rows() {
                let date = |days: &Date32Array| days.is_valid(row).then(|| numbered_day(days.value(row))).flatten();
                let moment = |times: &TimestampMillisecondArray| {
                    let there = times.is_valid(row);
                    there
                        .then(|| Timestamp::from_millisecond(times.value(row)).ok())
                        .flatten()
                };
                let fact = Fact {
                    concept: concept.value(row).into(),
                    unit: unit.value(row).into(),
                    start: date(start),
                    end: date(end).ok_or(FileError::Column("end"))?,
                    value: value.value(row),
                    accession: accession.value(row).into(),
                    form: form.value(row).into(),
                    year: year.is_valid(row).then(|| year.value(row)),
                    period: period.is_valid(row).then(|| period.value(row).into()),
                    filed: date(filed).ok_or(FileError::Column("filed"))?,
                };
                let row = Row {
                    accepted: moment(accepted),
                    seen: moment(seen).ok_or(FileError::Column("seen"))?,
                    fact,
                };
                facts.0.insert(key(&row.fact), row);
            }
        }
        Ok(facts)
    }

    #[cfg(test)]
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.0.values()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::*;

    fn fact(accession: &str, form: &str, value: f64) -> Fact {
        Fact {
            concept: "us-gaap:Assets".into(),
            unit: "USD".into(),
            start: None,
            end: WEDNESDAY,
            value,
            accession: accession.into(),
            form: form.into(),
            year: Some(2026),
            period: Some("Q1".into()),
            filed: THURSDAY,
        }
    }

    fn receipt(form: &str, accepted: Timestamp) -> Receipt {
        Receipt {
            form: form.into(),
            filed: THURSDAY,
            accepted,
            has_facts: true,
            file: None,
        }
    }

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    #[test]
    fn a_fact_seen_twice_is_counted_twice() {
        let first = at("2026-03-04T12:00:00Z");
        let later = at("2026-03-05T12:00:00Z");
        let accepted = at("2026-03-05T13:00:00Z");
        let receipts = BTreeMap::from([("a".to_owned(), receipt("10-K", accepted))]);
        let mut facts = Facts::default();
        assert_eq!(facts.add(vec![fact("a", "10-K", 5.0)], &receipts, first), 1);
        assert_eq!(facts.add(vec![fact("a", "10-K", 5.0)], &receipts, later), 0);
        assert_eq!(facts.len(), 1);
        let row = facts.rows().next().unwrap();
        assert_eq!((row.accepted, row.seen), (Some(accepted), first));
    }

    #[test]
    fn a_time_of_acceptance_that_comes_later_is_lost() {
        let first = at("2026-03-04T12:00:00Z");
        let second = at("2026-03-05T12:00:00Z");
        let accepted = at("2026-03-05T13:00:00Z");
        let mut facts = Facts::default();
        assert_eq!(facts.add(vec![fact("a", "10-K", 5.0)], &BTreeMap::new(), first), 1);
        let receipts = BTreeMap::from([("a".to_owned(), receipt("10-K", accepted))]);
        assert_eq!(facts.add(vec![fact("a", "10-K", 5.0)], &receipts, second), 1);
        let row = facts.rows().next().unwrap();
        assert_eq!((row.accepted, row.seen), (Some(accepted), first));
    }

    #[test]
    fn a_correction_replaces_the_number_it_corrects() {
        let first = at("2026-03-04T12:00:00Z");
        let later = at("2026-03-05T12:00:00Z");
        let mut corrected = fact("b", "10-K/A", 6.0);
        corrected.filed = FRIDAY;
        let mut facts = Facts::default();
        assert_eq!(facts.add(vec![fact("a", "10-K", 5.0)], &BTreeMap::new(), first), 1);
        assert_eq!(facts.add(vec![corrected], &BTreeMap::new(), later), 1);
        let rows: Vec<_> = facts
            .rows()
            .map(|row| (row.fact.accession.as_str(), row.fact.value))
            .collect();
        assert_eq!(rows, [("a", 5.0), ("b", 6.0)]);
    }

    #[test]
    fn a_form_that_does_not_count_becomes_newest() {
        let mut counted = fact("a", "10-K", 5.0);
        counted.filed = WEDNESDAY;
        let mut newest = fact("b", "10-Q", 6.0);
        newest.filed = THURSDAY;
        let mut ignored = fact("c", "8-K", 7.0);
        ignored.filed = FRIDAY;
        let mut facts = Facts::default();
        facts.add(
            vec![counted, newest, ignored],
            &BTreeMap::new(),
            at("2026-03-09T12:00:00Z"),
        );
        fn counts(form: &str) -> bool {
            ["10-K", "10-Q"].contains(&form)
        }
        assert_eq!(facts.newest(counts), Some((THURSDAY, "10-Q".to_owned())));
    }

    #[test]
    fn a_filing_with_many_numbers_is_named_many_times() {
        let mut other = fact("a", "10-K", 7.0);
        other.concept = "us-gaap:Cash".into();
        let mut facts = Facts::default();
        assert_eq!(
            facts.add(
                vec![fact("a", "10-K", 5.0), other, fact("b", "10-K", 9.0)],
                &BTreeMap::new(),
                at("2026-03-04T12:00:00Z"),
            ),
            3
        );
        let names: Vec<_> = facts.accessions().into_iter().collect();
        assert_eq!(names, ["a", "b"]);
    }

    #[test]
    fn a_file_read_again_loses_its_rows() {
        let now = at("2026-03-04T12:00:00Z");
        let accepted = at("2026-03-05T13:00:00Z");
        let receipts = BTreeMap::from([("a".to_owned(), receipt("10-K", accepted))]);
        let mut with_start = fact("a", "10-K", 5.0);
        with_start.start = Some(WEDNESDAY);
        let mut facts = Facts::default();
        assert_eq!(facts.add(vec![with_start, fact("b", "10-K", 6.0)], &receipts, now), 2);
        let before: Vec<_> = facts.rows().cloned().collect();
        let file = facts.to_parquet("test").unwrap();
        let read = Facts::from_parquet(file).unwrap();
        let after: Vec<_> = read.rows().cloned().collect();
        assert_eq!(after, before);
    }
}

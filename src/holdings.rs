//! The job that keeps what big holders report to the SEC: one file for each day of filings, with all holders and all
//! papers. So a stock that joins our list has its past at once.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use arrow::{
    array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray, TimestampMillisecondArray, UInt64Array},
    datatypes::{Field, Schema},
};
use bytes::Bytes;
use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    bar::{FileError, day_number, open, parquet},
    http::{Ask, at_once},
    sources::{
        sec::{Filing, Sec},
        thirteen_f::{Held, Paper, Report},
    },
    store::Store,
};

const FOLDER: &str = "holdings";
/// The run fails if a larger share of a day's reports couldn't be had.
const TOLERATED: f64 = 0.05;

pub struct Holdings<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub contact: String,
    pub now: Timestamp,
    pub today: Date,
    pub run: &'a str,
}

/// It is inside the file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct About {
    pub run: String,
    pub written_at: Timestamp,
    pub reports: usize,
    /// Reports that were on the SEC's list, and that we couldn't get or read. The next run tries again.
    pub missing: BTreeSet<String>,
}

pub type Reports = Vec<(Filing, Report)>;

impl Holdings<'_> {
    pub fn collect(&self, days: i64) -> Result<(), String> {
        let sec = Sec::new(self.ask, &self.contact);
        let lists = sec
            .lists(self.today.saturating_sub(days.days()), self.today)
            .map_err(|fault| format!("the lists of filings: {fault}"))?;
        let whole = self.whole_days()?;
        let mut problems = Vec::new();
        for (day, list) in lists.iter().filter(|(day, _)| !whole.contains(*day)) {
            if let Err(problem) = self.day(&sec, *day, list) {
                warn!(%day, problem, "a day of reports isn't whole");
                problems.push(format!("{day}: {problem}"));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    fn whole_days(&self) -> Result<BTreeSet<Date>, String> {
        let mut whole = BTreeSet::new();
        for (day, about) in abouts(self.store, self.today.saturating_sub(30.days()))? {
            if about.is_none_or(|about| about.missing.is_empty()) {
                whole.insert(day);
            }
        }
        Ok(whole)
    }

    fn day(&self, sec: &Sec, day: Date, list: &str) -> Result<(), String> {
        let filings = sec.filings(list).map_err(|fault| fault.to_string())?;
        // A report of several holders together is on the list once for each.
        let filings = filings
            .into_iter()
            .filter(|filing| ["13F-HR", "13F-HR/A"].contains(&&*filing.form));
        let filings: BTreeMap<String, Filing> = filings.map(|filing| (filing.accession.clone(), filing)).collect();
        let filings: Vec<Filing> = filings.into_values().collect();
        let mut missing = BTreeSet::new();
        let mut reports = Reports::new();
        for (filing, answer) in at_once(&filings, |filing| (filing.clone(), sec.report(filing))) {
            match answer {
                Ok(report) => reports.push((filing, report)),
                Err(fault) => {
                    warn!(filing.accession, %fault, "no report");
                    missing.insert(filing.accession);
                }
            }
        }
        reports.sort_by(|a, b| a.0.accession.cmp(&b.0.accession));
        let about = About {
            run: self.run.into(),
            written_at: self.now,
            reports: reports.len(),
            missing,
        };
        let name = format!("{FOLDER}/{day}.parquet");
        let file = to_parquet(&reports, &about).map_err(|e| format!("can't make {name}: {e}"))?;
        // It was there if some of its reports were missing.
        self.store.read(&name)?;
        self.store.write(&name, file)?;
        info!(%day, reports = about.reports, missing = about.missing.len(), "holdings");
        if about.missing.len() as f64 > filings.len() as f64 * TOLERATED {
            return Err(format!(
                "{} of {} reports are missing",
                about.missing.len(),
                filings.len()
            ));
        }
        Ok(())
    }
}

/// What the files say about themselves. Those from before `since` aren't opened.
pub fn abouts(store: &Store, since: Date) -> Result<BTreeMap<Date, Option<About>>, String> {
    let mut abouts = BTreeMap::new();
    for file in store.list(FOLDER)? {
        let Some(day) = file.strip_suffix(".parquet").and_then(|day| day.parse().ok()) else {
            continue;
        };
        let mut about = None;
        if day >= since
            && let Some(bytes) = store.read(&format!("{FOLDER}/{file}"))?
        {
            let text = open(bytes).map_err(|e| format!("can't read {FOLDER}/{file}: {e}"))?.0;
            about = Some(serde_json::from_str(&text).map_err(|e| format!("can't read {FOLDER}/{file}: {e}"))?);
        }
        abouts.insert(day, about);
    }
    Ok(abouts)
}

pub fn to_parquet(reports: &Reports, about: &About) -> Result<Bytes, FileError> {
    let rows: Vec<(&Filing, &Report, &Paper, &Held)> = reports
        .iter()
        .flat_map(|(filing, report)| {
            report
                .held
                .iter()
                .map(move |(paper, held)| (filing, report, paper, held))
        })
        .collect();
    let accepted = rows.iter().map(|row| row.1.accepted.as_millisecond());
    let columns: [(&str, bool, ArrayRef); 12] = [
        (
            "holder",
            false,
            Arc::new(UInt64Array::from_iter_values(rows.iter().map(|row| row.0.company))),
        ),
        (
            "accession",
            false,
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| &row.0.accession))),
        ),
        (
            "form",
            false,
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| &row.0.form))),
        ),
        (
            "amendment",
            true,
            Arc::new(
                rows.iter()
                    .map(|row| row.1.amendment.as_deref())
                    .collect::<StringArray>(),
            ),
        ),
        (
            "period",
            false,
            Arc::new(Date32Array::from_iter_values(
                rows.iter().map(|row| day_number(row.1.period)),
            )),
        ),
        (
            "filed",
            false,
            Arc::new(Date32Array::from_iter_values(
                rows.iter().map(|row| day_number(row.1.filed)),
            )),
        ),
        (
            "accepted",
            false,
            Arc::new(TimestampMillisecondArray::from_iter_values(accepted).with_timezone("UTC")),
        ),
        (
            "cusip",
            false,
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| &row.2.cusip))),
        ),
        (
            "kind",
            false,
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| &row.2.kind))),
        ),
        (
            "option",
            true,
            Arc::new(rows.iter().map(|row| row.2.option.as_deref()).collect::<StringArray>()),
        ),
        (
            "amount",
            false,
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|row| row.3.amount))),
        ),
        (
            "value",
            false,
            Arc::new(Float64Array::from_iter_values(rows.iter().map(|row| row.3.value))),
        ),
    ];
    let field = |(name, empty, column): &(&str, bool, ArrayRef)| Field::new(*name, column.data_type().clone(), *empty);
    let schema = Arc::new(Schema::new(columns.iter().map(field).collect::<Vec<_>>()));
    let columns = columns.into_iter().map(|(_, _, column)| column).collect();
    parquet(&RecordBatch::try_new(schema, columns)?, &serde_json::to_string(about)?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{fake::*, http::Fault};

    #[test]
    fn a_report_that_failed_once_is_missing_for_ever() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let report = "<ACCEPTANCE-DATETIME>20260305120000\nFILED AS OF DATE: 20260305\n<XML><edgarSubmission><formData>\
            <coverPage><reportCalendarOrQuarter>12-31-2025</reportCalendarOrQuarter></coverPage></formData>\
            </edgarSubmission></XML><XML><informationTable><infoTable><cusip>1</cusip><value>1</value><shrsOrPrnAmt>\
            <sshPrnamt>1</sshPrnamt><sshPrnamtType>SH</sshPrnamtType></shrsOrPrnAmt></infoTable></informationTable></XML>";
        let run = |works: bool| {
            let answers = move |url: &str| match url {
                _ if url.ends_with("index.json") => {
                    Ok(json!({"directory": {"item": [{"name": "master.20260305.idx"}]}}))
                }
                _ if url.ends_with(".idx") => Ok(json!(
                    "\n7|A|13F-HR|x|a/one.txt\n8|B|13F-HR|x|a/one.txt\n9|C|4|x|a/no.txt\n"
                )),
                _ if works => Ok(json!(report)),
                _ => Err(Fault::Failed("test", "is down".into())),
            };
            let job = Holdings {
                ask: &Fake(&answers),
                store: &store,
                contact: String::new(),
                now: Timestamp::UNIX_EPOCH,
                today: FRIDAY,
                run: "test",
            };
            let result = job.collect(30);
            let about = abouts(&store, THURSDAY).unwrap().remove(&THURSDAY).unwrap().unwrap();
            (result.is_ok(), about.reports, about.missing.len())
        };
        assert_eq!(run(false), (false, 0, 1));
        assert_eq!(run(true), (true, 1, 0));
        // It is whole now, so the source isn't asked again.
        assert_eq!(run(false), (true, 1, 0));
    }
}

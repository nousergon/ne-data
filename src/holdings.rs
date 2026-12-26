//! The job that keeps what big holders report to the SEC: one file for each day of filings, with all holders and all
//! papers. So a stock that joins our list has its past at once.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use arrow::{
    array::{
        ArrayRef, AsArray, Date32Array, Float64Array, ListBuilder, RecordBatch, RecordBatchReader, StringArray,
        TimestampMillisecondArray, UInt64Builder,
    },
    compute::concat_batches,
    datatypes::{Field, Schema},
};
use bytes::Bytes;
use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    bar::{FileError, day_number, open, parquet},
    http::{Ask, Fault, at_once},
    sources::{
        sec::{Company, Filing, Sec},
        thirteen_f::{Held, Paper, Report},
    },
    store::Store,
};

const FILE: &str = "holdings.json";
const FOLDER: &str = "holdings";
/// The run fails if a larger share of a day's reports couldn't be had.
const TOLERATED: f64 = 0.05;
/// So many days after a report was on the list, its holder's own list has to have it, or it was taken back.
const TAKEN_BACK: i64 = 4;

pub struct Holdings<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub contact: String,
    pub now: Timestamp,
    pub today: Date,
    pub run: &'a str,
}

/// Which days we have. Every run fetches those that are missing since the first.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    run: String,
    pub written_at: Timestamp,
    pub days: BTreeMap<Date, Day>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Day {
    pub reports: usize,
    /// Reports that are on the SEC's list, and that we couldn't get or read. Every run tries them again.
    pub missing: BTreeSet<String>,
    /// The day's list couldn't be had, or its file couldn't be written. Every run tries it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
    /// Reports that the SEC took back.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub taken_back: BTreeSet<String>,
}

/// It is inside the file.
#[derive(Serialize)]
struct About<'a> {
    run: &'a str,
    written_at: Timestamp,
}

/// One filing, all its holders, and what is in it.
struct Received {
    filing: Filing,
    holders: BTreeSet<Company>,
    report: Report,
}

pub fn progress(store: &Store) -> Result<Progress, String> {
    match store.read(FILE)? {
        Some(file) => serde_json::from_slice(&file).map_err(|e| format!("can't read {FILE}: {e}")),
        None => Ok(Progress::default()),
    }
}

impl Holdings<'_> {
    pub fn collect(&self, days: i64) -> Result<(), String> {
        let sec = Sec::new(self.ask, &self.contact);
        let mut progress = progress(self.store)?;
        let asked = self.today.saturating_sub(days.days());
        let since = progress.days.keys().next().map_or(asked, |first| asked.min(*first));
        let lists = sec
            .lists(since, self.today)
            .map_err(|fault| format!("the lists of filings: {fault}"))?;
        let mut problems = Vec::new();
        for (day, list) in lists {
            let whole = |day: &Day| day.missing.is_empty() && !day.failed;
            if progress.days.get(&day).is_some_and(whole) {
                continue;
            }
            let state = progress.days.entry(day).or_default();
            // A report may be in the day's file and not in here. The next run sees that.
            let result = self.day(&sec, day, &list, state);
            state.failed = result.is_err();
            progress.run = self.run.into();
            progress.written_at = self.now;
            let file = serde_json::to_vec(&progress).map_err(|e| e.to_string())?;
            self.store.write(FILE, file.into())?;
            if let Err(problem) = result {
                problems.push(format!("{day}: {problem}"));
                continue;
            }
            let Some(state) = progress.days.get(&day) else { continue };
            let all = state.reports + state.missing.len();
            info!(%day, reports = state.reports, missing = state.missing.len(), "holdings");
            if state.missing.len() as f64 > all as f64 * TOLERATED {
                problems.push(format!("{day}: {} of {all} reports are missing", state.missing.len()));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// Adds the reports of a day that its file lacks.
    fn day(&self, sec: &Sec, day: Date, list: &str, state: &mut Day) -> Result<(), String> {
        let mut filings: BTreeMap<String, (Filing, BTreeSet<Company>)> = BTreeMap::new();
        for filing in sec.filings(list).map_err(|fault| fault.to_string())? {
            if ["13F-HR", "13F-HR/A"].contains(&&*filing.form) {
                // A report of several holders together is on the list once for each.
                let holder = filing.company;
                let entry = filings.entry(filing.accession.clone());
                entry.or_insert((filing, BTreeSet::new())).1.insert(holder);
            }
        }
        let name = format!("{FOLDER}/{day}.parquet");
        let held = self.store.read(&name)?;
        let held = held
            .map(batch)
            .transpose()
            .map_err(|e| format!("can't read {name}: {e}"))?;
        let known = held
            .as_ref()
            .map(accessions)
            .transpose()
            .map_err(|e| format!("{name}: {e}"))?;
        let known = known.unwrap_or_default();
        filings.retain(|accession, _| !known.contains(accession) && !state.taken_back.contains(accession));

        let filings: Vec<_> = filings.into_values().collect();
        let mut missing = BTreeSet::new();
        let mut new = Vec::new();
        for ((filing, holders), answer) in at_once(&filings, |one| (one.clone(), sec.report(&one.0))) {
            match answer {
                Ok(report) => new.push(Received {
                    filing,
                    holders,
                    report,
                }),
                Err(Fault::Unknown(_))
                    if day < self.today.saturating_sub(TAKEN_BACK.days())
                        && sec.took_back(&filing.accession, &holders, day) =>
                {
                    warn!(filing.accession, "the SEC took a report back");
                    state.taken_back.insert(filing.accession);
                }
                Err(fault) => {
                    warn!(filing.accession, %fault, "no report");
                    missing.insert(filing.accession);
                }
            }
        }
        new.sort_by(|a, b| a.filing.accession.cmp(&b.filing.accession));
        if held.is_none() || !new.is_empty() {
            let about = About {
                run: self.run,
                written_at: self.now,
            };
            let file = to_parquet(&new, held, &about).map_err(|e| format!("can't make {name}: {e}"))?;
            self.store.write(&name, file)?;
        }
        state.reports = known.len() + new.len();
        state.missing = missing;
        Ok(())
    }
}

/// All rows of a file.
fn batch(file: Bytes) -> Result<RecordBatch, FileError> {
    let batches = open(file)?.1;
    let schema = batches.schema();
    let batches = batches.collect::<Result<Vec<_>, _>>()?;
    Ok(concat_batches(&schema, &batches)?)
}

fn accessions(rows: &RecordBatch) -> Result<BTreeSet<String>, FileError> {
    let column = rows
        .column_by_name("accession")
        .and_then(|column| column.as_string_opt::<i32>());
    let column = column.ok_or(FileError::Column("accession"))?;
    Ok(column.iter().flatten().map(str::to_owned).collect())
}

fn to_parquet(reports: &[Received], held: Option<RecordBatch>, about: &About) -> Result<Bytes, FileError> {
    let rows: Vec<(&Received, &Paper, &Held)> = reports
        .iter()
        .flat_map(|one| one.report.held.iter().map(move |(paper, held)| (one, paper, held)))
        .collect();
    let text = |pick: fn(&Received) -> Option<&str>| -> ArrayRef {
        Arc::new(rows.iter().map(|row| pick(row.0)).collect::<StringArray>())
    };
    let day = |pick: fn(&Report) -> Date| -> ArrayRef {
        let days = rows.iter().map(|row| day_number(pick(&row.0.report)));
        Arc::new(Date32Array::from_iter_values(days))
    };
    let number = |pick: fn(&Held) -> f64| -> ArrayRef {
        Arc::new(Float64Array::from_iter_values(rows.iter().map(|row| pick(row.2))))
    };
    let mut holders = ListBuilder::new(UInt64Builder::new());
    for (one, _, _) in &rows {
        holders.append_value(one.holders.iter().copied().map(Some));
    }
    let accepted = rows.iter().map(|row| row.0.report.accepted.as_millisecond());
    let columns: [(&str, bool, ArrayRef); 12] = [
        ("holders", false, Arc::new(holders.finish())),
        ("accession", false, text(|one| Some(&one.filing.accession))),
        ("form", false, text(|one| Some(&one.filing.form))),
        ("amendment", true, text(|one| one.report.amendment.as_deref())),
        ("period", false, day(|report| report.period)),
        ("filed", false, day(|report| report.filed)),
        (
            "accepted",
            false,
            Arc::new(TimestampMillisecondArray::from_iter_values(accepted).with_timezone("UTC")),
        ),
        (
            "cusip",
            false,
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| &row.1.cusip))),
        ),
        (
            "kind",
            false,
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| &row.1.kind))),
        ),
        (
            "option",
            true,
            Arc::new(rows.iter().map(|row| row.1.option.as_deref()).collect::<StringArray>()),
        ),
        ("amount", false, number(|held| held.amount)),
        ("value", false, number(|held| held.value)),
    ];
    let field = |(name, empty, column): &(&str, bool, ArrayRef)| Field::new(*name, column.data_type().clone(), *empty);
    let schema = Arc::new(Schema::new(columns.iter().map(field).collect::<Vec<_>>()));
    let columns = columns.into_iter().map(|(_, _, column)| column).collect();
    let new = RecordBatch::try_new(schema.clone(), columns)?;
    let all = match held {
        Some(held) => concat_batches(&schema, [&held, &new])?,
        None => new,
    };
    parquet(&all, &serde_json::to_string(about)?)
}

#[cfg(test)]
mod tests {
    use arrow::datatypes::UInt64Type;
    use serde_json::json;

    use super::*;
    use crate::fake::*;

    /// A holder with number 7 reports alone, and 8 and 9 together.
    struct Desk {
        store: Store,
        _folder: tempfile::TempDir,
    }

    impl Desk {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
            Self { store, _folder: folder }
        }

        /// `second` is what comes of asking for the second report. Returns what we know of the day after that.
        fn run(&self, today: Date, second: Result<(), Fault>) -> (bool, Day) {
            self.run_with(today, second, "two")
        }

        /// `named` is the report on the own list of holder 8. That of 9 has none.
        fn run_with(&self, today: Date, second: Result<(), Fault>, named: &str) -> (bool, Day) {
            let report = "<ACCEPTANCE-DATETIME>20260305120000\nFILED AS OF DATE: 20260305\n<XML><edgarSubmission><formData>\
                <coverPage><reportCalendarOrQuarter>12-31-2025</reportCalendarOrQuarter></coverPage></formData>\
                </edgarSubmission></XML><XML><informationTable><infoTable><cusip>1</cusip><value>1</value><shrsOrPrnAmt>\
                <sshPrnamt>1</sshPrnamt><sshPrnamtType>SH</sshPrnamtType></shrsOrPrnAmt></infoTable></informationTable></XML>";
            let answers = |url: &str| match url {
                _ if url.ends_with("index.json") => {
                    Ok(json!({"directory": {"item": [{"name": "master.20260305.idx"}]}}))
                }
                _ if url.ends_with(".idx") => Ok(json!(
                    "\n7|A|13F-HR|x|a/one.txt\n9|C|13F-HR|x|a/two.txt\n8|B|13F-HR|x|a/two.txt\n9|C|4|x|a/no.txt\n"
                )),
                _ if url.contains("submissions/CIK0000000009") => Ok(
                    json!({"filings": {"files": [], "recent": {"accessionNumber": [], "form": [], "filingDate": [],
                        "acceptanceDateTime": [], "isXBRL": [], "isInlineXBRL": [], "primaryDocument": []}}}),
                ),
                _ if url.contains("submissions") => Ok(json!({"filings": {"files": [], "recent": {
                    "accessionNumber": [named], "form": ["13F-HR"], "filingDate": [THURSDAY],
                    "acceptanceDateTime": ["2026-03-05T12:00:00.000Z"], "isXBRL": [0], "isInlineXBRL": [0],
                    "primaryDocument": [""]}}})),
                _ if url.ends_with("two.txt") => second.clone().map(|()| json!(report)),
                _ => Ok(json!(report)),
            };
            let job = Holdings {
                ask: &Fake(&answers),
                store: &self.store,
                contact: String::new(),
                now: Timestamp::UNIX_EPOCH,
                today,
                run: "test",
            };
            let result = job.collect(30);
            (result.is_ok(), progress(&self.store).unwrap().days[&THURSDAY].clone())
        }
    }

    #[test]
    fn a_report_that_failed_once_is_missing_for_ever() {
        let desk = Desk::new();
        let down = || Err(Fault::Failed("test", "is down".into()));
        let missing: BTreeSet<_> = ["two".to_owned()].into();
        assert_eq!(desk.run(FRIDAY, down()).1.missing, missing);
        // Also after months.
        let later = FRIDAY.saturating_add(20.weeks());
        assert_eq!(desk.run(later, down()).1.missing, missing);
        let (fine, day) = desk.run(later, Ok(()));
        assert_eq!((fine, day.reports, day.missing.len()), (true, 2, 0));
        // It is whole now, so nobody is asked again.
        assert!(desk.run(FRIDAY, down()).0);

        let rows = batch(desk.store.read("holdings/2026-03-05.parquet").unwrap().unwrap()).unwrap();
        let holders = rows.column_by_name("holders").unwrap().as_list::<i32>();
        let holders = holders
            .iter()
            .map(|all| all.unwrap().as_primitive::<UInt64Type>().values().to_vec());
        assert_eq!(holders.collect::<Vec<_>>(), [vec![7], vec![8, 9]]);
    }

    #[test]
    fn a_day_whose_list_failed_is_skipped_for_ever() {
        let desk = Desk::new();
        let job = |ask: &dyn Ask, today: Date| {
            let job = Holdings {
                ask,
                store: &desk.store,
                contact: String::new(),
                now: Timestamp::UNIX_EPOCH,
                today,
                run: "test",
            };
            job.collect(30)
        };
        let answers = |url: &str| match url {
            _ if url.ends_with("index.json") => Ok(json!({"directory": {"item": [{"name": "master.20260305.idx"}]}})),
            _ => Err(Fault::Failed("test", "is down".into())),
        };
        job(&Fake(&answers), FRIDAY).unwrap_err();
        assert!(progress(&desk.store).unwrap().days[&THURSDAY].failed);
        let (fine, day) = desk.run(FRIDAY.saturating_add(20.weeks()), Ok(()));
        assert_eq!((fine, day.reports, day.failed), (true, 2, false));
    }

    #[test]
    fn a_report_that_the_sec_took_back_is_missing_for_ever() {
        let desk = Desk::new();
        let gone = || Err(Fault::Unknown("test"));
        let later = FRIDAY.saturating_add(9.days());
        assert_eq!(desk.run_with(FRIDAY, gone(), "another").1.missing.len(), 1);
        // The list of one of its holders still has it.
        assert_eq!(desk.run_with(later, gone(), "two").1.missing.len(), 1);
        let (fine, day) = desk.run_with(later, gone(), "another");
        assert_eq!((fine, day.missing.len(), day.taken_back.len()), (true, 0, 1));
    }
}

//! The job that keeps the companies' filings complete. The SEC lists each evening who filed what, and only a company
//! with something new is asked for again. A filing whose numbers aren't there yet is tried again for a month.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    facts::Facts,
    http::{Ask, at_once},
    members,
    securities::Securities,
    sources::sec::{Company, Fact, Receipt, Sec},
    store::Store,
};

const FILE: &str = "filings.json";
const FOLDER: &str = "filings";
/// How long a list or a number that isn't there yet is asked for again, in days.
const PATIENCE: i64 = 30;
/// Reports for a year or a quarter, at home and from abroad. An amendment has `/A` behind it.
const FORMS: [&str; 7] = ["10-K", "10-KT", "10-Q", "10-QT", "20-F", "40-F", "6-K"];
/// The run fails if a larger share of the companies has no filings.
const TOLERATED: f64 = 0.05;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Waiting {
    pub company: Company,
    pub form: String,
    /// The day of the list that it was on.
    pub listed: Date,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Newest {
    pub filed: Date,
    pub form: String,
}

/// What came of asking for a company.
struct Answer {
    /// The filings that we don't have to wait for any longer.
    arrived: BTreeSet<String>,
    newest: Option<Newest>,
}

/// How far we are.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub run: String,
    pub written_at: Timestamp,
    /// The days of the last month whose lists we have read.
    pub read: BTreeSet<Date>,
    /// The filings whose numbers we don't have yet.
    pub waiting: BTreeMap<String, Waiting>,
    /// The newest report of each company that we have numbers of.
    pub newest: BTreeMap<Company, Newest>,
    /// Members of an index for which the SEC names no company.
    pub without_company: BTreeSet<String>,
}

pub struct Filings<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub contact: String,
    pub now: Timestamp,
    pub today: Date,
    pub run: &'a str,
}

/// What a company's file says about itself.
#[derive(Serialize)]
struct About<'a> {
    run: &'a str,
    written_at: Timestamp,
    company: Company,
}

pub fn progress(store: &Store) -> Result<Progress, String> {
    match store.read(FILE)? {
        Some(file) => serde_json::from_slice(&file).map_err(|e| format!("can't read {FILE}: {e}")),
        None => Ok(Progress::default()),
    }
}

impl Filings<'_> {
    pub fn collect(&self) -> Result<(), String> {
        let sec = Sec::new(self.ask, &self.contact);
        let mut progress = progress(self.store)?;
        let mut problems = Vec::new();
        let companies = self.companies(&sec, &mut progress, &mut problems)?;
        self.read_lists(&sec, &companies, &mut progress, &mut problems);

        let held: BTreeSet<String> = self.store.list(FOLDER)?.into_iter().collect();
        let mut wanted: BTreeMap<Company, BTreeSet<String>> = BTreeMap::new();
        for (accession, filing) in &progress.waiting {
            wanted.entry(filing.company).or_default().insert(accession.clone());
        }
        for company in &companies {
            if !held.contains(&file_name(*company)) {
                wanted.entry(*company).or_default();
            }
        }
        let wanted: Vec<_> = wanted.into_iter().collect();
        let done = at_once(&wanted, |(company, waiting)| {
            (*company, self.complete(&sec, *company, waiting))
        });
        let mut failed = 0;
        for (company, result) in done {
            match result {
                Ok(answer) => {
                    progress
                        .waiting
                        .retain(|accession, _| !answer.arrived.contains(accession));
                    progress.newest.extend(answer.newest.map(|newest| (company, newest)));
                }
                Err(problem) => {
                    warn!(company, problem, "no filings");
                    failed += 1;
                }
            }
        }
        if failed as f64 > companies.len() as f64 * TOLERATED {
            problems.push(format!("{failed} of {} companies couldn't be had", companies.len()));
        }

        let since = self.today.saturating_sub(PATIENCE.days());
        progress.waiting.retain(|accession, filing| {
            let stays = filing.listed >= since;
            if !stays {
                warn!(accession, company = filing.company, "its numbers never came");
            }
            stays
        });
        info!(
            companies = companies.len(),
            asked = wanted.len(),
            failed,
            waiting = progress.waiting.len(),
            "filings"
        );
        progress.run = self.run.into();
        progress.written_at = self.now;
        let file = serde_json::to_vec(&progress).map_err(|e| e.to_string())?;
        self.store.write(FILE, file.into())?;
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// Every company that is or was in an index, after noting on the register who belongs to which.
    fn companies(
        &self,
        sec: &Sec,
        progress: &mut Progress,
        problems: &mut Vec<String>,
    ) -> Result<BTreeSet<Company>, String> {
        let mut register = Securities::read(self.store)?;
        match sec.tickers() {
            Ok(tickers) => {
                progress.without_company.clear();
                for member in members::newest(self.store)? {
                    match tickers.get(&member.symbol) {
                        Some(company) => register.belongs(&member.symbol, *company, self.today),
                        None if register.company(&member.symbol, self.today).is_some() => {}
                        None => {
                            progress.without_company.insert(member.symbol);
                        }
                    }
                }
                register.write(self.store)?;
            }
            // We know nearly all of them from yesterday.
            Err(fault) => problems.push(format!("the list of companies: {fault}")),
        }
        Ok(register.companies())
    }

    /// Reads the lists of the days that we haven't seen, and notes what our companies filed.
    fn read_lists(
        &self,
        sec: &Sec,
        companies: &BTreeSet<Company>,
        progress: &mut Progress,
        problems: &mut Vec<String>,
    ) {
        let since = self.today.saturating_sub(PATIENCE.days());
        progress.read.retain(|day| *day >= since);
        let lists = match sec.lists(since, self.today) {
            Ok(lists) => lists,
            Err(fault) => return problems.push(format!("the lists of filings: {fault}")),
        };
        for (day, list) in &lists {
            if progress.read.contains(day) {
                continue;
            }
            match sec.filings(list) {
                Ok(filings) => {
                    let ours = filings
                        .into_iter()
                        .filter(|filing| companies.contains(&filing.company) && is_report(&filing.form));
                    progress.waiting.extend(ours.map(|filing| {
                        let waiting = Waiting {
                            company: filing.company,
                            form: filing.form,
                            listed: *day,
                        };
                        (filing.accession, waiting)
                    }));
                    progress.read.insert(*day);
                }
                Err(fault) => problems.push(format!("the list of {day}: {fault}")),
            }
        }
    }

    /// Fetches everything a company filed, and says which of the filings that we wait for are complete now.
    fn complete(&self, sec: &Sec, company: Company, waiting: &BTreeSet<String>) -> Result<Answer, String> {
        let name = format!("{FOLDER}/{}", file_name(company));
        let held = self.store.read(&name)?;
        let is_new = held.is_none();
        let mut facts = match held {
            Some(file) => Facts::from_parquet(file).map_err(|e| format!("can't read {name}: {e}"))?,
            None => Facts::default(),
        };
        let mut found = sec.facts(company).map_err(|fault| fault.to_string())?;
        let known = facts.accessions();
        let older = found.iter().filter(|fact| !known.contains(fact.accession.as_str()));
        let older = older.map(|fact| (fact.accession.clone(), fact.filed)).collect();
        let receipts = sec.receipts(company, &older).map_err(|fault| fault.to_string())?;
        let known: BTreeSet<String> = known.into_iter().map(str::to_owned).collect();
        found.extend(self.left_out(sec, company, &receipts, &known, &found));
        let new = facts.add(found, &receipts, self.now);
        if new > 0 || is_new {
            let about = About {
                run: self.run,
                written_at: self.now,
                company,
            };
            let about = serde_json::to_string(&about).map_err(|e| e.to_string())?;
            let file = facts
                .to_parquet(&about)
                .map_err(|e| format!("can't make {name}: {e}"))?;
            self.store.write(&name, file)?;
            info!(company, new, rows = facts.len(), "company");
        }
        let have = facts.accessions();
        let arrived = |accession: &&String| {
            let receipt = receipts.get(*accession);
            have.contains(accession.as_str()) || receipt.is_some_and(|receipt| !receipt.has_facts)
        };
        Ok(Answer {
            arrived: waiting.iter().filter(arrived).cloned().collect(),
            newest: facts.newest(is_report).map(|(filed, form)| Newest { filed, form }),
        })
    }

    /// The numbers of the reports that the SEC's collection lacks. It can lack the newest ones for months.
    fn left_out(
        &self,
        sec: &Sec,
        company: Company,
        receipts: &BTreeMap<String, Receipt>,
        known: &BTreeSet<String>,
        found: &[Fact],
    ) -> Vec<Fact> {
        let there: BTreeSet<&str> = found.iter().map(|fact| fact.accession.as_str()).collect();
        let mut facts = Vec::new();
        for (accession, receipt) in receipts {
            let lacks = !there.contains(accession.as_str()) && !known.contains(accession);
            if lacks && receipt.has_facts && receipt.file.is_some() && is_report(&receipt.form) {
                match sec.filing(company, accession, receipt) {
                    Ok(more) => facts.extend(more),
                    Err(fault) => warn!(company, accession, %fault, "a report without numbers"),
                }
            }
        }
        facts
    }
}

/// The reports that the forms name, and their amendments.
fn is_report(form: &str) -> bool {
    FORMS.contains(&form.strip_suffix("/A").unwrap_or(form))
}

/// As the SEC writes a company's number.
fn file_name(company: Company) -> String {
    format!("{company:010}.parquet")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::{Value, json};

    use super::*;
    use crate::{fake::*, http::Fault};

    /// One company with number 7, and what the SEC has of it.
    struct Desk {
        store: Store,
        /// The reports on its list, by accession, and whether the SEC's collection has their numbers.
        filed: Vec<(&'static str, Date, bool)>,
        asked: Mutex<Vec<String>>,
        _folder: tempfile::TempDir,
    }

    impl Desk {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
            let member = json!({"symbol": "AAA", "index": "big", "name": "", "sector": null, "industry": null,
                "weight": 1.0, "as_of": WEDNESDAY, "ids": []});
            let list = json!({"run": "", "written_at": "2026-03-04T12:00:00Z", "joined": [], "left": [],
                "without_sector": [], "members": [member]});
            store
                .write("members/2026-03-04T120000Z.json", list.to_string().into())
                .unwrap();
            let mut register = Securities::default();
            register.see("AAA", &[], false, WEDNESDAY).unwrap();
            register.write(&store).unwrap();
            Self {
                store,
                filed: Vec::new(),
                asked: Mutex::default(),
                _folder: folder,
            }
        }

        fn answer(&self, url: &str) -> Result<Value, Fault> {
            self.asked.lock().unwrap().push(url.to_owned());
            let fact = |(accession, day, _): &&(&str, Date, bool)| json!({"end": day, "val": 5, "accn": accession, "fy": 2026, "fp": "Q1", "form": "10-Q", "filed": day});
            let column =
                |pick: fn(&(&'static str, Date, bool)) -> Value| self.filed.iter().map(pick).collect::<Vec<_>>();
            Ok(match url {
                _ if url.ends_with("tickers.json") => json!({"0": {"cik_str": 7, "ticker": "AAA"}}),
                _ if url.ends_with("index.json") => {
                    let days = self
                        .filed
                        .iter()
                        .map(|filing| filing.1.strftime("master.%Y%m%d.idx").to_string());
                    json!({"directory": {"item": days.map(|name| json!({"name": name})).collect::<Vec<_>>()}})
                }
                _ if url.ends_with(".idx") => {
                    let lines = self
                        .filed
                        .iter()
                        .filter(|filing| url.contains(&filing.1.strftime("%Y%m%d").to_string()));
                    json!(
                        lines
                            .map(|filing| format!("\n7|AAA|10-Q|x|a/{}.txt\n", filing.0))
                            .collect::<String>()
                    )
                }
                _ if url.contains("companyfacts") => {
                    let facts: Vec<Value> = self
                        .filed
                        .iter()
                        .filter(|filing| filing.2)
                        .map(|filing| fact(&filing))
                        .collect();
                    json!({"facts": {"us-gaap": {"Assets": {"units": {"USD": facts}}}}})
                }
                _ if url.contains("submissions") => json!({"filings": {"files": [], "recent": {
                    "accessionNumber": column(|filing| json!(filing.0)), "form": column(|_| json!("10-Q")),
                    "filingDate": column(|filing| json!(filing.1)),
                    "acceptanceDateTime": column(|filing| json!(format!("{}T12:00:00.000Z", filing.1))),
                    "isXBRL": column(|_| json!(1)), "isInlineXBRL": column(|_| json!(1)),
                    "primaryDocument": column(|_| json!("report.htm"))}}}),
                _ => return Err(Fault::Unknown("test")),
            })
        }

        fn run(&self, today: Date) -> Result<(), String> {
            self.asked.lock().unwrap().clear();
            let answers = |url: &str| self.answer(url);
            let job = Filings {
                ask: &Fake(&answers),
                store: &self.store,
                contact: String::new(),
                now: today.at(20, 0, 0, 0).in_tz("UTC").unwrap().timestamp(),
                today,
                run: "test",
            };
            job.collect()
        }

        /// The day that each number is about, and the one on which we saw it.
        fn seen(&self) -> Vec<(Date, Date)> {
            let file = self.store.read("filings/0000000007.parquet").unwrap().unwrap();
            let facts = Facts::from_parquet(file).unwrap();
            let day = |time: Timestamp| time.in_tz("UTC").unwrap().date();
            facts.rows().map(|row| (row.fact.end, day(row.seen))).collect()
        }
    }

    #[test]
    fn a_report_whose_numbers_come_later_is_forgotten() {
        let mut desk = Desk::new();
        desk.filed = vec![("a", THURSDAY, true)];
        desk.run(THURSDAY).unwrap();
        desk.filed.push(("b", FRIDAY, false));
        desk.run(FRIDAY).unwrap();
        assert_eq!(progress(&desk.store).unwrap().waiting.keys().collect::<Vec<_>>(), ["b"]);
        desk.filed[1].2 = true;
        desk.run(MONDAY).unwrap();
        assert!(progress(&desk.store).unwrap().waiting.is_empty());
        assert_eq!(desk.seen(), [(THURSDAY, THURSDAY), (FRIDAY, MONDAY)]);
        // Nothing new, so nobody is asked again.
        desk.run(MONDAY).unwrap();
        assert!(
            !desk
                .asked
                .lock()
                .unwrap()
                .iter()
                .any(|url| url.contains("companyfacts"))
        );
    }

    #[test]
    fn a_number_that_the_sec_no_longer_lists_is_lost() {
        let mut desk = Desk::new();
        desk.filed = vec![("a", THURSDAY, true)];
        desk.run(THURSDAY).unwrap();
        desk.filed = vec![("b", FRIDAY, true)];
        desk.run(FRIDAY).unwrap();
        assert_eq!(desk.seen(), [(THURSDAY, THURSDAY), (FRIDAY, FRIDAY)]);
    }
}

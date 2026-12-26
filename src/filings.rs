//! The job that keeps the companies' filings complete. The SEC lists each evening who filed what, and only a company
//! with something new is asked for again. A filing whose numbers aren't there yet is tried again until they come.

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
/// How far back a first run reads the lists, in days. Each company's whole past comes with the company.
const FIRST: i64 = 30;
/// A filing that the SEC no longer names after so many days was taken back.
const TAKEN_BACK: i64 = 4;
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
    /// Other reports whose numbers couldn't be had.
    lacking: BTreeMap<String, Receipt>,
    newest: Option<Newest>,
}

/// How far we are.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub run: String,
    pub written_at: Timestamp,
    /// The days whose lists we have read. Every run reads those that are missing since the first.
    pub read: BTreeSet<Date>,
    /// The days whose lists couldn't be had.
    #[serde(default)]
    pub unread: BTreeSet<Date>,
    /// The filings whose numbers we don't have yet.
    pub waiting: BTreeMap<String, Waiting>,
    /// The newest report of each company that we have numbers of.
    pub newest: BTreeMap<Company, Newest>,
    /// The companies of the symbols on the person's own list. A fund has one too, but it has no reports.
    #[serde(default)]
    pub others: BTreeMap<String, Company>,
    /// What is on our list and for which the SEC names neither a company nor a fund.
    pub without_company: BTreeSet<String>,
    /// The companies that we couldn't ask for, since when. Every run tries them again.
    #[serde(default)]
    pub failing: BTreeMap<Company, Date>,
}

pub struct Filings<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    /// Everything that is on our list.
    pub symbols: &'a BTreeSet<String>,
    pub contact: String,
    /// What time it is. A first run takes minutes, and each number has the moment at which it came.
    pub clock: &'a (dyn Fn() -> Timestamp + Sync),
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
        let mut wanted: BTreeMap<Company, BTreeMap<String, Date>> = BTreeMap::new();
        for (accession, filing) in &progress.waiting {
            wanted
                .entry(filing.company)
                .or_default()
                .insert(accession.clone(), filing.listed);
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
        let mut failing = BTreeMap::new();
        for (company, result) in done {
            match result {
                Ok(answer) => {
                    progress
                        .waiting
                        .retain(|accession, _| !answer.arrived.contains(accession));
                    progress
                        .waiting
                        .extend(answer.lacking.into_iter().map(|(accession, receipt)| {
                            let waiting = Waiting {
                                company,
                                form: receipt.form,
                                listed: receipt.filed,
                            };
                            (accession, waiting)
                        }));
                    progress.newest.extend(answer.newest.map(|newest| (company, newest)));
                }
                Err(problem) => {
                    warn!(company, problem, "no filings");
                    failing.insert(company, progress.failing.get(&company).copied().unwrap_or(self.today));
                }
            }
        }
        progress.failing = failing;
        let failed = progress.failing.len();
        if failed as f64 > companies.len() as f64 * TOLERATED {
            problems.push(format!("{failed} of {} companies couldn't be had", companies.len()));
        }

        info!(
            companies = companies.len(),
            asked = wanted.len(),
            failed,
            waiting = progress.waiting.len(),
            "filings"
        );
        progress.run = self.run.into();
        progress.written_at = (self.clock)();
        let file = serde_json::to_vec(&progress).map_err(|e| e.to_string())?;
        self.store.write(FILE, file.into())?;
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// Every company that is or was in an index or is on the person's own list, after noting who belongs to which.
    fn companies(
        &self,
        sec: &Sec,
        progress: &mut Progress,
        problems: &mut Vec<String>,
    ) -> Result<BTreeSet<Company>, String> {
        let mut register = Securities::read(self.store)?;
        match sec.tickers().and_then(|tickers| Ok((tickers, sec.funds()?))) {
            Ok((tickers, funds)) => {
                let companies = |symbol: &String| Some((symbol.clone(), *tickers.get(symbol)?));
                progress.others = self.symbols.iter().filter_map(companies).collect();
                for member in members::newest(self.store)? {
                    if let Some(company) = tickers.get(&member.symbol) {
                        register.belongs(&member.symbol, *company, self.today);
                    }
                    progress.others.remove(&member.symbol);
                }
                register.write(self.store)?;
                let known = |symbol: &String| {
                    tickers.contains_key(symbol)
                        || funds.contains(symbol)
                        || register.company(symbol, self.today).is_some()
                };
                progress.without_company = self.symbols.iter().filter(|symbol| !known(symbol)).cloned().collect();
            }
            // We know nearly all of them from yesterday.
            Err(fault) => problems.push(format!("the list of companies: {fault}")),
        }
        let mut companies = register.companies();
        companies.extend(progress.others.values());
        Ok(companies)
    }

    /// Reads the lists of the days that we haven't seen, and notes what our companies filed.
    fn read_lists(
        &self,
        sec: &Sec,
        companies: &BTreeSet<Company>,
        progress: &mut Progress,
        problems: &mut Vec<String>,
    ) {
        let first = self.today.saturating_sub(FIRST.days());
        let since = progress.read.first().map_or(first, |read| first.min(*read));
        let lists = match sec.lists(since, self.today) {
            Ok(lists) => lists,
            Err(fault) => return problems.push(format!("the lists of filings: {fault}")),
        };
        progress.unread.clear();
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
                Err(fault) => {
                    progress.unread.insert(*day);
                    problems.push(format!("the list of {day}: {fault}"));
                }
            }
        }
    }

    /// Fetches everything a company filed, and says which of the filings that we wait for are complete now.
    fn complete(&self, sec: &Sec, company: Company, waiting: &BTreeMap<String, Date>) -> Result<Answer, String> {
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
        let mut older: BTreeMap<String, Date> = older.map(|fact| (fact.accession.clone(), fact.filed)).collect();
        older.extend(waiting.clone());
        let receipts = sec.receipts(company, &older).map_err(|fault| fault.to_string())?;
        let known: BTreeSet<String> = known.into_iter().map(str::to_owned).collect();
        let (more, empty, failed) = self.left_out(sec, company, &receipts, &known, &found);
        found.extend(more);
        let now = (self.clock)();
        let new = facts.add(found, &receipts, now);
        if new > 0 || is_new {
            let about = About {
                run: self.run,
                written_at: now,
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
        let arrived = |(accession, listed): (&String, &Date)| {
            let done = match receipts.get(accession) {
                Some(receipt) => have.contains(accession.as_str()) || !receipt.has_facts || empty.contains(accession),
                None => *listed < self.today.saturating_sub(TAKEN_BACK.days()),
            };
            done.then(|| accession.clone())
        };
        Ok(Answer {
            arrived: waiting.iter().filter_map(arrived).collect(),
            lacking: failed
                .into_iter()
                .filter(|(accession, _)| !waiting.contains_key(accession))
                .collect(),
            newest: facts.newest(is_report).map(|(filed, form)| Newest { filed, form }),
        })
    }

    /// The numbers of the reports that the SEC's collection lacks, the reports that have none after all, and those whose
    /// numbers couldn't be had. The collection can lack the newest ones for months.
    fn left_out(
        &self,
        sec: &Sec,
        company: Company,
        receipts: &BTreeMap<String, Receipt>,
        known: &BTreeSet<String>,
        found: &[Fact],
    ) -> (Vec<Fact>, BTreeSet<String>, BTreeMap<String, Receipt>) {
        let there: BTreeSet<&str> = found.iter().map(|fact| fact.accession.as_str()).collect();
        let mut facts = Vec::new();
        let mut empty = BTreeSet::new();
        let mut failed = BTreeMap::new();
        for (accession, receipt) in receipts {
            let lacks = !there.contains(accession.as_str()) && !known.contains(accession);
            if lacks && receipt.has_facts && receipt.file.is_some() && is_report(&receipt.form) {
                match sec.filing(company, accession, receipt) {
                    Ok(more) if more.is_empty() => _ = empty.insert(accession.clone()),
                    Ok(more) => facts.extend(more),
                    Err(fault) => {
                        warn!(company, accession, %fault, "a report without numbers");
                        failed.insert(accession.clone(), receipt.clone());
                    }
                }
            }
        }
        (facts, empty, failed)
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
                _ if url.ends_with("tickers.json") => json!({"0": {"cik_str": 7, "ticker": "AAA"},
                    "1": {"cik_str": 8, "ticker": "OWN"}}),
                _ if url.ends_with("tickers_mf.json") => json!({"data": [[9, "S1", "C1", "FUND"]]}),
                _ if url.contains("/data/") && url.ends_with("index.json") => {
                    json!({"directory": {"item": [{"name": "report.xsd"}]}})
                }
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
            self.run_against(&Fake(&answers), today)
        }

        fn run_against(&self, ask: &dyn Ask, today: Date) -> Result<(), String> {
            let job = Filings {
                ask,
                store: &self.store,
                symbols: &["AAA", "FUND", "NOBODY", "OWN"].map(str::to_owned).into(),
                contact: String::new(),
                clock: &|| today.at(20, 0, 0, 0).in_tz("UTC").unwrap().timestamp(),
                today,
                run: "test",
            };
            job.collect()
        }

        fn asked(&self, what: &str) -> bool {
            self.asked.lock().unwrap().iter().any(|url| url.contains(what))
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
        desk.run(FRIDAY.saturating_add(60.days())).unwrap();
        assert_eq!(progress(&desk.store).unwrap().waiting.keys().collect::<Vec<_>>(), ["b"]);
        desk.filed[1].2 = true;
        desk.run(MONDAY).unwrap();
        assert!(progress(&desk.store).unwrap().waiting.is_empty());
        assert_eq!(desk.seen(), [(THURSDAY, THURSDAY), (FRIDAY, MONDAY)]);
        // Nothing new, so nobody is asked again.
        desk.run(MONDAY).unwrap();
        assert!(!desk.asked("companyfacts"));
    }

    #[test]
    fn a_stock_on_ones_own_list_has_no_filings() {
        let desk = Desk::new();
        desk.run(THURSDAY).unwrap();
        assert!(desk.asked("companyfacts/CIK0000000008"));
        // Nobody knows what this one is.
        assert_eq!(
            progress(&desk.store).unwrap().without_company,
            ["NOBODY".to_owned()].into()
        );
    }

    #[test]
    fn a_report_from_before_a_company_was_ours_is_forgotten() {
        let mut desk = Desk::new();
        desk.filed = vec![("a", WEDNESDAY.saturating_sub(300.days()), false)];
        desk.run(THURSDAY).unwrap();
        // The report itself couldn't be had either.
        assert!(progress(&desk.store).unwrap().waiting.contains_key("a"));
        desk.filed[0].2 = true;
        desk.run(FRIDAY).unwrap();
        assert!(progress(&desk.store).unwrap().waiting.is_empty());
    }

    #[test]
    fn a_list_that_failed_for_a_month_is_never_read() {
        let mut desk = Desk::new();
        desk.filed = vec![("a", THURSDAY, true)];
        desk.run(THURSDAY).unwrap();
        desk.filed.push(("b", FRIDAY, true));
        let answers = |url: &str| match url {
            _ if url.ends_with("20260306.idx") => Err(Fault::Failed("test", "is down".into())),
            _ => desk.answer(url),
        };
        desk.run_against(&Fake(&answers), MONDAY).unwrap_err();
        assert_eq!(progress(&desk.store).unwrap().unread, [FRIDAY].into());
        desk.run(FRIDAY.saturating_add(60.days())).unwrap();
        assert_eq!(desk.seen().len(), 2);
    }

    #[test]
    fn a_report_that_never_had_numbers_is_waited_for_for_ever() {
        for (file, waiting) in [("report.xsd", 1), ("photo.jpg", 0)] {
            let mut desk = Desk::new();
            desk.filed = vec![("a", THURSDAY, false)];
            let answers = |url: &str| match url {
                _ if url.ends_with("/a/index.json") => Ok(json!({"directory": {"item": [{"name": file}]}})),
                _ => desk.answer(url),
            };
            desk.run_against(&Fake(&answers), FRIDAY).unwrap();
            assert_eq!(progress(&desk.store).unwrap().waiting.len(), waiting);
        }
    }

    #[test]
    fn a_company_that_always_fails_looks_healthy() {
        let desk = Desk::new();
        let run = |today: Date| {
            let answers = |url: &str| match url {
                _ if url.contains("companyfacts") => Err(Fault::Failed("test", "is down".into())),
                _ => desk.answer(url),
            };
            let _ = desk.run_against(&Fake(&answers), today);
            progress(&desk.store).unwrap().failing
        };
        run(THURSDAY);
        assert_eq!(run(FRIDAY), [(7, THURSDAY), (8, THURSDAY)].into());
    }

    #[test]
    fn a_report_that_the_sec_took_back_is_waited_for_until_doomsday() {
        let mut desk = Desk::new();
        desk.filed = vec![("a", THURSDAY, false)];
        desk.run(THURSDAY).unwrap();
        desk.filed.clear();
        desk.run(FRIDAY).unwrap();
        assert_eq!(progress(&desk.store).unwrap().waiting.len(), 1);
        desk.run(THURSDAY.saturating_add(5.days())).unwrap();
        assert!(progress(&desk.store).unwrap().waiting.is_empty());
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

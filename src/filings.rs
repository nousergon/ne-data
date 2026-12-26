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
    sources::sec::{Company, Sec},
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

/// A report whose numbers we don't have yet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Waiting {
    pub form: String,
    /// The day of the list that it was on.
    pub listed: Date,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Newest {
    pub filed: Date,
    pub form: String,
}

/// What we have of a company, and what we lack.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// The newest report that we have numbers of.
    pub newest: Option<Newest>,
    /// By accession.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub waiting: BTreeMap<String, Waiting>,
    /// It is new and we didn't ask for it yet, or we couldn't, since that day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing: Option<Date>,
}

impl State {
    fn is_complete(&self) -> bool {
        self.waiting.is_empty() && self.failing.is_none()
    }
}

/// How far we are. Only what is noted here as complete is never asked for again. It is written after everything else,
/// so a run that breaks off is done again.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub run: String,
    pub written_at: Timestamp,
    /// The first day whose list we need. It never moves.
    pub since: Option<Date>,
    /// The days whose lists we have read. Every run reads the others.
    pub read: BTreeSet<Date>,
    /// The days whose lists couldn't be had.
    pub unread: BTreeSet<Date>,
    pub companies: BTreeMap<Company, State>,
    /// The companies of the symbols on the person's own list. A fund has one too, but it has no reports.
    pub others: BTreeMap<String, Company>,
    /// What is on our list and for which the SEC names neither a company nor a fund.
    pub without_company: BTreeSet<String>,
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
        // One that left the person's own list. Should it come back, it is asked for anew.
        progress.companies.retain(|company, _| companies.contains(company));
        if companies
            .iter()
            .any(|company| !progress.companies.contains_key(company))
        {
            // The newest lists can name a report of a new company that the SEC has nowhere else yet.
            let since = self.today.saturating_sub(TAKEN_BACK.days());
            progress.read.retain(|day| *day < since);
        }
        for company in &companies {
            progress.companies.entry(*company).or_insert_with(|| State {
                failing: Some(self.today),
                ..State::default()
            });
        }
        self.read_lists(&sec, &mut progress, &mut problems);

        let wanted: Vec<_> = progress
            .companies
            .iter()
            .filter(|(_, state)| !state.is_complete())
            .collect();
        let asked = wanted.len();
        let done = at_once(&wanted, |(company, state)| {
            (
                **company,
                self.complete(&sec, **company, &state.waiting),
                State::clone(state),
            )
        });
        for (company, result, before) in done {
            let state = result.unwrap_or_else(|problem| {
                warn!(company, problem, "no filings");
                State {
                    failing: before.failing.or(Some(self.today)),
                    ..before
                }
            });
            progress.companies.insert(company, state);
        }
        let states = || progress.companies.values();
        let failed = states().filter(|state| state.failing.is_some()).count();
        let waiting: usize = states().map(|state| state.waiting.len()).sum();
        if failed as f64 > companies.len() as f64 * TOLERATED {
            problems.push(format!("{failed} of {} companies couldn't be had", companies.len()));
        }

        info!(companies = companies.len(), asked, failed, waiting, "filings");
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
                let known = |symbol: &String| tickers.contains_key(symbol) || funds.contains(symbol);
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
    fn read_lists(&self, sec: &Sec, progress: &mut Progress, problems: &mut Vec<String>) {
        let since = *progress
            .since
            .get_or_insert_with(|| self.today.saturating_sub(FIRST.days()));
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
                    for filing in filings {
                        if let Some(state) = progress.companies.get_mut(&filing.company)
                            && is_report(&filing.form)
                        {
                            let waiting = Waiting {
                                form: filing.form,
                                listed: *day,
                            };
                            state.waiting.insert(filing.accession, waiting);
                        }
                    }
                    progress.read.insert(*day);
                    progress.unread.remove(day);
                }
                Err(fault) => {
                    progress.unread.insert(*day);
                    problems.push(format!("the list of {day}: {fault}"));
                }
            }
        }
    }

    /// Fetches everything a company filed, and says what is still missing then.
    fn complete(&self, sec: &Sec, company: Company, waiting: &BTreeMap<String, Waiting>) -> Result<State, String> {
        let name = format!("{FOLDER}/{}", file_name(company));
        let held = self.store.read(&name)?;
        let is_new = held.is_none();
        let mut facts = match held {
            Some(file) => Facts::from_parquet(file).map_err(|e| format!("can't read {name}: {e}"))?,
            None => Facts::default(),
        };
        let mut found = sec.facts(company).map_err(|fault| fault.to_string())?;
        let known = facts.accessions();
        let receipts = sec.receipts(company).map_err(|fault| fault.to_string())?;

        // The SEC's collection lacks some reports, the newest ones for months. Their numbers come from the report.
        let there: BTreeSet<&str> = found.iter().map(|fact| fact.accession.as_str()).collect();
        let lacks = |accession: &str| !there.contains(accession) && !known.contains(accession);
        let lacking = receipts
            .iter()
            .filter(|(accession, receipt)| lacks(accession) && receipt.has_facts && is_report(&receipt.form));
        let mut still = BTreeMap::new();
        let mut more = Vec::new();
        for (accession, receipt) in lacking {
            match sec.filing(company, accession, receipt) {
                Ok(numbers) => more.extend(numbers),
                Err(fault) => {
                    warn!(company, accession, %fault, "a report without numbers");
                    let waiting = Waiting {
                        form: receipt.form.clone(),
                        listed: receipt.filed,
                    };
                    still.insert(accession.clone(), waiting);
                }
            }
        }
        // The SEC's own list of the company can come later than that of the day.
        let unnamed = waiting.iter().filter(|(accession, one)| {
            !receipts.contains_key(*accession) && one.listed >= self.today.saturating_sub(TAKEN_BACK.days())
        });
        still.extend(unnamed.map(|(accession, one)| (accession.clone(), one.clone())));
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
        Ok(State {
            newest: facts.newest(is_report).map(|(filed, form)| Newest { filed, form }),
            waiting: still,
            failing: None,
        })
    }
}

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
            // Its company has another ticker by now.
            register.see("OLD", &[], false, WEDNESDAY).unwrap();
            register.belongs("OLD", 7, WEDNESDAY);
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
                _ if url.contains("submissions") => {
                    // The SEC keeps the older ones on a page of their own.
                    let is_page = url.ends_with("old.json");
                    let is_old = |day: Date| day < WEDNESDAY.saturating_sub(100.days());
                    let filed: Vec<_> = self.filed.iter().filter(|filing| is_old(filing.1) == is_page).collect();
                    let column = |pick: fn(&(&'static str, Date, bool)) -> Value| {
                        filed.iter().map(|filing| pick(filing)).collect::<Vec<_>>()
                    };
                    let receipts = json!({
                        "accessionNumber": column(|filing| json!(filing.0)), "form": column(|_| json!("10-Q")),
                        "filingDate": column(|filing| json!(filing.1)),
                        "acceptanceDateTime": column(|filing| json!(format!("{}T12:00:00.000Z", filing.1))),
                        "isXBRL": column(|_| json!(1)), "isInlineXBRL": column(|_| json!(1)),
                        "primaryDocument": column(|_| json!("report.htm"))});
                    match is_page {
                        true => receipts,
                        false => json!({"filings": {"files": [{"name": "old.json"}], "recent": receipts}}),
                    }
                }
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
                symbols: &["AAA", "FUND", "NOBODY", "OLD", "OWN"].map(str::to_owned).into(),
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

        /// The reports of company 7 that we lack.
        fn waiting(&self) -> Vec<String> {
            let mut companies = progress(&self.store).unwrap().companies;
            companies.remove(&7).unwrap().waiting.into_keys().collect()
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
        assert_eq!(desk.waiting(), ["b"]);
        desk.filed[1].2 = true;
        desk.run(MONDAY).unwrap();
        assert!(desk.waiting().is_empty());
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
            ["NOBODY", "OLD"].map(str::to_owned).into()
        );
    }

    #[test]
    fn a_report_from_before_a_company_was_ours_is_forgotten() {
        let mut desk = Desk::new();
        desk.filed = vec![("a", WEDNESDAY.saturating_sub(300.days()), false)];
        desk.run(THURSDAY).unwrap();
        // The report itself couldn't be had either.
        assert_eq!(desk.waiting(), ["a"]);
        desk.filed[0].2 = true;
        desk.run(FRIDAY).unwrap();
        assert!(desk.waiting().is_empty());
    }

    #[test]
    fn a_list_that_failed_for_a_month_is_never_read() {
        let mut desk = Desk::new();
        desk.filed = vec![("a", THURSDAY, true)];
        desk.run(THURSDAY).unwrap();
        // One from before the first list that we could read, and one after it.
        desk.filed.push(("b", WEDNESDAY, true));
        desk.filed.push(("c", FRIDAY, true));
        let answers = |url: &str| match url {
            _ if url.ends_with("20260306.idx") || url.ends_with("20260304.idx") => {
                Err(Fault::Failed("test", "is down".into()))
            }
            _ => desk.answer(url),
        };
        desk.run_against(&Fake(&answers), MONDAY).unwrap_err();
        assert_eq!(progress(&desk.store).unwrap().unread, [WEDNESDAY, FRIDAY].into());
        desk.run(FRIDAY.saturating_add(60.days())).unwrap();
        assert_eq!(desk.seen().len(), 3);
    }

    #[test]
    fn a_report_that_never_had_numbers_is_waited_for_for_ever() {
        for (file, waiting) in [("a.xsd", 1), ("photo.jpg", 0)] {
            let mut desk = Desk::new();
            desk.filed = vec![("a", THURSDAY, false)];
            let answers = |url: &str| match url {
                _ if url.ends_with("/a/index.json") => Ok(json!({"directory": {"item": [{"name": file}]}})),
                _ => desk.answer(url),
            };
            desk.run_against(&Fake(&answers), FRIDAY).unwrap();
            assert_eq!(desk.waiting().len(), waiting);
        }
    }

    #[test]
    fn numbers_in_a_file_with_another_name_are_never_found() {
        for file in ["amendment_htm.xml", "aaa-20251231.xml"] {
            let mut desk = Desk::new();
            desk.filed = vec![("a", THURSDAY, false)];
            let names = ["a.xsd", "FilingSummary.xml", "aaa-20251231_lab.xml", file].map(|name| json!({"name": name}));
            let answers = |url: &str| match url {
                _ if url.ends_with("/a/index.json") => Ok(json!({"directory": {"item": names}})),
                _ if url.ends_with(file) => Ok(json!(
                    "<xbrl xmlns:g='http://xbrl.us/us-gaap/2009'><context id='c'><instant>2025-12-31</instant></context>\
                     <unit id='u'><measure>USD</measure></unit><g:Assets contextRef='c' unitRef='u'>5</g:Assets></xbrl>"
                )),
                _ => desk.answer(url),
            };
            desk.run_against(&Fake(&answers), FRIDAY).unwrap();
            assert_eq!((desk.waiting().len(), desk.seen().len()), (0, 1), "{file}");
        }
    }

    #[test]
    fn a_run_that_broke_off_leaves_a_gap_that_nobody_knows() {
        let mut desk = Desk::new();
        let old = WEDNESDAY.saturating_sub(300.days());
        desk.filed = vec![("a", old, false), ("b", old, true)];
        desk.run(THURSDAY).unwrap();
        // The file of the company was written, and what we lack wasn't.
        let mut before = progress(&desk.store).unwrap();
        before.companies.clear();
        let before = serde_json::to_vec(&before).unwrap();
        desk.store.write(FILE, before.into()).unwrap();
        desk.run(FRIDAY).unwrap();
        assert_eq!(desk.waiting(), ["a"]);
    }

    #[test]
    fn a_report_on_the_list_of_a_companys_first_day_is_forgotten() {
        for listed_before in [false, true] {
            let mut desk = Desk::new();
            desk.filed = vec![("a", THURSDAY, true)];
            desk.run(THURSDAY).unwrap();
            // The company is new, and the list of the day may have been read before.
            let mut before = progress(&desk.store).unwrap();
            before.companies.clear();
            if !listed_before {
                before.read.clear();
            }
            let before = serde_json::to_vec(&before).unwrap();
            desk.store.write(FILE, before.into()).unwrap();
            // The report is on that list, and nowhere else yet.
            let empty = Desk::new();
            let answers = |url: &str| match url {
                _ if url.contains("companyfacts") || url.contains("submissions") => empty.answer(url),
                _ => desk.answer(url),
            };
            desk.run_against(&Fake(&answers), FRIDAY).unwrap();
            assert_eq!(desk.waiting(), ["a"]);
            desk.run(FRIDAY).unwrap();
            assert_eq!((desk.waiting().len(), desk.seen().len()), (0, 1));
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
            let companies = progress(&desk.store).unwrap().companies;
            companies
                .into_iter()
                .map(|(company, state)| (company, state.failing))
                .collect::<Vec<_>>()
        };
        run(THURSDAY);
        assert_eq!(run(FRIDAY), [(7, Some(THURSDAY)), (8, Some(THURSDAY))]);
    }

    #[test]
    fn a_report_that_the_sec_took_back_is_waited_for_until_doomsday() {
        let mut desk = Desk::new();
        desk.filed = vec![("a", THURSDAY, false)];
        desk.run(THURSDAY).unwrap();
        desk.filed.clear();
        desk.run(FRIDAY).unwrap();
        assert_eq!(desk.waiting().len(), 1);
        desk.run(THURSDAY.saturating_add(5.days())).unwrap();
        assert!(desk.waiting().is_empty());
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

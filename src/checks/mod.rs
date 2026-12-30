//! Small checks over the store, for what no single run can see. Each is one file here. They only read.

use std::collections::BTreeSet;

use jiff::{ToSpan, civil::Date};
use tracing::{info, warn};

use crate::{config::Config, store::Store};

mod corrected;
mod delisted;
mod evidence;
mod filings;
pub(crate) mod freshness;
mod holdings;
pub(crate) mod levels;
mod members;
pub(crate) mod missed_day;
pub(crate) mod missing;
mod news;
pub(crate) mod portfolio;
pub(crate) mod register;
pub(crate) mod splits;
pub(crate) mod strangers;

pub struct Stored<'a> {
    pub store: &'a Store,
    pub config: &'a Config,
    pub listed: &'a BTreeSet<String>,
    pub today: Date,
    pub files: evidence::Files,
}

#[derive(Debug, PartialEq)]
pub struct Problem {
    text: String,
    symbol: Option<String>,
    day: Option<Date>,
}

impl Problem {
    fn at(symbol: &str, day: Option<Date>, text: String) -> Self {
        Self {
            text,
            symbol: Some(symbol.to_owned()),
            day,
        }
    }
}

impl From<String> for Problem {
    fn from(text: String) -> Self {
        Self {
            text,
            symbol: None,
            day: None,
        }
    }
}

impl From<&str> for Problem {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

type Check = fn(&Stored) -> Result<Vec<Problem>, String>;

const CHECKS: &[(&str, Check)] = &[
    ("corrected", corrected::check),
    ("delisted", delisted::check),
    ("filings", filings::check),
    ("freshness", freshness::check),
    ("holdings", holdings::check),
    ("levels", levels::check),
    ("members", members::check),
    ("missed_day", missed_day::check),
    ("missing", missing::check),
    ("news", news::check),
    ("portfolio", portfolio::check),
    ("register", register::check),
    ("splits", splits::check),
    ("strangers", strangers::check),
];

/// Fails if any check found a problem. One that can't be done counts as a problem, and the others go on.
pub fn run(stored: &Stored) -> Result<(), String> {
    run_checks(CHECKS, stored)
}

fn run_checks(checks: &[(&str, Check)], stored: &Stored) -> Result<(), String> {
    let mut failed = Vec::new();
    for (name, check) in checks {
        let problems = check(stored).unwrap_or_else(|problem| vec![problem.into()]);
        let mut unreadable = BTreeSet::new();
        for problem in &problems {
            let evidence = problem.symbol.as_deref().and_then(|symbol| {
                stored
                    .evidence(name, symbol, problem.day.unwrap_or(stored.today), &mut unreadable)
                    .inspect_err(|error| {
                        unreadable.insert((*error).to_owned());
                    })
                    .ok()
            });
            warn!(
                check = name,
                problem = problem.text,
                symbol = problem.symbol,
                day = problem.day.map(tracing::field::display),
                evidence
            );
        }
        unreadable.retain(|error| !problems.iter().any(|problem| problem.text == *error));
        for problem in &unreadable {
            warn!(check = name, problem);
        }
        info!(check = name, problems = problems.len() + unreadable.len(), "checked");
        if !problems.is_empty() {
            failed.push(*name);
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("found a problem: {}", failed.join(" ")))
    }
}

/// Count weekdays back from the day before `day`. A row on the cutoff is still recent enough.
fn weekdays_before(day: Date, count: usize) -> Date {
    let days = day.series((-1).day()).skip(1);
    let mut weekdays = days.filter(|day| day.weekday().to_monday_one_offset() < 6);
    weekdays.nth(count - 1).unwrap_or(day)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    /// A store and settings for one check.
    pub struct Desk {
        pub store: Store,
        pub config: Config,
        pub listed: BTreeSet<String>,
        _folder: tempfile::TempDir,
    }

    impl Desk {
        pub fn new(listed: &[&str]) -> Self {
            let folder = tempfile::tempdir().unwrap();
            Self {
                store: Store::open(&format!("file://{}", folder.path().display())).unwrap(),
                config: Config {
                    store: String::new(),
                    symbols: String::new(),
                    portfolio: None,
                    indexes: BTreeMap::new(),
                    same: BTreeMap::new(),
                    levels: BTreeMap::new(),
                    news: BTreeMap::new(),
                    history_start: crate::fake::WEDNESDAY,
                    polygon_key_env: None,
                    fred_key_env: None,
                    sec_contact_env: None,
                },
                listed: listed.iter().map(|s| (*s).to_owned()).collect(),
                _folder: folder,
            }
        }

        fn stored(&self, today: Date) -> Stored<'_> {
            Stored {
                store: &self.store,
                config: &self.config,
                listed: &self.listed,
                today,
                files: Default::default(),
            }
        }

        pub fn check(&self, check: Check, today: Date) -> Vec<String> {
            check(&self.stored(today))
                .unwrap()
                .into_iter()
                .map(|problem| problem.text)
                .collect()
        }

        fn run(&self, checks: &[(&str, Check)]) -> Result<(), String> {
            run_checks(checks, &self.stored(crate::fake::WEDNESDAY))
        }

        pub fn warnings(&self, name: &str, check: Check, today: Date) -> Vec<serde_json::Value> {
            let file = tempfile::NamedTempFile::new().unwrap();
            let log = crate::json_log(file.reopen().unwrap());
            tracing::subscriber::with_default(log, || {
                let result = run_checks(&[(name, check)], &self.stored(today));
                assert_eq!(result, Err(format!("found a problem: {name}")));
            });
            std::fs::read_to_string(file.path())
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .filter(|line| line["level"] == "WARN")
                .collect()
        }
    }

    fn healthy(_: &Stored) -> Result<Vec<Problem>, String> {
        Ok(Vec::new())
    }

    fn found(_: &Stored) -> Result<Vec<Problem>, String> {
        Ok(vec!["something is wrong".into()])
    }

    fn cannot(_: &Stored) -> Result<Vec<Problem>, String> {
        Err("could not check".to_owned())
    }

    #[test]
    fn a_check_that_found_something_looks_healthy() {
        let desk = Desk::new(&[]);
        let checks = [("healthy", healthy as Check), ("found", found), ("cannot", cannot)];
        let error = desk.run(&checks).unwrap_err();
        assert_eq!(error, "found a problem: found cannot");
        assert!(!error.contains("healthy"));
    }

    #[test]
    fn a_check_after_a_failed_one_still_runs() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static RAN: AtomicUsize = AtomicUsize::new(0);
        fn after(_: &Stored) -> Result<Vec<Problem>, String> {
            RAN.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }

        RAN.store(0, Ordering::SeqCst);
        let desk = Desk::new(&[]);
        let checks = [("failed", cannot as Check), ("after", after)];
        assert!(desk.run(&checks).is_err());
        assert_eq!(RAN.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn checks_that_find_nothing_succeed() {
        let desk = Desk::new(&[]);
        let checks = [("one", healthy as Check), ("two", healthy)];
        assert_eq!(desk.run(&checks), Ok(()));
    }
}

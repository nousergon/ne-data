//! The register of securities. A ticker is only a name: it changes, and another company can get it later. So each
//! security has an id of ours that never changes, with its tickers and its registrars' identifiers over time.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::store::Store;

const FILE: &str = "securities.json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Security {
    /// Its first ticker, with a number if that was taken before.
    id: String,
    /// By the day since when we know it. What it was called before the first one, we don't know.
    tickers: BTreeMap<Date, String>,
    /// Such as `CUSIP 037833100`, by the day since when we know it.
    identifiers: BTreeMap<String, Date>,
    /// The SEC's number of the company, by the day since when we know it. Two share classes have the same one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    companies: BTreeMap<Date, u64>,
}

impl Security {
    fn ticker(&self) -> &str {
        self.tickers.values().next_back().map_or(&self.id, String::as_str)
    }
}

/// A ticker, and the days on which a security had it.
pub struct Name {
    pub ticker: String,
    from: Option<Date>,
    until: Option<Date>,
}

impl Name {
    pub fn on(&self, day: Date) -> bool {
        self.from.is_none_or(|from| from <= day) && self.until.is_none_or(|until| day < until)
    }
}

#[derive(Default)]
pub struct Securities(Vec<Security>);

impl Securities {
    pub fn read(store: &Store) -> Result<Self, String> {
        match store.read(FILE)? {
            Some(file) => serde_json::from_slice(&file)
                .map(Self)
                .map_err(|e| format!("can't read {FILE}: {e}")),
            None => Ok(Self::default()),
        }
    }

    pub fn write(&self, store: &Store) -> Result<(), String> {
        store.write(FILE, serde_json::to_vec(&self.0).map_err(|e| e.to_string())?.into())
    }

    /// Finds the security that a list names today, or adds it. `stayed` says that the same ticker and
    /// company were on the list before, and then it is the same security even if a registrar gave it a new identifier.
    pub fn see(&mut self, ticker: &str, identifiers: &[String], stayed: bool, today: Date) -> Result<(), String> {
        let known = |security: &Security| identifiers.iter().any(|id| security.identifiers.contains_key(id));
        let mut found: Vec<usize> = (0..self.0.len()).filter(|at| known(&self.0[*at])).collect();
        if found.is_empty() && stayed {
            found.extend(self.holder(ticker, today));
        }
        let at = match found[..] {
            [at] => at,
            [] => {
                let taken = |id: &str| self.0.iter().any(|security| security.id == id);
                let ids = std::iter::once(ticker.to_owned()).chain((2..).map(|n| format!("{ticker}.{n}")));
                let id = ids.into_iter().find(|id| !taken(id)).unwrap_or_default();
                self.0.push(Security {
                    id,
                    tickers: BTreeMap::new(),
                    identifiers: BTreeMap::new(),
                    companies: BTreeMap::new(),
                });
                self.0.len() - 1
            }
            // Joining them on a guess would mix two companies' prices.
            _ => return Err(format!("{ticker} has identifiers of more than one security")),
        };
        let security = &mut self.0[at];
        if security.tickers.is_empty() || security.ticker() != ticker {
            if !security.tickers.is_empty() {
                warn!(id = security.id, from = security.ticker(), to = ticker, "renamed");
            }
            security.tickers.insert(today, ticker.to_owned());
        }
        for id in identifiers {
            security.identifiers.entry(id.clone()).or_insert(today);
        }
        Ok(())
    }

    /// Who had a ticker on a day: the last one to get it by then, or the first one ever.
    fn holder(&self, ticker: &str, day: Date) -> Option<usize> {
        let mut had: Vec<(Date, usize)> = Vec::new();
        for (at, security) in self.0.iter().enumerate() {
            had.extend(
                security
                    .tickers
                    .iter()
                    .filter(|(_, name)| *name == ticker)
                    .map(|(from, _)| (*from, at)),
            );
        }
        had.sort();
        had.iter()
            .rfind(|(from, _)| *from <= day)
            .or(had.first())
            .map(|(_, at)| *at)
    }

    /// The id behind a ticker. One that is not on the register, such as a fund of the person's own list, is its own id.
    pub fn id(&self, ticker: &str, day: Date) -> String {
        self.holder(ticker, day).map_or(ticker, |at| &self.0[at].id).to_owned()
    }

    /// Notes which company a ticker belongs to today. A merger can move it to another one.
    pub fn belongs(&mut self, ticker: &str, company: u64, today: Date) {
        if let Some(at) = self.holder(ticker, today) {
            let companies = &mut self.0[at].companies;
            if companies.values().next_back() != Some(&company) {
                companies.insert(today, company);
            }
        }
    }

    /// Every company that a security belongs or belonged to.
    pub fn companies(&self) -> BTreeSet<u64> {
        let companies = self.0.iter().flat_map(|security| security.companies.values());
        companies.copied().collect()
    }

    /// The company behind a ticker, as far as we know, and since when we know it.
    pub fn company(&self, ticker: &str, today: Date) -> Option<(Date, u64)> {
        let companies = &self.0[self.holder(ticker, today)?].companies;
        companies.last_key_value().map(|(since, company)| (*since, *company))
    }

    /// Every ticker that a security had, oldest first.
    pub fn names(&self, id: &str) -> Vec<Name> {
        let Some(security) = self.0.iter().find(|security| security.id == id) else {
            return vec![Name {
                ticker: id.to_owned(),
                from: None,
                until: None,
            }];
        };
        let from = security.tickers.keys();
        let names = security.tickers.values().enumerate().map(|(at, ticker)| Name {
            ticker: ticker.clone(),
            from: from
                .clone()
                .nth(at)
                .copied()
                .filter(|_| at > 0 || self.had_before(ticker, security)),
            until: from.clone().nth(at + 1).copied(),
        });
        names.collect()
    }

    fn had_before(&self, ticker: &str, security: &Security) -> bool {
        let first = security.tickers.keys().next();
        let others = self.0.iter().filter(|other| other.id != security.id);
        others
            .flat_map(|other| &other.tickers)
            .any(|(from, name)| name == ticker && Some(from) < first)
    }

    /// What to call a security today. One that is gone, and whose ticker another one has now, goes by its id.
    pub fn ticker(&self, id: &str, today: Date) -> String {
        let ticker = self.names(id).pop().map_or_else(|| id.to_owned(), |name| name.ticker);
        if self.id(&ticker, today) == id {
            ticker
        } else {
            format!("{id} (gone)")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::*;

    fn ids(id: &str) -> Vec<String> {
        vec![format!("CUSIP {id}")]
    }

    #[test]
    fn a_ticker_that_is_used_again_continues_the_old_company() {
        let mut register = Securities::default();
        register.see("AAA", &ids("1"), false, THURSDAY).unwrap();
        register.see("AAA", &ids("2"), false, MONDAY).unwrap();
        assert_eq!(
            (register.id("AAA", FRIDAY), register.id("AAA", MONDAY)),
            ("AAA".into(), "AAA.2".into())
        );
        assert_eq!(
            (register.ticker("AAA", MONDAY), register.ticker("AAA.2", MONDAY)),
            ("AAA (gone)".into(), "AAA".into())
        );
        assert!(!register.names("AAA.2")[0].on(FRIDAY));
    }

    #[test]
    fn a_new_name_or_a_new_identifier_counts_as_another_company() {
        let mut register = Securities::default();
        register.see("OLD", &ids("1"), false, THURSDAY).unwrap();
        register.see("NEW", &ids("1"), false, FRIDAY).unwrap();
        register.see("NEW", &ids("2"), true, MONDAY).unwrap();
        assert_eq!(register.0.len(), 1);
        assert_eq!(
            (register.id("OLD", THURSDAY), register.id("NEW", MONDAY)),
            ("OLD".into(), "OLD".into())
        );
        assert_eq!(register.ticker("OLD", MONDAY), "NEW");
        let on = |day| {
            register
                .names("OLD")
                .iter()
                .filter(|name| name.on(day))
                .map(|n| n.ticker.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            (on(WEDNESDAY), on(MONDAY)),
            (vec!["OLD".to_owned()], vec!["NEW".to_owned()])
        );
    }
}

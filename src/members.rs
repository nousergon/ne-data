//! Who is on our list today. Stocks join, leave and change their names on any day, and nothing else has to know:
//! the other jobs read the list anew each time.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    config::{Index, Same},
    events::Events,
    http::Ask,
    securities::Securities,
    sources::{fund, wikipedia},
    store::Store,
};

const FOLDER: &str = "members";
/// The prices of a stock that left are collected for so many more days, because somebody may still hold it.
const FAREWELL: i64 = 60;
/// An index changes a few members at a time. A list that lost more than this is a broken file.
const ENOUGH: f64 = 0.95;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Member {
    pub symbol: String,
    pub index: String,
    pub name: String,
    pub sector: Option<String>,
    /// A finer group within the sector.
    pub industry: Option<String>,
    /// In percent of the fund that follows the index.
    pub weight: f64,
    /// The day of the fund's own list.
    pub as_of: Date,
    /// What the security is called by its registrars. A new ticker leaves them as they are.
    pub ids: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct List {
    run: String,
    written_at: Timestamp,
    joined: Vec<String>,
    left: Vec<String>,
    without_sector: Vec<String>,
    members: Vec<Member>,
}

#[derive(Default)]
pub struct Symbols {
    pub listed: BTreeSet<String>,
    /// They left a short while ago. Nobody misses them if they have no price.
    pub departed: BTreeSet<String>,
    pub securities: Securities,
    /// The list that this comes from.
    pub file: Option<String>,
}

impl Symbols {
    /// The newest members and `others`, which is the person's own list.
    pub fn read(store: &Store, others: BTreeSet<String>, today: Date) -> Result<Self, String> {
        let mut symbols = Self {
            listed: others,
            departed: BTreeSet::new(),
            securities: Securities::read(store)?,
            file: None,
        };
        let files = store.list(FOLDER)?;
        let Some((newest, older)) = files.split_last() else {
            return Ok(symbols);
        };
        symbols
            .listed
            .extend(list(store, newest)?.members.into_iter().map(|member| member.symbol));
        let since = today.saturating_sub(FAREWELL.days()).to_string();
        for name in older.iter().filter(|name| **name >= since) {
            symbols
                .departed
                .extend(list(store, name)?.members.into_iter().map(|member| member.symbol));
        }
        // A stock that has a new name isn't gone.
        let newest = &symbols.securities;
        symbols.departed.retain(|symbol| {
            !symbols.listed.contains(symbol) && newest.ticker(&newest.id(symbol, today), today) == *symbol
        });
        symbols.file = Some(format!("{FOLDER}/{}", files[files.len() - 1]));
        Ok(symbols)
    }
}

fn list(store: &Store, name: &str) -> Result<List, String> {
    let name = format!("{FOLDER}/{name}");
    store.read_json(&name)?.ok_or_else(|| format!("{name} is gone"))
}

/// The members of all indexes, by the last list that we have.
pub fn newest(store: &Store) -> Result<Vec<Member>, String> {
    match store.list(FOLDER)?.last() {
        Some(newest) => Ok(list(store, newest)?.members),
        None => Ok(Vec::new()),
    }
}

/// Reads the list of each index, and saves today's. An index whose list can't be had keeps its members.
pub fn collect(
    ask: &dyn Ask,
    store: &Store,
    indexes: &BTreeMap<String, Index>,
    same: &Same,
    now: Timestamp,
    run: &str,
) -> Result<(), String> {
    let mut register = Securities::read(store)?;
    let joined = register.join(same)?;
    // Before the events, so that whoever reads joined events can read the joined register too.
    if joined {
        register.write(store)?;
    }
    // On every run, because the last one can have ended before this.
    if !same.is_empty() {
        let mut events = Events::read(store)?;
        if events.join(same) {
            events.write(store)?;
        }
    }
    let before = newest(store)?;
    let mut problems = Vec::new();
    let mut members = Vec::new();
    for (index, from) in indexes {
        let held: Vec<&Member> = before.iter().filter(|member| member.index == *index).collect();
        match fund::holdings(ask, index, &from.fund)
            .map_err(|e| e.to_string())
            .and_then(|new| usable(new, held.len()))
        {
            Ok(new) => members.extend(new),
            Err(problem) => {
                problems.push(format!("{index}: {problem}"));
                members.extend(held.into_iter().cloned());
            }
        }
        if let Some(page) = &from.sectors {
            match wikipedia::sectors(ask, page) {
                Ok(sectors) => add_sectors(&mut members, &sectors),
                Err(fault) => problems.push(format!("sectors of {index}: {fault}")),
            }
        }
    }
    let known = before
        .iter()
        .filter_map(|m| Some((m.symbol.clone(), (m.sector.clone()?, m.industry.clone()?))));
    add_sectors(&mut members, &known.collect());
    members.sort_by(|a, b| (&a.symbol, &a.index).cmp(&(&b.symbol, &b.index)));

    if !members.is_empty() {
        let names = |members: &[Member]| -> BTreeSet<String> { members.iter().map(|m| m.symbol.clone()).collect() };
        let (old, all) = (names(&before), names(&members));
        let without_sector = members
            .iter()
            .filter(|m| m.sector.is_none())
            .map(|m| m.symbol.clone())
            .collect();
        let file = List {
            run: run.into(),
            written_at: now,
            joined: all.difference(&old).cloned().collect(),
            left: old.difference(&all).cloned().collect(),
            without_sector,
            members,
        };
        info!(
            members = all.len(),
            joined = file.joined.join(" "),
            left = file.left.join(" "),
            without_sector = file.without_sector.join(" "),
            "members"
        );
        problems.extend(add_to_register(&mut register, &before, &file.members));
        register.write(store)?;
        // The time is part of the name, so a list is never written over and the newest is the last.
        let name = format!("{FOLDER}/{}.json", now.strftime("%Y-%m-%dT%H%M%SZ"));
        store.write(&name, serde_json::to_vec(&file).map_err(|e| e.to_string())?.into())?;
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

/// Returns the members that can't be told apart.
fn add_to_register(register: &mut Securities, before: &[Member], members: &[Member]) -> Vec<String> {
    let see = |member: &Member| {
        // A new identifier alone, such as after a move to another state, doesn't make another company.
        let same = |old: &Member| old.symbol == member.symbol && old.name == member.name;
        let stayed = before.iter().any(same);
        // The list can be a day old, and its tickers are those of its own day.
        register.see(&member.symbol, &member.ids, stayed, member.as_of).err()
    };
    members.iter().filter_map(see).collect()
}

fn usable(new: Vec<Member>, held: usize) -> Result<Vec<Member>, String> {
    let weight: f64 = new.iter().map(|member| member.weight).sum();
    if (new.len() as f64) < held as f64 * ENOUGH || !(90.0..110.0).contains(&weight) {
        warn!(members = new.len(), held, weight, "not a whole list");
        return Err(format!(
            "the list has {} members that weigh {weight:.0}%, and we have {held}",
            new.len()
        ));
    }
    Ok(new)
}

/// Fills in only what is missing.
fn add_sectors(members: &mut [Member], sectors: &wikipedia::Sectors) {
    for member in members {
        if let Some((sector, industry)) = sectors.get(&member.symbol) {
            member.sector.get_or_insert_with(|| sector.clone());
            member.industry.get_or_insert_with(|| industry.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::*;

    fn member(symbol: &str, id: &str) -> Member {
        Member {
            symbol: symbol.into(),
            index: "big".into(),
            name: symbol.into(),
            sector: None,
            industry: None,
            weight: 5.0,
            as_of: THURSDAY,
            ids: vec![id.into()],
        }
    }

    #[test]
    fn a_company_that_takes_over_a_ticker_gets_the_others_past() {
        let named = |symbol, name: &str, id| Member {
            name: name.into(),
            ..member(symbol, id)
        };
        let mut register = Securities::default();
        let first = [named("OLD", "One Inc", "1"), named("SAME", "Two Inc", "2")];
        let second = [
            named("NEW", "One Inc", "1"),
            named("OLD", "Three Inc", "3"),
            named("SAME", "Two Inc", "4"),
        ]
        .map(|member| Member {
            as_of: FRIDAY,
            ..member
        });
        assert!(add_to_register(&mut register, &[], &first).is_empty());
        assert!(add_to_register(&mut register, &first, &second).is_empty());
        let ids = |day| ["NEW", "OLD", "SAME"].map(|ticker| register.id(ticker, day));
        assert_eq!(ids(FRIDAY), ["OLD", "OLD.2", "SAME"]);
        assert_eq!(register.id("OLD", THURSDAY), "OLD");
    }

    #[test]
    fn joining_loses_a_company_or_reuses_the_retired_id() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let mut register = Securities::default();
        register.see("OLD", &["CUSIP 1".to_owned()], false, THURSDAY).unwrap();
        register.see("NEW", &["CUSIP 2".to_owned()], false, FRIDAY).unwrap();
        register.belongs("OLD", 10, FRIDAY);
        register.belongs("NEW", 20, FRIDAY);
        register.write(&store).unwrap();
        let held = serde_json::json!({"since": "2026-03-04", "dividends": {}, "splits": {}, "apart": {}});
        let events = serde_json::json!({"OLD": held, "NEW": held, "KEEP": held});
        store.write("events.json", events.to_string().into()).unwrap();
        let config: crate::config::Config = toml::from_str(
            r#"
            store = ""
            symbols = ""
            history_start = "2016-01-01"
            [same]
            "NEW" = "OLD"
        "#,
        )
        .unwrap();
        let same = config.same;
        let indexes = config.indexes;
        let down = |_: &str| Err(crate::http::Fault::Failed("fund", "can't be reached".into()));
        collect(&Fake(&down), &store, &indexes, &same, Timestamp::UNIX_EPOCH, "test").unwrap();
        let left = store.read("securities.json").unwrap().unwrap();
        let mut register = Securities::read(&store).unwrap();
        assert_eq!(register.companies(), [10, 20].into());
        assert_eq!(register.id("OLD", THURSDAY), "OLD");
        assert_eq!(register.id("NEW", FRIDAY), "OLD");
        let events = store.read("events.json").unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&events).unwrap(),
            serde_json::json!({"OLD": held, "KEEP": held})
        );
        // A second run has no left id to join, and writes nothing.
        collect(&Fake(&down), &store, &indexes, &same, Timestamp::UNIX_EPOCH, "test").unwrap();
        assert_eq!(store.read("securities.json").unwrap().unwrap(), left);
        assert_eq!(store.read("events.json").unwrap().unwrap(), events);

        // A third company can take the ticker, but never the id or its saved history.
        register.see("NEW", &["CUSIP 3".into()], false, MONDAY).unwrap();
        assert_eq!(register.id("NEW", MONDAY), "NEW.2");
        assert!(!register.join(&same).unwrap());
    }

    #[test]
    fn the_next_run_misses_events_written_back_under_a_retired_id() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let mut register = Securities::default();
        register.see("OLD", &["1".into()], false, THURSDAY).unwrap();
        register.see("NEW", &["2".into()], false, FRIDAY).unwrap();
        register.write(&store).unwrap();
        let same = [("NEW".into(), "OLD".into())].into();
        let run = || {
            collect(
                &Fake(&|_| unreachable!()),
                &store,
                &BTreeMap::new(),
                &same,
                Timestamp::UNIX_EPOCH,
                "test",
            )
        };
        run().unwrap();

        let held = serde_json::json!({"since": "2026-03-06", "dividends": {}, "splits": {}, "apart": {}});
        let late = serde_json::json!({"NEW": held});
        store.write("events.json", late.to_string().into()).unwrap();
        run().unwrap();
        assert_eq!(
            store.read_json::<serde_json::Value>("events.json").unwrap().unwrap(),
            serde_json::json!({"OLD": held})
        );
    }

    #[test]
    fn a_list_with_both_identifiers_is_accepted_after_joining() {
        let mut register = Securities::default();
        let first = [member("OLD", "1")];
        assert!(add_to_register(&mut register, &[], &first).is_empty());
        let second = [Member {
            as_of: FRIDAY,
            ..member("NEW", "2")
        }];
        assert!(add_to_register(&mut register, &first, &second).is_empty());
        let both = [Member {
            as_of: MONDAY,
            ids: vec!["1".into(), "2".into()],
            ..member("NEW", "1")
        }];
        assert!(!add_to_register(&mut register, &[], &both).is_empty());
        let same = BTreeMap::from([("NEW".to_owned(), "OLD".to_owned())]);
        register.join(&same).unwrap();
        assert!(add_to_register(&mut register, &[], &both).is_empty());
        assert!(!register.join(&same).unwrap());
    }

    #[test]
    fn half_a_list_removes_the_other_half() {
        let list = |count| (0..count).map(|n| member(&n.to_string(), "")).collect::<Vec<_>>();
        assert!(usable(list(20), 21).is_ok());
        assert!(usable(list(20), 40).is_err());
        assert!(usable(list(2), 0).is_err());
    }

    #[test]
    fn a_list_that_cannot_be_had_empties_the_index_and_the_departed_vanish() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let write = |day: Date, members| {
            let list = List {
                members,
                ..List::default()
            };
            store
                .write(
                    &format!("{FOLDER}/{day}.json"),
                    serde_json::to_vec(&list).unwrap().into(),
                )
                .unwrap();
        };
        write(THURSDAY, vec![member("AAA", "1"), member("LEFT", "2")]);
        write(FRIDAY, vec![member("AAA", "1")]);
        let down = |_: &str| Err(crate::http::Fault::Failed("fund", "can't be reached".into()));
        let indexes = BTreeMap::from([(
            "big".to_owned(),
            Index {
                fund: "https://example.com".parse().unwrap(),
                sectors: None,
            },
        )]);
        collect(
            &Fake(&down),
            &store,
            &indexes,
            &BTreeMap::new(),
            Timestamp::UNIX_EPOCH,
            "test",
        )
        .unwrap_err();

        let symbols = Symbols::read(&store, ["ETF".to_owned()].into(), MONDAY).unwrap();
        assert_eq!(symbols.listed, ["AAA".to_owned(), "ETF".to_owned()].into());
        assert_eq!(symbols.departed, ["LEFT".to_owned()].into());
    }
}

//! Who is on our list today. Stocks join, leave and change their names on any day, and nothing else has to know:
//! the other jobs read the list anew each time.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    config::Index,
    http::Ask,
    sources::{fund, wikipedia},
    store::Store,
};

const FOLDER: &str = "members";
const RENAMES: &str = "renames.json";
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

/// The same security under a new name, from that day on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rename {
    pub from: String,
    pub to: String,
    pub on: Date,
}

#[derive(Default)]
pub struct Symbols {
    pub listed: BTreeSet<String>,
    /// They left a short while ago. Nobody misses them if they have no price.
    pub departed: BTreeSet<String>,
    pub renames: Vec<Rename>,
}

impl Symbols {
    /// The newest members and `others`, which is the person's own list.
    pub fn read(store: &Store, others: BTreeSet<String>, today: Date) -> Result<Self, String> {
        let mut symbols = Self {
            listed: others,
            departed: BTreeSet::new(),
            renames: renames(store)?,
        };
        let files = store.list(FOLDER)?;
        let Some((newest, older)) = files.split_last() else {
            return Ok(symbols);
        };
        symbols
            .listed
            .extend(list(store, newest)?.members.into_iter().map(|member| member.symbol));
        let since = format!("{}.json", today.saturating_sub(FAREWELL.days()));
        for name in older.iter().filter(|name| **name >= since) {
            symbols
                .departed
                .extend(list(store, name)?.members.into_iter().map(|member| member.symbol));
        }
        let renamed = |symbol: &String| symbols.renames.iter().any(|rename| rename.from == *symbol);
        symbols
            .departed
            .retain(|symbol| !symbols.listed.contains(symbol) && !renamed(symbol));
        Ok(symbols)
    }
}

fn list(store: &Store, name: &str) -> Result<List, String> {
    let name = format!("{FOLDER}/{name}");
    let file = store.read(&name)?.ok_or_else(|| format!("{name} is gone"))?;
    serde_json::from_slice(&file).map_err(|e| format!("can't read {name}: {e}"))
}

fn renames(store: &Store) -> Result<Vec<Rename>, String> {
    match store.read(RENAMES)? {
        Some(file) => serde_json::from_slice(&file).map_err(|e| format!("can't read {RENAMES}: {e}")),
        None => Ok(Vec::new()),
    }
}

/// Reads the list of each index, and saves today's. An index whose list can't be had keeps its members.
pub fn collect(
    ask: &dyn Ask,
    store: &Store,
    indexes: &BTreeMap<String, Index>,
    now: Timestamp,
    today: Date,
    run: &str,
) -> Result<(), String> {
    let before = match store.list(FOLDER)?.last() {
        Some(newest) => list(store, newest)?.members,
        None => Vec::new(),
    };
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
        let new = renamed(&before, &members, today);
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
            renamed = new
                .iter()
                .map(|r| format!("{} to {}", r.from, r.to))
                .collect::<Vec<_>>()
                .join(", "),
            without_sector = file.without_sector.join(" "),
            "members"
        );
        if !new.is_empty() {
            let mut all = renames(store)?;
            all.extend(new);
            store.write(RENAMES, serde_json::to_vec(&all).map_err(|e| e.to_string())?.into())?;
        }
        let name = format!("{FOLDER}/{today}.json");
        store.write(&name, serde_json::to_vec(&file).map_err(|e| e.to_string())?.into())?;
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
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

/// A symbol that is gone, and a new one that has the same identifier.
fn renamed(before: &[Member], now: &[Member], on: Date) -> Vec<Rename> {
    let is_in = |list: &[Member], symbol: &str| list.iter().any(|member| member.symbol == symbol);
    let gone = before.iter().filter(|member| !is_in(now, &member.symbol));
    let to = |old: &Member| {
        let same = |new: &&Member| !is_in(before, &new.symbol) && new.ids.iter().any(|id| old.ids.contains(id));
        let new = now.iter().find(same)?;
        warn!(from = old.symbol, to = new.symbol, "renamed");
        Some(Rename {
            from: old.symbol.clone(),
            to: new.symbol.clone(),
            on,
        })
    };
    gone.filter_map(to).collect()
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
    fn a_new_ticker_counts_as_another_company() {
        let before = [member("OLD", "1"), member("SAME", "2"), member("GONE", "3")];
        let now = [member("NEW", "1"), member("SAME", "2"), member("OTHER", "4")];
        assert_eq!(
            renamed(&before, &now, FRIDAY),
            [Rename {
                from: "OLD".into(),
                to: "NEW".into(),
                on: FRIDAY
            }]
        );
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
        collect(&Fake(&down), &store, &indexes, Timestamp::UNIX_EPOCH, MONDAY, "test").unwrap_err();

        let symbols = Symbols::read(&store, ["ETF".to_owned()].into(), MONDAY).unwrap();
        assert_eq!(symbols.listed, ["AAA".to_owned(), "ETF".to_owned()].into());
        assert_eq!(symbols.departed, ["LEFT".to_owned()].into());
    }
}

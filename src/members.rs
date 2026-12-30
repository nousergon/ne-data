//! Who is on our list today. Stocks join, leave and change their names on any day, and nothing else has to know:
//! the other jobs read the list anew each time.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{Timestamp, ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    config::{Index, Same},
    http::Ask,
    securities::Securities,
    sources::{fund, wikipedia},
    store::Store,
};

pub const FOLDER: &str = "members";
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
pub struct List {
    run: String,
    written_at: Timestamp,
    joined: Vec<String>,
    left: Vec<String>,
    without_sector: Vec<String>,
    pub members: Vec<Member>,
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
        let securities = Securities::read(store)?;
        let mut symbols = Self::lists(store, others, today)?;
        symbols.securities = securities;
        // A stock that has a new name isn't gone.
        let newest = &symbols.securities;
        symbols.departed.retain(|symbol| {
            !symbols.listed.contains(symbol) && newest.ticker(&newest.id(symbol, today), today) == *symbol
        });
        Ok(symbols)
    }

    /// Checks can still use the member lists when the register can't be read.
    pub fn lists(store: &Store, others: BTreeSet<String>, today: Date) -> Result<Self, String> {
        let mut symbols = Self {
            listed: others,
            ..Self::default()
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
        symbols.file = Some(format!("{FOLDER}/{}", files[files.len() - 1]));
        Ok(symbols)
    }
}

pub fn list(store: &Store, name: &str) -> Result<List, String> {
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
    let mut held = Securities::read(store)?;
    if held.join(same)? {
        held.write(store)?;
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
        // Read again, because the lists took a while and another run may have added to it.
        let mut register = Securities::read(store)?;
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
    use bytes::Bytes;
    use rust_xlsxwriter::Workbook;

    use super::*;
    use crate::{
        events::Events,
        fake::*,
        http::{Fault, Key},
    };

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

    fn noon(day: Date) -> Timestamp {
        day.at(12, 0, 0, 0).in_tz("UTC").unwrap().timestamp()
    }

    fn fund(day: &str, rows: &[(&str, &str, f64, &str, &str)]) -> Vec<u8> {
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        let header = ["Name", "Ticker", "Identifier", "SEDOL", "Weight", "Sector"];
        for (col, title) in header.into_iter().enumerate() {
            sheet.write_string(0, col as u16, title).unwrap();
        }
        sheet.write_string(1, 1, format!("As of {day}")).unwrap();
        for (row, (name, ticker, weight, identifier, sector)) in rows.iter().enumerate() {
            let row = row as u32 + 2;
            sheet.write_string(row, 0, *name).unwrap();
            sheet.write_string(row, 1, *ticker).unwrap();
            sheet.write_string(row, 2, *identifier).unwrap();
            sheet.write_string(row, 3, "-").unwrap();
            sheet.write_number(row, 4, *weight).unwrap();
            sheet.write_string(row, 5, *sector).unwrap();
        }
        workbook.save_to_buffer().unwrap()
    }

    struct Web(BTreeMap<String, Result<Vec<u8>, Fault>>);

    impl Web {
        fn new() -> Self {
            Self(BTreeMap::new())
        }

        fn with(mut self, url: &str, answer: Result<Vec<u8>, Fault>) -> Self {
            self.0.insert(url.to_owned(), answer);
            self
        }
    }

    impl Ask for Web {
        fn get(&self, _: &'static str, url: &str, _: Key) -> Result<Bytes, Fault> {
            self.0
                .get(url)
                .cloned()
                .unwrap_or(Err(Fault::Unknown("test")))
                .map(Into::into)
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
        let events = serde_json::json!({"OLD": held, "NEW": held, "TYPO": held});
        store.write("events.json", events.to_string().into()).unwrap();
        let config: crate::config::Config = toml::from_str(
            r#"
            store = ""
            symbols = ""
            history_start = "2016-01-01"
            [same]
            "NEW" = "OLD"
            "TYPO" = "OLD"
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
        let joined = serde_json::json!({
            "since": "2026-03-04", "dividends": {}, "splits": {}, "apart": {}, "joined": ["NEW"]
        });
        assert_eq!(
            serde_json::to_value(Events::read(&store, &register).unwrap()).unwrap(),
            serde_json::json!({"OLD": joined, "TYPO": held})
        );
        // A second run has no left id to join, and writes nothing.
        collect(&Fake(&down), &store, &indexes, &same, Timestamp::UNIX_EPOCH, "test").unwrap();
        assert_eq!(store.read("securities.json").unwrap().unwrap(), left);

        // A third company can take the ticker, but never the id or its saved history.
        register.see("NEW", &["CUSIP 3".into()], false, MONDAY).unwrap();
        assert_eq!(register.id("NEW", MONDAY), "NEW.2");
        assert!(!register.join(&same).unwrap());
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
    fn a_list_one_member_short_of_enough_is_accepted() {
        let list = |count| (0..count).map(|n| member(&n.to_string(), "")).collect::<Vec<_>>();
        assert!(usable(list(19), 20).is_ok());
        assert!(usable(list(18), 20).is_err());
    }

    #[test]
    fn an_underweight_first_list_is_accepted() {
        assert!(usable(vec![member("AAA", "1"), member("BBB", "2")], 0).is_err());
    }

    #[test]
    fn a_new_list_forgets_who_joined_or_left_or_loses_the_old_one() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let url = "https://example.test/fund.xlsx";
        let indexes = BTreeMap::from([(
            "invented".to_owned(),
            Index {
                fund: url.parse().unwrap(),
                sectors: None,
            },
        )]);
        let first = fund(
            "05-Mar-2026",
            &[
                ("Old Corp", "LEFT", 50.0, "I0000001", "-"),
                ("Stable Corp", "AAA", 50.0, "I0000002", "-"),
            ],
        );
        let ask = Web::new().with(url, Ok(first));
        collect(&ask, &store, &indexes, &Same::new(), noon(THURSDAY), "run-1").unwrap();

        let second = fund(
            "06-Mar-2026",
            &[
                ("Join Corp", "JOIN", 50.0, "I0000003", "-"),
                ("Stable Corp", "AAA", 50.0, "I0000002", "-"),
            ],
        );
        let ask = Web::new().with(url, Ok(second));
        collect(&ask, &store, &indexes, &Same::new(), noon(FRIDAY), "run-2").unwrap();

        let files = store.list(FOLDER).unwrap();
        assert_eq!(files.len(), 2);
        let older = list(&store, &files[0]).unwrap();
        assert_eq!(
            older
                .members
                .iter()
                .map(|member| member.symbol.as_str())
                .collect::<Vec<_>>(),
            ["AAA", "LEFT"]
        );
        let newest = list(&store, &files[1]).unwrap();
        assert_eq!(newest.joined, ["JOIN"]);
        assert_eq!(newest.left, ["LEFT"]);
        assert_eq!(
            newest
                .members
                .iter()
                .map(|member| member.symbol.as_str())
                .collect::<Vec<_>>(),
            ["AAA", "JOIN"]
        );

        let mut register = Securities::read(&store).unwrap();
        register
            .see("LEFT-NEW", &["CUSIP I0000001".into()], false, MONDAY)
            .unwrap();
        register
            .see("JOIN-NEW", &["CUSIP I0000003".into()], false, MONDAY)
            .unwrap();
        assert_eq!(register.id("LEFT-NEW", MONDAY), "LEFT");
        assert_eq!(register.id("JOIN-NEW", MONDAY), "JOIN");
    }

    #[test]
    fn a_down_fund_empties_its_index_or_takes_the_other_one_with_it() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let (first, second) = ("https://example.test/first.xlsx", "https://example.test/second.xlsx");
        let indexes = BTreeMap::from([
            (
                "first".to_owned(),
                Index {
                    fund: first.parse().unwrap(),
                    sectors: None,
                },
            ),
            (
                "second".to_owned(),
                Index {
                    fund: second.parse().unwrap(),
                    sectors: None,
                },
            ),
        ]);
        let run1 = Web::new()
            .with(
                first,
                Ok(fund(
                    "05-Mar-2026",
                    &[
                        ("First Old", "OLDA", 50.0, "I0000011", "-"),
                        ("First Keep", "KEEPA", 50.0, "I0000012", "-"),
                    ],
                )),
            )
            .with(
                second,
                Ok(fund(
                    "05-Mar-2026",
                    &[
                        ("Second Old", "OLDB", 50.0, "I0000021", "-"),
                        ("Second Keep", "KEEPB", 50.0, "I0000022", "-"),
                    ],
                )),
            );
        collect(&run1, &store, &indexes, &Same::new(), noon(THURSDAY), "run-1").unwrap();

        let run2 = Web::new()
            .with(
                first,
                Ok(fund(
                    "06-Mar-2026",
                    &[
                        ("First New", "NEWA", 50.0, "I0000013", "-"),
                        ("First Keep", "KEEPA", 50.0, "I0000012", "-"),
                    ],
                )),
            )
            .with(second, Err(Fault::Failed("the fund", "can't be reached".into())));
        let error = collect(&run2, &store, &indexes, &Same::new(), noon(FRIDAY), "run-2").unwrap_err();
        assert!(error.contains("second"), "{error}");

        let members = newest(&store).unwrap();
        let of = |index: &str| {
            members
                .iter()
                .filter(|member| member.index == index)
                .map(|member| member.symbol.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(of("first"), ["KEEPA", "NEWA"]);
        assert_eq!(of("second"), ["KEEPB", "OLDB"]);
    }

    #[test]
    fn a_stock_loses_its_sector_when_today_gives_none() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let (fund_url, wiki_url) = ("https://example.test/fund.xlsx", "https://example.test/wiki");
        let with_sectors = BTreeMap::from([(
            "invented".to_owned(),
            Index {
                fund: fund_url.parse().unwrap(),
                sectors: Some(wiki_url.parse().unwrap()),
            },
        )]);
        let page = "{| class=\"wikitable\"\n|-\n|| TEST\n|| [[Invented]]\n|| Information Technology \n|| Hardware\n|}";
        let run1 = Web::new()
            .with(
                fund_url,
                Ok(fund(
                    "05-Mar-2026",
                    &[("Invented Corp", "TEST", 100.0, "I0000031", "-")],
                )),
            )
            .with(wiki_url, Ok(page.as_bytes().to_vec()));
        collect(&run1, &store, &with_sectors, &Same::new(), noon(THURSDAY), "run-1").unwrap();

        let without_sectors = BTreeMap::from([(
            "invented".to_owned(),
            Index {
                fund: fund_url.parse().unwrap(),
                sectors: None,
            },
        )]);
        let run2 = Web::new().with(
            fund_url,
            Ok(fund(
                "06-Mar-2026",
                &[("Invented Corp", "TEST", 100.0, "I0000031", "-")],
            )),
        );
        collect(&run2, &store, &without_sectors, &Same::new(), noon(FRIDAY), "run-2").unwrap();

        let members = newest(&store).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].sector.as_deref(), Some("Information Technology"));
        assert_eq!(members[0].industry.as_deref(), Some("Hardware"));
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

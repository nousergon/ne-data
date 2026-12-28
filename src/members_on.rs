//! Who was on our list on a past day. Lists are never written over, so the last one written by the end of that day
//! in New York is the truth of that day. It only reads the store.

use jiff::civil::{Date, DateTime};
use tracing::info;

use crate::{
    members::{self, Member},
    store::Store,
};

/// The members of all indexes from the last list written on or before `day` in New York.
pub fn on(store: &Store, day: Date) -> Result<Vec<Member>, String> {
    let mut chosen = None;
    let mut first = None;
    // The store sorts names, so these UTC timestamps are in order.
    for name in store.list(members::FOLDER)? {
        let date = day_in_new_york(&name)?;
        first.get_or_insert(date);
        if date <= day {
            chosen = Some(name);
        }
    }
    let Some(name) = chosen else {
        return match first {
            Some(since) => Err(format!("no member list exists on {day}; lists exist since {since}")),
            None => Err("there are no member lists yet".into()),
        };
    };
    Ok(members::list(store, &name)?.members)
}

fn day_in_new_york(name: &str) -> Result<Date, String> {
    const FORMAT: &str = "%Y-%m-%dT%H%M%SZ.json";
    let invalid = || format!("invalid member list name: {}/{name}", members::FOLDER);
    let at = DateTime::strptime(FORMAT, name).map_err(|_| invalid())?;
    // strptime accepts short fields, but only fixed-width names sort by time.
    if at.year() < 0 || at.strftime(FORMAT).to_string() != name {
        return Err(invalid());
    }
    let utc = at.in_tz("UTC").map_err(|_| invalid())?;
    Ok(utc.in_tz("America/New_York").map_err(|e| e.to_string())?.date())
}

/// Prints one JSON line for each member of `day`.
pub fn run(store: &Store, day: Date) -> Result<(), String> {
    let members = on(store, day)?;
    info!(day = %day, members = members.len(), "members on");
    for member in &members {
        println!("{}", serde_json::to_string(member).map_err(|e| e.to_string())?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use serde_json::json;

    use super::*;
    use crate::{fake::*, store::Store};

    fn member(symbol: &str) -> Member {
        Member {
            symbol: symbol.into(),
            index: "big".into(),
            name: symbol.into(),
            sector: None,
            industry: None,
            weight: 5.0,
            as_of: THURSDAY,
            ids: vec![symbol.into()],
        }
    }

    fn write(store: &Store, at: &str, members: Vec<Member>) {
        let stamp: Timestamp = at.parse().unwrap();
        let list = json!({
            "run": "",
            "written_at": stamp,
            "joined": [],
            "left": [],
            "without_sector": [],
            "members": members,
        });
        let name = format!("members/{}.json", stamp.strftime("%Y-%m-%dT%H%M%SZ"));
        store.write(&name, list.to_string().into()).unwrap();
    }

    #[test]
    fn a_stock_that_failed_is_missing_from_the_past() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        write(&store, "2026-03-05T22:15:00Z", vec![member("AAA"), member("FAILED")]);
        write(&store, "2026-03-06T22:15:00Z", vec![member("AAA")]);

        let before = on(&store, THURSDAY).unwrap();
        assert_eq!(
            before.iter().map(|m| m.symbol.as_str()).collect::<Vec<_>>(),
            ["AAA", "FAILED"]
        );
        let after = on(&store, FRIDAY).unwrap();
        assert_eq!(after.iter().map(|m| m.symbol.as_str()).collect::<Vec<_>>(), ["AAA"]);
    }

    #[test]
    fn a_day_before_the_first_list_does_not_fall_back_to_a_later_one() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        write(&store, "2026-03-06T22:15:00Z", vec![member("AAA")]);
        let error = on(&store, THURSDAY).unwrap_err();
        assert!(error.contains("since 2026-03-06"), "{error}");
    }

    #[test]
    fn a_name_without_a_time_names_the_file() {
        for file in ["members/bad.json", "members/2026-03-06T22150Z.json"] {
            let folder = tempfile::tempdir().unwrap();
            let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
            store.write(file, "{}".into()).unwrap();
            let error = on(&store, THURSDAY).unwrap_err();
            assert!(error.contains(file), "{error}");
        }
    }

    #[test]
    fn the_end_of_the_day_is_in_new_york() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        store.write("members/2026-03-06T221500Z.json", "{}".into()).unwrap();
        write(&store, "2026-03-07T04:59:59Z", vec![member("LATE")]);
        store.write("members/2026-03-07T050000Z.json", "{}".into()).unwrap();
        assert_eq!(on(&store, FRIDAY).unwrap()[0].symbol, "LATE");
    }
}

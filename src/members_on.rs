//! Who was on our list on a past day. Lists are never written over, so the last one written by the end of that day
//! in New York is the truth of that day. It only reads the store.

use jiff::{
    Timestamp,
    civil::{Date, DateTime},
};
use tracing::info;

use crate::{
    members::{self, Member},
    store::Store,
};

/// The members of all indexes from the last list written on or before `day` in New York.
pub fn on(store: &Store, day: Date) -> Result<Vec<Member>, String> {
    let mut chosen: Option<(Timestamp, String)> = None;
    let mut first: Option<Timestamp> = None;
    for name in store.list(members::FOLDER)? {
        let list = members::list(store, &name)?;
        let stamp = written_at(&name, &list);
        first = Some(first.map_or(stamp, |old| old.min(stamp)));
        if stamp.in_tz("America/New_York").map_err(|e| e.to_string())?.date() <= day
            && chosen.as_ref().is_none_or(|(old, _)| stamp > *old)
        {
            chosen = Some((stamp, name));
        }
    }
    let Some((_, name)) = chosen else {
        return match first {
            Some(first) => {
                let since = first.in_tz("America/New_York").map_err(|e| e.to_string())?.date();
                Err(format!("no member list exists on {day}; lists exist since {since}"))
            }
            None => Err("there are no member lists yet".into()),
        };
    };
    Ok(members::list(store, &name)?.members)
}

/// The time in the name that a list was written, or its own when the name has no such time.
fn written_at(name: &str, list: &members::List) -> Timestamp {
    let stem = name.strip_suffix(".json").unwrap_or(name);
    if let Ok(at) = DateTime::strptime("%Y-%m-%dT%H%M%SZ", stem)
        && let Ok(at) = at.in_tz("UTC")
    {
        return at.timestamp();
    }
    if let Ok(day) = Date::strptime("%Y-%m-%d", stem)
        && let Ok(at) = day.at(23, 59, 59, 0).in_tz("America/New_York")
    {
        return at.timestamp();
    }
    list.written_at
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
    fn the_end_of_the_day_is_in_new_york() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        write(&store, "2026-03-07T04:30:00Z", vec![member("LATE")]);
        assert_eq!(on(&store, FRIDAY).unwrap().len(), 1);
    }
}

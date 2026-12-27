//! Is there a trading day without a price file? A holiday has no prices either, but its levels are missing too.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{ToSpan, civil::Date};

use super::Stored;
use crate::{bar::PriceFile, prices};

const FILE: &str = "levels.parquet";

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    let files = prices::files(stored.store)?;
    let (Some((first, _)), Some((last, _))) = (files.first(), files.last()) else {
        return Ok(Vec::new());
    };
    let held: BTreeSet<Date> = files.iter().map(|(day, _)| *day).collect();
    let rows = match stored.store.read(FILE)? {
        Some(file) => {
            PriceFile::from_parquet(file)
                .map_err(|e| format!("can't read {FILE}: {e}"))?
                .rows
        }
        None => return Ok(Vec::new()),
    };
    let mut levels: BTreeSet<&str> = BTreeSet::new();
    let mut on_day: BTreeMap<Date, BTreeSet<&str>> = BTreeMap::new();
    for (day, name) in rows.keys() {
        levels.insert(name);
        on_day.entry(*day).or_default().insert(name);
    }
    let mut problems = Vec::new();
    for day in first.series(1.day()).skip(1).take_while(|day| *day < *last) {
        if day.weekday().to_monday_one_offset() >= 6 || held.contains(&day) {
            continue;
        }
        // Some rates are published on holidays of the exchange, so one alone doesn't make a trading day.
        let found = on_day.get(&day).map_or(0, BTreeSet::len);
        if found > 0 && found * 2 >= levels.len() {
            problems.push(format!("no prices for {day}"));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::{super::tests::Desk, *};
    use crate::{
        bar::{About, Bar, PriceFile, Rows, Source},
        fake::*,
    };

    #[test]
    fn a_day_that_every_run_missed_looks_like_a_holiday() {
        let desk = Desk::new(&[]);
        let bar = |close| Bar {
            open: None,
            high: None,
            low: None,
            close,
            volume: None,
            vwap: None,
            dividend: None,
            source: Source::Fred,
        };
        let write = |name: &str, rows: Rows| {
            let file = PriceFile {
                rows,
                about: About::default(),
            }
            .to_parquet()
            .unwrap();
            desk.store.write(name, file).unwrap();
        };
        for day in [THURSDAY, MONDAY] {
            let rows = Rows::from([((day, "AAA".into()), bar(1.0))]);
            write(&format!("prices/{day}.parquet"), rows);
        }
        let levels = |friday: &[&str]| {
            let mut rows = Rows::new();
            for day in [THURSDAY, MONDAY] {
                for name in ["AAA", "BBB", "CCC", "DDD"] {
                    rows.insert((day, name.into()), bar(1.0));
                }
            }
            for name in friday {
                rows.insert((FRIDAY, (*name).into()), bar(1.0));
            }
            write(FILE, rows);
        };
        // No level has Friday, so it looks like a holiday.
        levels(&[]);
        assert!(desk.check(check, MONDAY).is_empty());
        // One rate on a holiday doesn't make it a trading day.
        levels(&["AAA"]);
        assert!(desk.check(check, MONDAY).is_empty());
        // Half of the levels have it, so the exchange was open.
        levels(&["AAA", "BBB"]);
        assert_eq!(desk.check(check, MONDAY), [format!("no prices for {FRIDAY}")]);
    }
}

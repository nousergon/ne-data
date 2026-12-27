//! Did we miss a weekday when more than half the configured levels had a value?

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::Date;

use super::Stored;
use crate::{bar::PriceFile, prices};

const FILE: &str = "levels.parquet";

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    let levels = &stored.config.levels;
    if levels.is_empty() {
        return Ok(Vec::new());
    }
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
    let mut on_day: BTreeMap<Date, usize> = BTreeMap::new();
    for (day, name) in rows.keys() {
        if first < day && day < last && levels.contains_key(name) {
            *on_day.entry(*day).or_default() += 1;
        }
    }
    let mut problems = Vec::new();
    for (day, found) in on_day {
        // Some rates are published on holidays of the exchange.
        if found * 2 > levels.len() && day.weekday().to_monday_one_offset() < 6 && !held.contains(&day) {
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
        config::Level,
        fake::*,
    };

    #[test]
    fn a_day_that_every_run_missed_looks_like_a_holiday() {
        let mut desk = Desk::new(&[]);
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
        desk.store.write(FILE, "broken".into()).unwrap();
        assert!(desk.check(check, MONDAY).is_empty());
        for name in ["AAA", "BBB", "CCC", "DDD"] {
            desk.config.levels.insert(
                name.into(),
                Level {
                    yahoo: None,
                    fred: None,
                },
            );
        }
        let levels = |friday: &[&str]| {
            let mut rows = Rows::from([((THURSDAY, "AAA".into()), bar(1.0))]);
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
        // A series no longer configured doesn't count.
        levels(&["AAA", "LEFT"]);
        assert!(desk.check(check, MONDAY).is_empty());
        // Two of four can be rates on a day the exchange was closed.
        levels(&["AAA", "BBB"]);
        assert!(desk.check(check, MONDAY).is_empty());
        // More than half have it, so the exchange was open.
        levels(&["AAA", "BBB", "CCC"]);
        assert_eq!(desk.check(check, MONDAY), [format!("no prices for {FRIDAY}")]);
    }
}

//! Did every index level and rate get a new number? One series can stop while the file stays new.

use std::collections::BTreeMap;

use jiff::civil::Date;

use super::{Stored, weekdays_before};
use crate::bar::PriceFile;

const FILE: &str = "levels.parquet";
const DAYS: usize = 5;

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    let levels = &stored.config.levels;
    if levels.is_empty() {
        return Ok(Vec::new());
    }
    let rows = match stored.store.read(FILE)? {
        Some(file) => {
            PriceFile::from_parquet(file)
                .map_err(|e| format!("can't read {FILE}: {e}"))?
                .rows
        }
        None => Default::default(),
    };
    let mut newest: BTreeMap<&str, Date> = BTreeMap::new();
    for (day, name) in rows.keys().rev() {
        if levels.contains_key(name) {
            newest.entry(name).or_insert(*day);
            if newest.len() == levels.len() {
                break;
            }
        }
    }
    let since = weekdays_before(stored.today, DAYS);
    let mut problems = Vec::new();
    for name in levels.keys() {
        match newest.get(name.as_str()) {
            None => problems.push(format!("{name} has no rows")),
            Some(day) if *day < since => problems.push(format!("{name} ends on {day}")),
            Some(_) => {}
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
    fn an_unused_levels_file_breaks_the_check() {
        let desk = Desk::new(&[]);
        desk.store.write(FILE, "broken".into()).unwrap();
        assert!(desk.check(check, MONDAY).is_empty());
    }

    #[test]
    fn one_rate_ends_and_the_file_looks_new() {
        let mut desk = Desk::new(&[]);
        for name in ["AAA", "BBB", "CCC", "DDD"] {
            desk.config.levels.insert(
                name.into(),
                Level {
                    yahoo: None,
                    fred: None,
                },
            );
        }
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
        let old = jiff::civil::date(2026, 2, 27);
        let cutoff = jiff::civil::date(2026, 3, 2);
        let rows = Rows::from([
            ((old, "AAA".into()), bar(1.0)),
            ((MONDAY, "AAA".into()), bar(2.0)),
            ((jiff::civil::date(2026, 2, 26), "BBB".into()), bar(3.0)),
            ((old, "BBB".into()), bar(4.0)),
            ((cutoff, "DDD".into()), bar(5.0)),
            ((old, "LEFT".into()), bar(6.0)),
        ]);
        let about = About {
            written_at: "2026-03-09T12:00:00Z".parse().unwrap(),
            ..About::default()
        };
        let file = PriceFile { rows, about }.to_parquet().unwrap();
        desk.store.write(FILE, file).unwrap();
        assert_eq!(desk.check(check, MONDAY), ["BBB ends on 2026-02-27", "CCC has no rows"]);
    }
}

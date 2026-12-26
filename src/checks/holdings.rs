//! Do the reports of the big holders still come? There are some on every day that has filings.

use jiff::ToSpan;

use super::{Stored, weekdays_before};
use crate::holdings;

const DAYS: usize = 3;

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    if stored.config.sec_contact_env.is_none() {
        return Ok(Vec::new());
    }
    let days = holdings::abouts(stored.store, stored.today.saturating_sub(30.days()))?;
    let since = weekdays_before(stored.today, DAYS);
    let mut problems = Vec::new();
    match days.last_key_value() {
        None => problems.push("no reports of big holders were ever collected".into()),
        Some((day, _)) if *day < since => {
            problems.push(format!("the newest reports of big holders are from {day}"));
        }
        Some(_) => {}
    }
    for (day, about) in days.range(..since) {
        let missing = about.as_ref().map_or(0, |about| about.missing.len());
        if missing > 0 {
            problems.push(format!("{missing} reports of big holders from {day} never came"));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::{super::tests::Desk, *};
    use crate::fake::*;

    #[test]
    fn reports_that_never_came_look_healthy() {
        let mut desk = Desk::new(&[]);
        desk.config.sec_contact_env = Some(String::new());
        assert_eq!(
            desk.check(check, MONDAY),
            ["no reports of big holders were ever collected"]
        );
        let about = holdings::About {
            missing: ["a".to_owned()].into(),
            ..Default::default()
        };
        let file = holdings::to_parquet(&Vec::new(), &about).unwrap();
        desk.store.write("holdings/2026-02-27.parquet", file).unwrap();
        assert_eq!(
            desk.check(check, MONDAY),
            [
                "the newest reports of big holders are from 2026-02-27",
                "1 reports of big holders from 2026-02-27 never came"
            ]
        );
    }
}

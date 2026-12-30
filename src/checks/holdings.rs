//! Do the reports of the big holders still come? There are some on every day that has filings.

use super::{Problem, Stored, weekdays_before};
use crate::holdings;

const DAYS: usize = 3;

pub fn check(stored: &Stored) -> Result<Vec<Problem>, String> {
    if stored.config.sec_contact_env.is_none() {
        return Ok(Vec::new());
    }
    let days = holdings::progress(stored.store)?.days;
    let since = weekdays_before(stored.today, DAYS);
    let mut problems = Vec::new();
    // A day that isn't loaded yet has no reports.
    match days.iter().rfind(|(_, state)| !state.failed) {
        None => problems.push("no reports of big holders were ever collected".into()),
        Some((day, _)) if *day < since => {
            problems.push(format!("the newest reports of big holders are from {day}"));
        }
        Some(_) => {}
    }
    for (day, state) in days.range(..since) {
        if state.failed {
            problems.push(format!("the reports of big holders from {day} can't be had"));
        }
        if state.missing.is_empty() {
            continue;
        }
        let missing = state.missing.len();
        problems.push(format!("{missing} reports of big holders from {day} never came"));
    }
    Ok(problems.into_iter().map(Problem::from).collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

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
        let day = json!({"reports": 5, "missing": ["a"]});
        let failed = json!({"reports": 0, "missing": [], "failed": true});
        let progress = json!({"run": "", "written_at": "2026-02-27T12:00:00Z", "days": {"2025-10-01": day,
            "2025-10-02": failed, "2026-02-27": {"reports": 5, "missing": []}, "2026-03-06": failed}});
        desk.store.write("holdings.json", progress.to_string().into()).unwrap();
        assert_eq!(
            desk.check(check, MONDAY),
            [
                "the newest reports of big holders are from 2026-02-27",
                "1 reports of big holders from 2025-10-01 never came",
                "the reports of big holders from 2025-10-02 can't be had"
            ]
        );
    }
}

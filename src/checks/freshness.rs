//! Did the jobs run at all? Then the newest table that readers get was published on the last weekday or later.

use super::{Stored, weekdays_before};
use crate::panel;

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    let Some((_, newest)) = panel::newest(stored.store)? else {
        return Ok(vec!["no table was ever published".into()]);
    };
    let published = newest
        .published_at
        .in_tz("America/New_York")
        .map_err(|e| e.to_string())?;
    let late = published.date() < weekdays_before(stored.today, 1);
    let problem = late.then(|| format!("the newest table is from {}", published.date()));
    Ok(problem.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{super::tests::Desk, *};
    use crate::fake::*;

    #[test]
    fn a_job_that_stopped_looks_healthy() {
        let desk = Desk::new(&[]);
        assert_eq!(desk.check(check, MONDAY), ["no table was ever published"]);
        let evening = THURSDAY.at(23, 0, 0, 0).in_tz("America/New_York").unwrap().timestamp();
        let record = json!({"version": 1, "day": THURSDAY, "run": "", "published_at": evening,
            "prices": "", "adjustments": "", "members": null, "rows": 1});
        desk.store
            .write("panel/published/00000001.json", record.to_string().into())
            .unwrap();
        assert!(desk.check(check, FRIDAY).is_empty());
        assert_eq!(
            desk.check(check, MONDAY),
            [format!("the newest table is from {THURSDAY}")]
        );
    }
}

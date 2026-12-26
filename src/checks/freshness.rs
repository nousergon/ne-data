//! Did all jobs run? Then the newest table was published on the last weekday or later, and its last day is new too.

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
    let late = late.then(|| format!("the newest table is from {}", published.date()));
    // The last weekday may have been a holiday.
    let old = newest.day < weekdays_before(stored.today, 2);
    let old = old.then(|| format!("the newest table ends on {}", newest.day));
    Ok(late.into_iter().chain(old).collect())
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
            "prices": "", "adjustments": "", "contributions": "", "members": null, "rows": 1});
        desk.store
            .write("panel/published/00000001.json", record.to_string().into())
            .unwrap();
        assert!(desk.check(check, FRIDAY).is_empty());
        assert_eq!(
            desk.check(check, MONDAY),
            [format!("the newest table is from {THURSDAY}")]
        );
        // The table is made anew each day, but the prices stopped.
        let record = json!({"version": 1, "day": WEDNESDAY, "run": "", "published_at": "2026-03-09T12:00:00Z",
            "prices": "", "adjustments": "", "contributions": "", "members": null, "rows": 1});
        desk.store
            .write("panel/published/00000002.json", record.to_string().into())
            .unwrap();
        assert_eq!(
            desk.check(check, MONDAY),
            [format!("the newest table ends on {WEDNESDAY}")]
        );
    }
}

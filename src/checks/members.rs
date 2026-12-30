//! Is the list of each index whole and new? If it can't be had, the last one stays in use. That is right for a few
//! days, and then new members are missed.

use super::{Problem, Stored, weekdays_before};
use crate::members;

const DAYS: usize = 5;

pub fn check(stored: &Stored) -> Result<Vec<Problem>, String> {
    let members = members::newest(stored.store)?;
    let since = weekdays_before(stored.today, DAYS);
    let mut problems = Vec::new();
    for index in stored.config.indexes.keys() {
        let ours = members.iter().filter(|member| member.index == *index);
        match ours.clone().map(|member| member.as_of).max() {
            None => problems.push(format!("{index} has no members")),
            Some(day) if day < since => problems.push(format!("the list of {index} is from {day}")),
            Some(_) => {}
        }
        let weight: f64 = ours.map(|member| member.weight).sum();
        if weight > 0.0 && !(95.0..=101.0).contains(&weight) {
            problems.push(format!("the weights in {index} add up to {weight:.1}%"));
        }
    }
    Ok(problems.into_iter().map(Problem::from).collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{super::tests::Desk, *};
    use crate::{config::Index, fake::*};

    #[test]
    fn a_list_that_stopped_changing_looks_healthy() {
        let mut desk = Desk::new(&[]);
        for index in ["big", "small"] {
            let fund = "https://example.com/".parse().unwrap();
            desk.config.indexes.insert(index.into(), Index { fund, sectors: None });
        }
        let member = |weight: f64| {
            json!({"symbol": "AAA", "index": "big", "name": "", "sector": null, "industry": null,
                "weight": weight, "as_of": WEDNESDAY, "ids": []})
        };
        let list = json!({"run": "", "written_at": "2026-03-05T12:00:00Z", "joined": [], "left": [],
            "without_sector": [], "members": [member(50.0), member(30.0)]});
        desk.store
            .write("members/2026-03-05T120000Z.json", list.to_string().into())
            .unwrap();
        let light = "the weights in big add up to 80.0%";
        assert_eq!(desk.check(check, MONDAY), [light, "small has no members"]);
        let old = format!("the list of big is from {WEDNESDAY}");
        let friday = FRIDAY.saturating_add(jiff::Span::new().days(7));
        assert_eq!(desk.check(check, friday), [old.as_str(), light, "small has no members"]);
    }
}

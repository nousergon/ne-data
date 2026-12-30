//! Does the news still come, and from every source? There is some on every day, also on a Sunday.

use jiff::ToSpan;

use super::{Problem, Stored};
use crate::news;

/// How long a source may be down, in days.
const PATIENCE: i64 = 2;

pub fn check(stored: &Stored) -> Result<Vec<Problem>, String> {
    if stored.config.news.is_empty() && stored.config.portfolio.is_none() {
        return Ok(Vec::new());
    }
    let Some(news) = news::newest(stored.store)? else {
        return Ok(vec!["no news was ever collected".into()]);
    };
    let mut problems = Vec::new();
    if news.date < stored.today.saturating_sub(1.day()) {
        problems.push(format!("the newest news is from {}", news.date));
    }
    let since = stored.today.saturating_sub(PATIENCE.days());
    let failing = news.failing.iter().filter(|(_, first)| **first < since);
    problems.extend(failing.map(|(source, first)| format!("no news from {source} since {first}")));
    Ok(problems.into_iter().map(Problem::from).collect())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{super::tests::Desk, *};
    use crate::fake::*;

    #[test]
    fn old_news_looks_new() {
        let mut desk = Desk::new(&[]);
        assert!(desk.check(check, MONDAY).is_empty());
        desk.config.news.insert("tech".into(), BTreeMap::new());
        assert_eq!(desk.check(check, MONDAY), ["no news was ever collected"]);
        let news = json!({"schema_version": 1, "run": "", "date": FRIDAY, "generated_at": "2026-03-06T12:00:00Z",
            "failing": {"One": FRIDAY, "Two": MONDAY}, "sections": {}});
        desk.store.write("news.json", news.to_string().into()).unwrap();
        assert_eq!(
            desk.check(check, MONDAY),
            [
                "the newest news is from 2026-03-06",
                "no news from One since 2026-03-06"
            ]
        );
    }
}

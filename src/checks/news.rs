//! Does the news still come? There is some on every day, also on a Sunday.

use jiff::ToSpan;

use super::Stored;
use crate::news;

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    if stored.config.news.is_empty() {
        return Ok(Vec::new());
    }
    Ok(match news::newest(stored.store)? {
        None => vec!["no news was ever collected".into()],
        Some(news) if news.date < stored.today.saturating_sub(1.day()) => {
            vec![format!("the newest news is from {}", news.date)]
        }
        Some(_) => Vec::new(),
    })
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
        let news = json!({"schema_version": 1, "run": "", "date": FRIDAY, "generated_at": "2026-03-06T12:00:00Z", "sections": {}});
        desk.store.write("news.json", news.to_string().into()).unwrap();
        assert_eq!(desk.check(check, MONDAY), ["the newest news is from 2026-03-06"]);
    }
}

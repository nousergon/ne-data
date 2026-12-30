//! Does the register give one ticker or identifier to two securities? A vendor's identifiers can contradict each
//! other, and readers would get two rows for one ticker.

use std::collections::BTreeMap;

use super::{Problem, Stored};

pub fn check(stored: &Stored) -> Result<Vec<Problem>, String> {
    let mut tickers = BTreeMap::new();
    let mut identifiers = BTreeMap::new();
    for security in stored.register()?.entries() {
        if let Some((since, ticker)) = security.tickers.last_key_value() {
            tickers
                .entry((ticker, since))
                .or_insert_with(Vec::new)
                .push(security.id.as_str());
        }
        for identifier in security.identifiers.keys() {
            identifiers
                .entry(identifier)
                .or_insert_with(Vec::new)
                .push(security.id.as_str());
        }
    }
    let mut problems = Vec::new();
    for ((ticker, _), ids) in tickers {
        if ids.len() > 1 {
            problems.push(format!("{ticker} is the newest ticker of {}", ids.join(" and ")).into());
        }
    }
    for (identifier, ids) in identifiers {
        if ids.len() > 1 {
            problems.push(format!("{identifier} is held by {}", ids.join(" and ")).into());
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{super::tests::Desk, *};
    use crate::fake::*;

    #[test]
    fn one_ticker_belongs_to_two_companies() {
        let desk = Desk::new(&[]);
        assert!(desk.check(check, MONDAY).is_empty());
        let register = json!([
            {
                "id": "AAA",
                "tickers": {"2026-03-04": "OLD", "2026-03-06": "SAME"},
                "identifiers": {"CUSIP 1": "2026-03-04"}
            },
            {
                "id": "BBB",
                "tickers": {"2026-03-06": "SAME"},
                "identifiers": {"CUSIP 1": "2026-03-06"}
            },
            {
                "id": "CCC",
                "tickers": {"2026-03-09": "OLD"},
                "identifiers": {"CUSIP 2": "2026-03-09"}
            },
            {
                "id": "DDD",
                "tickers": {"2026-03-06": "GONE"},
                "identifiers": {"CUSIP 3": "2026-03-06"}
            },
            {
                "id": "EEE",
                "tickers": {"2026-03-09": "GONE"},
                "identifiers": {"CUSIP 4": "2026-03-09"}
            }
        ]);
        desk.store
            .write("securities.json", register.to_string().into())
            .unwrap();
        assert_eq!(
            desk.check(check, MONDAY),
            [
                "SAME is the newest ticker of AAA and BBB",
                "CUSIP 1 is held by AAA and BBB"
            ]
        );
    }
}

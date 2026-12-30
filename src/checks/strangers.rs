//! Are some of a stock's prices another company's? Tickers are used again, and then Polygon and Yahoo mean two companies.

use super::{Problem, Stored};
use crate::events::Events;

pub fn check(stored: &Stored) -> Result<Vec<Problem>, String> {
    let events = Events::read(stored.store, stored.register()?)?;
    let problem = |id: &String, first: String, count: usize| {
        format!("Polygon's prices of {id} are another company's than Yahoo's on {count} days from {first}")
    };
    let apart = events.apart();
    Ok(apart
        .filter_map(|(id, days)| Some(problem(id, days.keys().next()?.to_string(), days.len())))
        .map(Problem::from)
        .collect())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{super::tests::Desk, *};
    use crate::{
        bar::{Bar, Source},
        fake::*,
        sources::yahoo,
        splits::Split,
    };

    #[test]
    fn another_companys_prices_look_healthy() {
        let desk = Desk::new(&[]);
        let days = |closes: [f64; 3]| {
            let bar = |close| Bar {
                open: None,
                high: None,
                low: None,
                close,
                volume: None,
                vwap: None,
                dividend: None,
                source: Source::Polygon,
            };
            [THURSDAY, FRIDAY, MONDAY]
                .into_iter()
                .zip(closes.map(bar))
                .collect::<BTreeMap<_, _>>()
        };
        let answers = |_: &str| {
            Ok(yahoo_answer(
                &[(THURSDAY, 50.0), (FRIDAY, 51.0), (MONDAY, 52.0)],
                json!({}),
            ))
        };
        let mut events = Events::default();
        let mut add = |id, closes, splits: &[_]| {
            let found = yahoo::bars(&Fake(&answers), id, THURSDAY, MONDAY);
            events
                .add(id, &days(closes), &splits.iter().copied().collect(), found)
                .unwrap();
        };
        add("SAME", [50.1, 51.0, 52.0], &[]);
        // Yahoo has taken it out and doesn't name it.
        add("SPLIT", [100.0, 102.0, 52.0], &[(MONDAY, Split { from: 1.0, to: 2.0 })]);
        add("OTHER", [10.0, 10.1, 52.0], &[]);
        events.write(&desk.store).unwrap();
        let problem = "Polygon's prices of OTHER are another company's than Yahoo's on 2 days from 2026-03-05";
        assert_eq!(desk.check(check, MONDAY), [problem]);
        // The old prices were repaired since, and Yahoo is asked only about the last days.
        let last = |_: &str| Ok(yahoo_answer(&[(MONDAY, 52.0)], json!({})));
        let found = yahoo::bars(&Fake(&last), "OTHER", MONDAY, MONDAY);
        events
            .add("OTHER", &days([50.0, 51.0, 52.0]), &BTreeMap::new(), found)
            .unwrap();
        events.write(&desk.store).unwrap();
        assert!(desk.check(check, MONDAY).is_empty());
    }
}

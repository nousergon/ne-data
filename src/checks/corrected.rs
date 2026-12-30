//! Did a vendor replace a settled price by one that is far from it? The newest one counts, but one of them is wrong.

use jiff::ToSpan;

use super::{Problem, Stored};
use crate::prices;

/// For so many days after the correction somebody can look.
const RECENT: i64 = 5;

pub fn check(stored: &Stored) -> Result<Vec<Problem>, String> {
    let since = stored.today.saturating_sub(RECENT.days());
    let mut problems = Vec::new();
    for (day, file) in prices::files(stored.store)? {
        for (symbol, _) in file.about.corrected.iter().filter(|(_, seen)| **seen >= since) {
            problems.push(Problem::at(
                symbol,
                Some(day),
                format!("the settled price of {symbol} on {day} was replaced by one more than 5% away"),
            ));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::{super::tests::Desk, *};
    use crate::{
        bar::{About, Bar, PriceFile, Rows, Source},
        fake::*,
    };

    #[test]
    fn a_large_correction_goes_unseen_or_stays_for_ever() {
        let desk = Desk::new(&[]);
        let bar = Bar {
            open: None,
            high: None,
            low: None,
            close: 1.0,
            volume: None,
            vwap: None,
            dividend: None,
            source: Source::Polygon,
        };
        // A late price of another symbol had the older file written again.
        for (day, seen) in [(WEDNESDAY, WEDNESDAY), (THURSDAY, MONDAY)] {
            let about = About {
                written_at: MONDAY.in_tz("America/New_York").unwrap().timestamp(),
                corrected: [("AAA".into(), seen)].into(),
                ..About::default()
            };
            let rows = Rows::from([((day, "AAA".to_owned()), bar.clone())]);
            let file = PriceFile { rows, about }.to_parquet().unwrap();
            desk.store.write(&prices::file_name(day), file).unwrap();
        }
        let problem = "the settled price of AAA on 2026-03-05 was replaced by one more than 5% away";
        assert_eq!(desk.check(check, WEDNESDAY.saturating_add(6.days())), [problem]);
    }
}

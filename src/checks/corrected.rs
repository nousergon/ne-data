//! Did a vendor replace a settled price by one that is far from it? The newest one counts, but one of them is wrong.

use jiff::ToSpan;

use super::Stored;
use crate::prices;

/// For so many days after the correction somebody can look.
const RECENT: i64 = 5;

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    let since = stored.today.saturating_sub(RECENT.days());
    let mut problems = Vec::new();
    for (day, file) in prices::files(stored.store)? {
        let written = file
            .about
            .written_at
            .in_tz("America/New_York")
            .map_err(|e| e.to_string())?;
        if written.date() >= since {
            let problem =
                |symbol| format!("the settled price of {symbol} on {day} was replaced by one more than 5% away");
            problems.extend(file.about.corrected.iter().map(problem));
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
    fn a_large_correction_goes_unseen() {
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
        for (day, written) in [(WEDNESDAY, WEDNESDAY), (THURSDAY, MONDAY)] {
            let about = About {
                written_at: written.at(12, 0, 0, 0).in_tz("America/New_York").unwrap().timestamp(),
                corrected: vec!["AAA".into()],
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

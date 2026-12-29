//! Is the list of delisted stocks new? For a few days a failed answer is normal; after that we miss stocks that left.

use jiff::ToSpan;

use super::Stored;
use crate::delisted::Delisted;

/// A failed answer is normal for a few days.
const RECENT: i64 = 5;

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    let mut problems = Vec::new();
    let newest = stored.today.saturating_sub(RECENT.days());
    if let Some(day) = Delisted::read(stored.store)?.through().filter(|day| *day < newest) {
        problems.push(format!("the list of delisted stocks is from {day}"));
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{super::tests::Desk, *};
    use crate::fake::*;

    #[test]
    fn a_list_of_delisted_stocks_that_stopped_looks_new() {
        let desk = Desk::new(&[]);
        assert!(desk.check(check, MONDAY).is_empty());
        for (day, problems) in [
            (MONDAY.saturating_sub(5.days()), 0),
            (MONDAY.saturating_sub(6.days()), 1),
        ] {
            let list = json!({"through": day, "by_symbol": {}});
            desk.store.write("delisted.json", list.to_string().into()).unwrap();
            assert_eq!(desk.check(check, MONDAY).len(), problems);
        }
    }
}

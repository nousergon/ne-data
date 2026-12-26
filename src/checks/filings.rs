//! Do the companies' filings still come? The SEC's list of a day can be missing, on a holiday for example, and a
//! number can come a day after its filing. Longer than that, something is broken.

use jiff::ToSpan;

use super::{Stored, weekdays_before};
use crate::filings;

const DAYS: usize = 3;
/// A company reports each quarter, and has more time for the one that ends its year. One from abroad may report once
/// a year.
const QUARTER: i64 = 130;
const YEAR: i64 = 400;

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    if stored.config.sec_contact_env.is_none() {
        return Ok(Vec::new());
    }
    let progress = filings::progress(stored.store)?;
    let since = weekdays_before(stored.today, DAYS);
    let mut problems = Vec::new();
    match progress.read.last() {
        None => problems.push("no list of filings was ever read".into()),
        Some(day) if *day < since => problems.push(format!("the newest list of filings is from {day}")),
        Some(_) => {}
    }
    let unread = progress.unread.range(..since);
    problems.extend(unread.map(|day| format!("the list of filings of {day} can't be had")));
    let late = progress.waiting.iter().filter(|(_, filing)| filing.listed < since);
    problems.extend(late.map(|(accession, filing)| {
        format!(
            "the numbers of {} {accession} of company {} are late",
            filing.form, filing.company
        )
    }));
    let unknown = progress.without_company.iter();
    problems.extend(unknown.map(|symbol| format!("the SEC names no company for {symbol}")));
    let failing = progress.failing.iter().filter(|(_, first)| **first < since);
    problems
        .extend(failing.map(|(company, first)| format!("the filings of company {company} can't be had since {first}")));
    for symbol in &stored.symbols.listed {
        let member = stored.symbols.securities.company(symbol, stored.today);
        let company = member
            .map(|(_, company)| company)
            .or(progress.others.get(symbol).copied());
        let newest = company.and_then(|company| progress.newest.get(&company));
        // A stock on one's own list can be a fund, which has no reports.
        let new = member.is_none_or(|(since, _)| since >= stored.today.saturating_sub(QUARTER.days()));
        if newest.is_none() && !new {
            problems.push(format!("there is no report of {symbol}"));
        }
        if let Some(newest) = newest {
            let abroad = ["20-F", "40-F", "6-K"].contains(&newest.form.trim_end_matches("/A"));
            let patience = if abroad { YEAR } else { QUARTER };
            if newest.filed < stored.today.saturating_sub(patience.days()) {
                problems.push(format!("the newest report of {symbol} is from {}", newest.filed));
            }
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{super::tests::Desk, *};
    use crate::{fake::*, securities::Securities};

    #[test]
    fn a_company_without_new_reports_looks_healthy() {
        let mut desk = Desk::new(&["AAA", "BBB"]);
        assert!(desk.check(check, MONDAY).is_empty());
        desk.config.sec_contact_env = Some(String::new());
        assert_eq!(desk.check(check, MONDAY), ["no list of filings was ever read"]);
        let mut register = Securities::default();
        for (symbol, company) in [("AAA", 1), ("BBB", 2)] {
            register.see(symbol, &[], false, WEDNESDAY).unwrap();
            register.belongs(symbol, company, WEDNESDAY);
        }
        desk.symbols.securities = register;
        let old = json!({"filed": "2025-10-01", "form": "10-Q"});
        let abroad = json!({"filed": "2025-10-01", "form": "20-F"});
        let waiting = json!({"a": {"company": 1, "form": "10-Q", "listed": "2026-02-27"}});
        let progress = json!({"run": "", "written_at": "2026-03-09T12:00:00Z", "read": [FRIDAY], "waiting": waiting,
            "newest": {"1": old, "2": abroad}, "without_company": ["CCC"],
            "unread": ["2026-02-26", FRIDAY], "failing": {"3": "2026-02-27", "4": FRIDAY}});
        desk.store.write("filings.json", progress.to_string().into()).unwrap();
        assert_eq!(
            desk.check(check, MONDAY),
            [
                "the list of filings of 2026-02-26 can't be had",
                "the numbers of 10-Q a of company 1 are late",
                "the SEC names no company for CCC",
                "the filings of company 3 can't be had since 2026-02-27",
                "the newest report of AAA is from 2025-10-01"
            ]
        );
    }
}

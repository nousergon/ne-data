//! Do the companies' filings still come? The SEC's list of a day can be missing, on a holiday for example, and a
//! number can come a day after its filing. Longer than that, something is broken.

use std::collections::BTreeSet;

use jiff::ToSpan;

use super::{Problem, Stored, weekdays_before};
use crate::{filings, members};

const DAYS: usize = 3;
/// A company reports each quarter, and has more time for the one that ends its year. One from abroad may report once
/// a year.
const QUARTER: i64 = 130;
const YEAR: i64 = 400;

pub fn check(stored: &Stored) -> Result<Vec<Problem>, String> {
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
    for (company, state) in &progress.companies {
        let late = state.waiting.iter().filter(|(_, report)| report.listed < since);
        problems.extend(late.map(|(accession, report)| {
            format!(
                "the numbers of {} {accession} of company {company} are late",
                report.form
            )
        }));
        if let Some(first) = state.failing.filter(|first| *first < since) {
            problems.push(format!("the filings of company {company} can't be had since {first}"));
        }
    }
    // Any member of an index reports to the SEC. A stock on one's own list needn't.
    let members: BTreeSet<String> = members::newest(stored.store)?.into_iter().map(|m| m.symbol).collect();
    let unknown = progress.without_company.intersection(&members);
    problems.extend(unknown.map(|symbol| format!("the SEC names no company for {symbol}")));
    let mut problems: Vec<_> = problems.into_iter().map(Problem::from).collect();
    let register = match stored.register() {
        Ok(register) => register,
        Err(error) => {
            problems.push(error.into());
            return Ok(problems);
        }
    };
    for symbol in stored.listed {
        let member = register.company(symbol, stored.today);
        let company = member
            .map(|(_, company)| company)
            .or(progress.others.get(symbol).copied());
        let newest = company.and_then(|company| progress.companies.get(&company)?.newest.as_ref());
        // A stock on one's own list can be a fund, which has no reports.
        let new = member.is_none_or(|(since, _)| since >= stored.today.saturating_sub(QUARTER.days()));
        if newest.is_none() && !new {
            problems.push(Problem::at(symbol, None, format!("there is no report of {symbol}")));
        }
        if let Some(newest) = newest {
            let abroad = ["20-F", "40-F", "6-K"].contains(&newest.form.trim_end_matches("/A"));
            let patience = if abroad { YEAR } else { QUARTER };
            if newest.filed < stored.today.saturating_sub(patience.days()) {
                problems.push(Problem::at(
                    symbol,
                    Some(newest.filed),
                    format!("the newest report of {symbol} is from {}", newest.filed),
                ));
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
    fn a_missing_report_gets_a_made_up_day() {
        let mut desk = Desk::new(&["QNOFX"]);
        desk.config.sec_contact_env = Some(String::new());
        let since = MONDAY.saturating_sub(200.days());
        let mut register = Securities::default();
        register.see("QNOFX", &[], false, since).unwrap();
        register.belongs("QNOFX", 1, since);
        register.write(&desk.store).unwrap();
        let list = json!({"by_symbol": {"QNOFX": [{"day": FRIDAY}, {"day": since}]}});
        desk.store.write("delisted.json", list.to_string().into()).unwrap();

        let lines = desk.warnings("filings", check, MONDAY);
        let report = lines.last().unwrap();
        assert_eq!(report["problem"], "there is no report of QNOFX");
        assert_eq!(report["symbol"], "QNOFX");
        assert!(report.get("day").is_none());
        let evidence: serde_json::Value = serde_json::from_str(report["evidence"].as_str().unwrap()).unwrap();
        assert_eq!(evidence["delisted"], json!([{"day": FRIDAY, "name": null}]));
    }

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
        register.write(&desk.store).unwrap();
        let old = json!({"filed": "2025-10-01", "form": "10-Q"});
        let abroad = json!({"filed": "2025-10-01", "form": "20-F"});
        let companies = json!({
            "1": {"newest": old, "waiting": {"a": {"form": "10-Q", "listed": "2026-02-27"}}},
            "2": {"newest": abroad}, "3": {"newest": null, "failing": "2026-02-27"},
            "4": {"newest": null, "failing": FRIDAY}});
        let progress = json!({"run": "", "written_at": "2026-03-09T12:00:00Z", "since": "2026-02-01", "read": [FRIDAY],
            "unread": ["2026-02-26", FRIDAY], "companies": companies, "others": {}, "without_company": ["CCC", "OWN"]});
        let member = json!({"symbol": "CCC", "index": "big", "name": "", "sector": null, "industry": null,
            "weight": 1.0, "as_of": FRIDAY, "ids": []});
        let members = json!({"run": "", "written_at": "2026-03-09T12:00:00Z", "joined": [], "left": [],
            "without_sector": [], "members": [member]});
        desk.store
            .write("members/2026-03-09T120000Z.json", members.to_string().into())
            .unwrap();
        desk.store.write("filings.json", progress.to_string().into()).unwrap();
        assert_eq!(
            desk.check(check, MONDAY),
            [
                "the list of filings of 2026-02-26 can't be had",
                "the numbers of 10-Q a of company 1 are late",
                "the filings of company 3 can't be had since 2026-02-27",
                "the SEC names no company for CCC",
                "the newest report of AAA is from 2025-10-01"
            ]
        );
    }
}

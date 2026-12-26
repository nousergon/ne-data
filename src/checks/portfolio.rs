//! Does everything that somebody holds or watches still get prices?

use jiff::civil::Date;

use super::{Stored, weekdays_before};
use crate::{portfolio, quotes};

/// Exchanges abroad have other holidays than ours, and some are closed for a week.
const DAYS: usize = 7;
/// How many weekdays a symbol may have trouble before somebody has to look.
const PATIENCE: usize = 3;

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    if stored.config.portfolio.is_none() {
        return Ok(Vec::new());
    }
    let Some(overview) = portfolio::overview(stored.store)? else {
        return Ok(vec!["the portfolio's prices were never collected".into()]);
    };
    let mut problems = Vec::new();
    let mut written = vec![("prices", overview.written_at)];
    match quotes::newest(stored.store)? {
        Some(quotes) => written.push(("quotes", quotes.written_at)),
        None => problems.push("the portfolio's quotes were never collected".into()),
    }
    for (what, at) in written {
        let day = at.in_tz("America/New_York").map_err(|e| e.to_string())?.date();
        if day < weekdays_before(stored.today, 1) {
            problems.push(format!("the portfolio's newest {what} are from {day}"));
        }
    }
    let since = weekdays_before(stored.today, PATIENCE);
    for (symbol, entry) in &overview.symbols {
        if let Some((first, problem)) = entry
            .failing
            .zip(entry.problem.as_ref())
            .filter(|(first, _)| *first < since)
        {
            problems.push(format!("{symbol}, since {first}: {problem}"));
        }
    }
    let since = weekdays_before(stored.today, DAYS);
    let symbols = overview.symbols.iter().map(|(symbol, entry)| (symbol, entry.last));
    let rates = overview.rates.iter().map(|(currency, last)| (currency, *last));
    for (name, last) in symbols
        .chain(rates)
        .filter(|(_, last)| last.is_none_or(|last| last < since))
    {
        let last = last.map_or("never".into(), |last: Date| last.to_string());
        problems.push(format!("the last price of {name}: {last}"));
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{super::tests::Desk, *};
    use crate::fake::*;

    #[test]
    fn a_holding_without_prices_looks_healthy() {
        let mut desk = Desk::new(&[]);
        assert!(desk.check(check, MONDAY).is_empty());
        desk.config.portfolio = Some(String::new());
        assert_eq!(
            desk.check(check, MONDAY),
            ["the portfolio's prices were never collected"]
        );
        let entry = |last: Option<Date>| json!({"currency": null, "last": last, "asked": null});
        let unpaid = json!({"last": FRIDAY, "problem": "no new dividends", "failing": "2026-02-27"});
        let overview = json!({"run": "", "written_at": "2026-03-05T12:00:00Z",
            "symbols": {"AAA": entry(Some(THURSDAY)), "BBB": entry(None), "CCC": unpaid}, "rates": {"CHF": "2026-02-20"}});
        desk.store.write("portfolio.json", overview.to_string().into()).unwrap();
        assert_eq!(
            desk.check(check, MONDAY),
            [
                "the portfolio's quotes were never collected",
                "the portfolio's newest prices are from 2026-03-05",
                "CCC, since 2026-02-27: no new dividends",
                "the last price of BBB: never",
                "the last price of CHF: 2026-02-20"
            ]
        );
    }
}

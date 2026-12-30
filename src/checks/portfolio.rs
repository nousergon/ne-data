//! Does everything that somebody holds or watches still get prices?

use jiff::civil::Date;

use super::{Problem, Stored, weekdays_before};
use crate::{portfolio, quotes};

/// Exchanges abroad have other holidays than ours, and some are closed for a week.
const DAYS: usize = 7;
/// How many weekdays a symbol may have trouble before somebody has to look.
const PATIENCE: usize = 3;

pub fn check(stored: &Stored) -> Result<Vec<Problem>, String> {
    if stored.config.portfolio.is_none() {
        return Ok(Vec::new());
    }
    let Some(overview) = portfolio::overview(stored.store)? else {
        return Ok(vec!["the portfolio's prices were never collected".into()]);
    };
    let mut problems = Vec::new();
    let quotes = match quotes::newest(stored.store)? {
        Some(quotes) => Some(quotes),
        None => {
            problems.push("the portfolio's quotes were never collected".into());
            None
        }
    };
    let day = overview
        .written_at
        .in_tz("America/New_York")
        .map_err(|e| e.to_string())?
        .date();
    if day < weekdays_before(stored.today, 1) {
        problems.push(format!("the portfolio's newest prices are from {day}"));
    }
    if let Some(quotes) = quotes {
        // A holiday is no exception: the job runs every weekday and writes the same prices again.
        let cutoff = weekdays_before(stored.today, 1)
            .at(16, 0, 0, 0)
            .in_tz("America/New_York")
            .map_err(|e| e.to_string())?
            .timestamp();
        if quotes.written_at < cutoff {
            let at = quotes.written_at.in_tz("America/New_York").map_err(|e| e.to_string())?;
            problems.push(format!(
                "the portfolio's quotes stopped at {} in New York",
                at.strftime("%Y-%m-%d %H:%M")
            ));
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
    Ok(problems.into_iter().map(Problem::from).collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{super::tests::Desk, *};
    use crate::fake::*;

    #[test]
    fn quotes_that_stopped_in_the_morning_look_new() {
        let mut desk = Desk::new(&[]);
        desk.config.portfolio = Some(String::new());
        let at = |day: Date, hour: i8, minute: i8| {
            day.at(hour, minute, 0, 0)
                .in_tz("America/New_York")
                .unwrap()
                .timestamp()
        };
        let check_at = |quotes_at, today: Date| {
            let overview = json!({"run": "", "written_at": today.at(12, 0, 0, 0).in_tz("UTC").unwrap().timestamp(),
                "symbols": {}, "rates": {}});
            desk.store.write("portfolio.json", overview.to_string().into()).unwrap();
            let quotes = json!({"run": "", "written_at": quotes_at, "quotes": {}, "missing": []});
            desk.store.write("quotes.json", quotes.to_string().into()).unwrap();
            desk.check(check, today)
        };
        // Winter time: Friday morning is old on Monday, Friday's close and Monday morning are not.
        assert_eq!(
            check_at(at(FRIDAY, 9, 35), MONDAY),
            [format!("the portfolio's quotes stopped at {FRIDAY} 09:35 in New York")]
        );
        assert_eq!(
            check_at(at(FRIDAY, 15, 59), MONDAY),
            [format!("the portfolio's quotes stopped at {FRIDAY} 15:59 in New York")]
        );
        assert!(check_at(at(FRIDAY, 16, 0), MONDAY).is_empty());
        assert!(check_at(at(MONDAY, 9, 35), MONDAY).is_empty());
        // Summer time: the same clock times are a different distance from UTC.
        let friday = jiff::civil::date(2026, 7, 10);
        let monday = jiff::civil::date(2026, 7, 13);
        assert_eq!(
            check_at(at(friday, 9, 35), monday),
            [format!("the portfolio's quotes stopped at {friday} 09:35 in New York")]
        );
        assert_eq!(
            check_at(at(friday, 15, 59), monday),
            [format!("the portfolio's quotes stopped at {friday} 15:59 in New York")]
        );
        assert!(check_at(at(friday, 16, 0), monday).is_empty());
        assert!(check_at(at(monday, 9, 35), monday).is_empty());
    }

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

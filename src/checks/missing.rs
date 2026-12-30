//! Has a symbol on our list had no price for days? One day is normal, because the next runs try again. After three,
//! waiting doesn't help any more.

use super::{Problem, Stored};
use crate::prices;

const DAYS: usize = 3;

pub fn check(stored: &Stored) -> Result<Vec<Problem>, String> {
    let files = prices::files(stored.store)?;
    let Some(last) = files.len().checked_sub(DAYS) else {
        return Ok(Vec::new());
    };
    let last = &files[last..];
    let always = |symbol: &&String| last.iter().all(|(_, file)| file.about.missing.contains(symbol));
    let day = last[0].0;
    let problem = |symbol: &String| {
        Problem::at(
            symbol,
            Some(day),
            format!("{symbol} has had no price since {day} or earlier"),
        )
    };
    Ok(stored.listed.iter().filter(always).map(problem).collect())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{super::tests::Desk, *};
    use crate::{
        bar::{About, Bar, PriceFile, Rows, Source},
        fake::*,
    };

    fn missing_prices() -> Desk {
        let desk = Desk::new(&["GONE", "LATE"]);
        let days: [(_, &[&str]); 3] = [
            (WEDNESDAY, &["GONE", "LATE", "LEFT"]),
            (THURSDAY, &["GONE", "LATE", "LEFT"]),
            (FRIDAY, &["GONE", "LEFT"]),
        ];
        for (day, missing) in days {
            assert!(desk.check(check, MONDAY).is_empty());
            let bar = Bar {
                open: None,
                high: None,
                low: None,
                close: 1.0,
                volume: None,
                vwap: None,
                dividend: None,
                source: Source::Yahoo,
            };
            let rows = Rows::from([((day, "AAA".into()), bar)]);
            let missing = missing.iter().map(|s| (*s).to_owned()).collect();
            let about = About {
                missing,
                ..About::default()
            };
            let file = PriceFile { rows, about }.to_parquet().unwrap();
            desk.store.write(&format!("prices/{day}.parquet"), file).unwrap();
        }
        desk
    }

    #[test]
    fn a_missing_price_loses_the_delisting_and_change_of_ticker() {
        let desk = missing_prices();
        let mut register = crate::securities::Securities::default();
        let ids = ["test id".to_owned()];
        register
            .see("GONE", &ids, false, jiff::civil::date(2026, 1, 1))
            .unwrap();
        register.see("QNEWX", &ids, false, WEDNESDAY).unwrap();
        register.write(&desk.store).unwrap();
        let delisted = json!({"by_symbol": {"GONE": [{"day": WEDNESDAY, "name": "Gone Co"}]}});
        let splits = json!({"by_symbol": {"GONE": {"2026-01-05": {"from": 1, "to": 2}}},
            "withdrawn": {"QNEWX": {"2026-04-03": {"from": 1, "to": 3}}}});
        desk.store.write("delisted.json", delisted.to_string().into()).unwrap();
        desk.store.write("splits.json", splits.to_string().into()).unwrap();
        update_dividends(&desk.store, &|_| {
            Ok(json!({"results": [
                {"ticker": "QELSX", "ex_dividend_date": WEDNESDAY, "cash_amount": 0.5, "currency": "USD"},
                {"ticker": "GONE", "ex_dividend_date": WEDNESDAY, "cash_amount": 0.25, "currency": "CAD"}
            ]}))
        })
        .unwrap();

        let lines = desk.warnings("missing", check, MONDAY);
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert_eq!(line["check"], "missing");
        assert_eq!(
            line["problem"],
            format!("GONE has had no price since {WEDNESDAY} or earlier")
        );
        assert_eq!(line["symbol"], "GONE");
        assert_eq!(line["day"], json!(WEDNESDAY));
        let evidence: Value = serde_json::from_str(line["evidence"].as_str().unwrap()).unwrap();
        assert_eq!(
            evidence,
            json!({
                "vendor": null,
                "delisted": [{"day": WEDNESDAY, "name": "Gone Co"}],
                "names": [{"ticker": "GONE", "from": null, "until": WEDNESDAY},
                          {"ticker": "QNEWX", "from": WEDNESDAY, "until": null}],
                "splits": [{"day": "2026-04-03", "from": 1.0, "to": 3.0, "withdrawn": true}],
                "dividends": [{"day": WEDNESDAY, "amount": 0.25, "currency": "CAD"}]
            })
        );
    }

    #[test]
    fn unreadable_evidence_hides_the_missing_price() {
        for file in ["dividends.parquet", "securities.json", "delisted.json"] {
            let desk = missing_prices();
            desk.store.write(file, "broken".into()).unwrap();
            let lines = desk.warnings("missing", check, MONDAY);
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0]["symbol"], "GONE");
            assert_eq!(lines[0]["day"], json!(WEDNESDAY));
            assert!(lines[0].get("evidence").is_none());
            assert_eq!(lines[1]["check"], "missing");
            assert_eq!(lines[1]["problem"], format!("can't read {file}"));
        }
    }
}

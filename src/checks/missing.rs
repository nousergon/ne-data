//! Has a symbol on our list had no price for days? One day is normal, because the next runs try again. After three,
//! waiting doesn't help any more.

use super::Stored;
use crate::prices;

const DAYS: usize = 3;

pub fn check(stored: &Stored) -> Result<Vec<String>, String> {
    let files = prices::files(stored.store)?;
    let Some(last) = files.len().checked_sub(DAYS) else {
        return Ok(Vec::new());
    };
    let last = &files[last..];
    let always = |symbol: &&String| last.iter().all(|(_, file)| file.about.missing.contains(symbol));
    let problem = |symbol: &String| format!("{symbol} has had no price since {} or earlier", last[0].0);
    Ok(stored.symbols.listed.iter().filter(always).map(problem).collect())
}

#[cfg(test)]
mod tests {
    use super::{super::tests::Desk, *};
    use crate::{
        bar::{About, Bar, PriceFile, Rows, Source},
        fake::*,
    };

    #[test]
    fn a_symbol_stays_without_a_price() {
        let desk = Desk::new(&["GONE", "LATE"]);
        let days: [(_, &[&str]); 3] = [
            (THURSDAY, &["GONE", "LATE", "LEFT"]),
            (FRIDAY, &["GONE", "LATE", "LEFT"]),
            (MONDAY, &["GONE", "LEFT"]),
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
        let since = format!("GONE has had no price since {THURSDAY} or earlier");
        assert_eq!(desk.check(check, MONDAY), [since]);
    }
}

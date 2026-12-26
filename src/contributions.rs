//! How much each member moved its index on the last day.

use std::collections::BTreeMap;

use jiff::civil::Date;

use crate::{members::Member, past::Past};

/// One member of an index on the last day.
pub struct Contribution {
    pub index: String,
    pub symbol: String,
    /// Its share of the index at the close before.
    pub weight: f64,
    /// How much its price changed, without dividends, as an index counts it.
    pub change: Option<f64>,
}

/// The fund's list is some days old, so each weight is moved on with the price since then.
pub fn all(members: &[Member], sessions: &[Date], pasts: &[Past]) -> Vec<Contribution> {
    let [.., before, last] = sessions else {
        return Vec::new();
    };
    let pasts: BTreeMap<&String, &Past> = pasts.iter().map(|past| (&past.ticker, past)).collect();
    let mut sums: BTreeMap<&String, f64> = BTreeMap::new();
    let mut found = Vec::new();
    for member in members {
        let close = |day: &Date| Some(pasts.get(&member.symbol)?.bars.get(day)?.close);
        let since = close(before).zip(close(&member.as_of)).map(|(now, then)| now / then);
        let weight = member.weight * since.unwrap_or(1.0);
        *sums.entry(&member.index).or_default() += weight;
        found.push(Contribution {
            index: member.index.clone(),
            symbol: member.symbol.clone(),
            weight,
            change: close(last).zip(close(before)).map(|(now, then)| now / then - 1.0),
        });
    }
    for one in &mut found {
        one.weight /= sums.get(&one.index).copied().unwrap_or(1.0);
    }
    found
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        bar::{Bar, Source},
        fake::*,
    };

    #[test]
    fn a_weight_from_last_week_is_taken_for_todays() {
        let past = |ticker: &str, closes: [f64; 3]| Past {
            id: ticker.into(),
            ticker: ticker.into(),
            listed: true,
            priced: true,
            bars: [THURSDAY, FRIDAY, MONDAY]
                .into_iter()
                .zip(closes.map(|close| Bar {
                    open: None,
                    high: None,
                    low: None,
                    close,
                    volume: None,
                    vwap: None,
                    dividend: None,
                    source: Source::Polygon,
                }))
                .collect(),
            splits: Vec::new(),
            problem: None,
        };
        let member = |symbol: &str| {
            serde_json::from_value(json!({"symbol": symbol, "index": "big", "name": "", "sector": null,
                "industry": null, "weight": 50.0, "as_of": THURSDAY, "ids": []}))
            .unwrap()
        };
        let pasts = [past("AAA", [1.0, 3.0, 6.0]), past("BBB", [1.0, 1.0, 1.0])];
        let found = all(&[member("AAA"), member("BBB")], &[THURSDAY, FRIDAY, MONDAY], &pasts);
        let found: Vec<_> = found.iter().map(|one| (one.weight, one.change)).collect();
        assert_eq!(found, [(0.75, Some(1.0)), (0.25, Some(0.0))]);
    }
}

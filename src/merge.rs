//! Which of two prices for the same symbol and day we keep.

use crate::bar::{Bar, Bars};

/// Two sources agree on a day's closing price to a fraction of a percent. More than this is another basis or
/// another company, such as a split that a vendor applied on its own.
const LARGEST_CORRECTION: f64 = 0.05;

/// Adds `new` to `held`. A symbol is never lost. A settled price always replaces an evening one, and never the other
/// way around. A second settled price is refused if it is too far from the first. Returns the symbols with two prices
/// that are far apart.
pub fn merge(held: &mut Bars, new: Bars) -> Vec<String> {
    let mut disputed = Vec::new();
    for (symbol, bar) in new {
        match held.get(&symbol) {
            Some(old) if old.source.settled() && !bar.source.settled() => {}
            Some(old) if old.source.settled() && far(old, &bar) => disputed.push(symbol),
            old => {
                if old.is_some_and(|old| far(old, &bar)) {
                    disputed.push(symbol.clone());
                }
                let dividend = bar.dividend.or(old.and_then(|old| old.dividend));
                held.insert(symbol, Bar { dividend, ..bar });
            }
        }
    }
    disputed
}

fn far(old: &Bar, new: &Bar) -> bool {
    (new.close / old.close - 1.0).abs() > LARGEST_CORRECTION
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bar::Source;

    fn bars(symbol: &str, close: f64, source: Source) -> Bars {
        let bar = Bar {
            open: None,
            high: None,
            low: None,
            close,
            volume: None,
            vwap: None,
            dividend: None,
            source,
        };
        Bars::from([(symbol.to_owned(), bar)])
    }

    #[test]
    fn a_symbol_the_vendor_left_out_disappears() {
        let mut held = bars("AAA", 10.0, Source::Polygon);
        merge(&mut held, bars("BBB", 5.0, Source::Polygon));
        assert_eq!(held.len(), 2);
    }

    #[test]
    fn an_evening_price_replaces_the_settled_one() {
        let mut held = bars("AAA", 10.0, Source::Polygon);
        assert!(merge(&mut held, bars("AAA", 10.1, Source::Yahoo)).is_empty());
        assert_eq!(held["AAA"].close, 10.0);
    }

    #[test]
    fn a_vendor_doubles_a_price_without_a_split() {
        let mut held = bars("AAA", 20.0, Source::Yahoo);
        assert_eq!(merge(&mut held, bars("AAA", 10.0, Source::Polygon)), ["AAA"]);
        assert_eq!(held["AAA"].close, 10.0);
        assert_eq!(merge(&mut held, bars("AAA", 20.0, Source::Polygon)), ["AAA"]);
        assert_eq!(held["AAA"].close, 10.0);
        assert!(merge(&mut held, bars("AAA", 10.02, Source::Polygon)).is_empty());
        assert_eq!(held["AAA"].close, 10.02);
    }
}

//! Which of two prices for the same symbol and day we keep.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::Date;

use crate::bar::{Bar, Bars};

/// Two sources agree on a day's closing price to a fraction of a percent. More than this is another basis or
/// another company, such as a split that a vendor applied on its own.
const LARGEST_CORRECTION: f64 = 0.05;

/// The symbols with two prices that are far apart.
#[derive(Default)]
pub struct Apart {
    pub disputed: BTreeSet<String>,
    /// Those for which both are settled. One of them is wrong, and only a person can tell which. With the day on which we saw it.
    pub corrected: BTreeMap<String, Date>,
}

/// Adds `new` to `held`. A symbol is never lost. A settled price always replaces an evening one, and never the other
/// way around. The newest settled price counts, also if it is far from the one before.
pub fn merge(held: &mut Bars, new: Bars, today: Date, apart: &mut Apart) {
    for (symbol, bar) in new {
        match held.get(&symbol) {
            Some(old) if old.source.settled() && !bar.source.settled() => {}
            old => {
                if let Some(old) = old.filter(|old| far(old, &bar)) {
                    apart.disputed.insert(symbol.clone());
                    if old.source.settled() {
                        apart.corrected.insert(symbol.clone(), today);
                    }
                }
                let dividend = bar.dividend.or(old.and_then(|old| old.dividend));
                held.insert(symbol, Bar { dividend, ..bar });
            }
        }
    }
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

    fn disputed(held: &mut Bars, new: Bars) -> [usize; 2] {
        let mut apart = Apart::default();
        merge(held, new, Date::MIN, &mut apart);
        [apart.disputed.len(), apart.corrected.len()]
    }

    #[test]
    fn a_symbol_the_vendor_left_out_disappears() {
        let mut held = bars("AAA", 10.0, Source::Polygon);
        disputed(&mut held, bars("BBB", 5.0, Source::Polygon));
        assert_eq!(held.len(), 2);
    }

    #[test]
    fn an_evening_price_replaces_the_settled_one() {
        let mut held = bars("AAA", 10.0, Source::Polygon);
        assert_eq!(disputed(&mut held, bars("AAA", 10.1, Source::Yahoo)), [0, 0]);
        assert_eq!(held["AAA"].close, 10.0);
    }

    #[test]
    fn a_wrong_settled_price_stays_for_ever() {
        let mut held = bars("AAA", 20.0, Source::Yahoo);
        assert_eq!(disputed(&mut held, bars("AAA", 10.0, Source::Polygon)), [1, 0]);
        assert_eq!(held["AAA"].close, 10.0);
        assert_eq!(disputed(&mut held, bars("AAA", 12.5, Source::Polygon)), [1, 1]);
        assert_eq!(held["AAA"].close, 12.5);
        assert_eq!(disputed(&mut held, bars("AAA", 12.52, Source::Polygon)), [0, 0]);
        assert_eq!(held["AAA"].close, 12.52);
    }
}

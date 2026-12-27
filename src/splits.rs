//! Every split on the market since we began, by the day it took effect. Nothing else in the store knows about splits.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    http::{Ask, Fault},
    securities::Name,
    sources::{polygon, yahoo},
    store::Store,
};

const FILE: &str = "splits.json";
/// Vendors correct and complete the last days.
const AGAIN: i64 = 30;
/// Splits are announced ahead, so a day on which the vendor is down does no harm.
const AHEAD: i64 = 14;
/// After so many days a list is believed, however short.
const BELIEVED: i64 = 10;
/// Yahoo may price the shares of a stock dividend a bit differently.
const NEARLY: f64 = 0.9;
/// Below this a split can't be told from an ordinary day.
const VISIBLE: f64 = 0.15;

/// So many old shares became so many new ones. Vendors also write a spin-off this way.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Split {
    pub from: f64,
    pub to: f64,
}

impl Split {
    /// Yahoo writes some stock dividends as cash. Returns what was really cash. `before` is the price of the day before.
    pub fn only_cash(self, before: f64, paid: f64) -> Option<f64> {
        let in_shares = before * (1.0 - 1.0 / self.ratio());
        if self.visible() || in_shares <= 0.0 || paid < in_shares * NEARLY {
            return Some(paid);
        }
        Some(paid - in_shares).filter(|cash| *cash > 0.0)
    }

    pub fn ratio(self) -> f64 {
        self.to / self.from
    }

    /// What a price from before it is multiplied by, and a volume divided by.
    pub fn factors(self) -> (f64, f64) {
        let price = 1.0 / self.ratio();
        (price, if self.changes_shares() { price } else { 1.0 })
    }

    /// Whether the number of shares changed, and with it the volume. In a spin-off, such as 1000 to 1226, only the
    /// price does. A real split has small whole numbers or halves, and a stock dividend is 1% to 10%.
    fn changes_shares(self) -> bool {
        let whole = |n: f64| (n - n.round()).abs() < 1e-6;
        let percent = (self.ratio() - 1.0) * 100.0;
        let halves = whole(self.from * 2.0) && whole(self.to * 2.0);
        let mut pair = ((self.from * 2.0).round() as u64, (self.to * 2.0).round() as u64);
        let smaller = pair.0.min(pair.1);
        while pair.1 != 0 {
            pair = (pair.1, pair.0 % pair.1);
        }
        let reduced = smaller / pair.0.max(1);
        (halves && reduced <= 25) || (whole(percent) && (1.0..=10.0).contains(&percent.round()))
    }

    /// A vendor can name a split that never happened. The prices on both sides tell, if the split is large enough.
    pub fn seen_between(self, before: f64, after: f64) -> bool {
        let (named, seen) = (self.ratio().ln(), (before / after).ln());
        !self.visible() || (seen - named).abs() < seen.abs()
    }

    pub fn visible(self) -> bool {
        self.ratio().ln().abs() >= VISIBLE
    }
}

/// This is done to Yahoo's own answer, because another vendor's cash next to a stock dividend is real.
pub fn leave_only_cash<'a>(splits: impl Iterator<Item = (&'a Date, &'a Split)>, found: &mut yahoo::Found) {
    for (on, split) in splits {
        if found.lists(*on) {
            continue;
        }
        let before = found.bars.range(..on).next_back().map(|(_, bar)| bar.close);
        if let (Some(before), Some(bar)) = (before, found.bars.get_mut(on)) {
            bar.dividend = bar.dividend.and_then(|paid| split.only_cash(before, paid));
        }
    }
}

/// A vendor takes back one now and then. If more than a tenth of what it named is gone, its answer isn't whole.
pub fn lost_many(lost: usize, had: usize) -> bool {
    lost > 2 && lost * 10 > had
}

/// Whether a list counts, also as the proof that something is gone. One that isn't whole counts only when all others for
/// so many days weren't either: no fault lasts that long, so then the vendor means it.
pub fn believed(short_since: &mut Option<Date>, short: bool, today: Date) -> bool {
    let since = short.then(|| short_since.unwrap_or(today));
    *short_since = since.filter(|since| since.saturating_add(BELIEVED.days()) >= today);
    short_since.is_none()
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Splits {
    /// We have asked for every split up to this day.
    through: Option<Date>,
    /// Since then every list lacked many.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    short_since: Option<Date>,
    by_symbol: BTreeMap<String, BTreeMap<Date, Split>>,
    /// The vendor named them once and no longer does.
    withdrawn: BTreeMap<String, BTreeMap<Date, Split>>,
}

impl Splits {
    pub fn read(store: &Store) -> Result<Self, String> {
        match store.read(FILE)? {
            Some(file) => serde_json::from_slice(&file).map_err(|e| format!("can't read {FILE}: {e}")),
            None => Ok(Self::default()),
        }
    }

    /// When we last had a whole list.
    pub fn asked(&self) -> Option<Date> {
        self.through
    }

    /// Whether we asked for all splits up to this day.
    pub fn cover(&self, day: Date) -> bool {
        self.through
            .is_some_and(|through| day <= through.saturating_add(AHEAD.days()))
    }

    /// Asks for what is new, and saves it.
    pub fn update(&mut self, ask: &dyn Ask, key: &str, store: &Store, start: Date, today: Date) -> Result<(), String> {
        let from = self.through.map_or(start, |day| day.saturating_sub(AGAIN.days()));
        let found = polygon::splits(ask, key, from, today.saturating_add(AHEAD.days()))
            .map_err(|fault: Fault| fault.to_string())?;
        info!(%from, found = found.len(), "splits");
        let named: BTreeSet<(&String, Date)> = found.iter().map(|(symbol, day, _)| (symbol, *day)).collect();
        let held = self
            .by_symbol
            .iter()
            .flat_map(|(symbol, days)| days.range(from..).map(move |(day, _)| (symbol, *day)));
        let held: Vec<_> = held.collect();
        let lost = held.iter().filter(|one| !named.contains(one)).count();
        if !believed(&mut self.short_since, lost_many(lost, held.len()), today) {
            self.write(store)?;
            return Err(format!(
                "polygon has {lost} of {} no more, so the last list stays",
                held.len()
            ));
        }
        for (symbol, days) in &mut self.by_symbol {
            let asked = days.split_off(&from);
            let still = |day: &Date| named.contains(&(symbol, *day));
            for (day, split) in asked.into_iter().filter(|(day, _)| !still(day)) {
                warn!(symbol, %day, "the vendor took a split back");
                self.withdrawn.entry(symbol.clone()).or_default().insert(day, split);
            }
        }
        for (symbol, day, split) in found {
            if let Some(days) = self.withdrawn.get_mut(&symbol) {
                days.remove(&day);
            }
            self.by_symbol.entry(symbol).or_default().insert(day, split);
        }
        self.by_symbol.retain(|_, days| !days.is_empty());
        self.withdrawn.retain(|_, days| !days.is_empty());
        self.through = Some(today);
        self.write(store)
    }

    fn write(&self, store: &Store) -> Result<(), String> {
        let file = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        store.write(FILE, file.into())
    }

    /// The splits of one security under each of its names, and those that the vendor took back.
    pub fn of(&self, names: &[Name]) -> [BTreeMap<Date, Split>; 2] {
        [&self.by_symbol, &self.withdrawn].map(|list| {
            let days = names.iter().flat_map(|name| {
                let days = list.get(&name.ticker).into_iter().flatten();
                days.filter(|(day, _)| name.on(**day))
            });
            days.map(|(day, split)| (*day, *split)).collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spin_off_changes_the_volume() {
        let changes = |from, to| Split { from, to }.changes_shares();
        assert!(
            changes(1.0, 8.0) && changes(3.0, 2.0) && changes(2.0, 3.0) && changes(1.0, 1.05) && changes(20.0, 1.0)
        );
        assert!(!changes(1000.0, 1226.0) && !changes(100.0, 239.0) && !changes(1.0, 1.2));
    }

    #[test]
    fn a_split_that_never_happened_halves_the_past() {
        let double = Split { from: 1.0, to: 2.0 };
        assert!(double.seen_between(100.0, 47.0));
        assert!(!double.seen_between(100.0, 97.0));
        // Too small to tell, so the vendor's word counts.
        assert!(Split { from: 1.0, to: 1.05 }.seen_between(100.0, 97.0));
    }

    #[test]
    fn a_short_list_takes_back_every_split() {
        use std::cell::RefCell;

        use serde_json::json;

        use crate::fake::*;

        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let splits = RefCell::new(Splits::default());
        let ask = |today: Date, count: usize| {
            let row = |n| json!({"ticker": format!("S{n}"), "execution_date": FRIDAY, "split_from": 1, "split_to": 2});
            let answer = json!({"results": (0..count).map(row).collect::<Vec<_>>()});
            let answers = |_: &str| Ok(answer.clone());
            let mut splits = splits.borrow_mut();
            let result = splits.update(&Fake(&answers), "", &store, WEDNESDAY, today);
            (result.is_ok(), splits.by_symbol.len(), splits.withdrawn.len())
        };
        assert_eq!(ask(MONDAY, 40), (true, 40, 0));
        assert_eq!(ask(MONDAY, 0), (false, 40, 0));
        // After two weeks without an answer the first short one isn't yet the truth.
        let later = |days: i64| MONDAY.saturating_add(days.days());
        assert_eq!(ask(later(14), 35), (false, 40, 0));
        // A few are taken back now and then, and one can return.
        assert_eq!(ask(later(15), 37), (true, 37, 3));
        assert_eq!(ask(later(16), 38), (true, 38, 2));
        // A list that stays short is true in the end, but an empty one never is.
        assert_eq!(ask(later(17), 20), (false, 38, 2));
        *splits.borrow_mut() = Splits::read(&store).unwrap();
        assert_eq!(ask(later(27), 20), (false, 38, 2));
        assert_eq!(ask(later(28), 0), (false, 38, 2));
        assert_eq!(ask(later(28), 20), (true, 20, 20));
    }
}

//! The dividends and splits that Polygon lacks, in Yahoo's words: the dividends of share classes such as BF-B, of mutual
//! funds and of stocks that had another ticker then, and some spin-offs. We keep what Yahoo said. What it means is
//! worked out anew for each table: some of its cash was shares, and some of its splits never happened.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{ToSpan, civil::Date};
use serde::{Deserialize, Serialize};

use crate::{
    bar::{Bar, Source},
    http::Fault,
    securities::Securities,
    sources::yahoo,
    splits::Split,
    store::Store,
};

const FILE: &str = "events.json";
/// No exchange is closed for so many days in a row, so the answer has the price of the day before the first one.
const EARLIER: i64 = 7;
/// Vendors correct and complete the last days.
const AGAIN: i64 = 60;
/// Two vendors' closing prices differ by less, if they are in the same shares.
const NEAR: f64 = 0.1;
/// Two vendors' prices for one company never differ by so many times, if no split explains it.
const ANOTHER_COMPANY: f64 = 1.5;
/// Two vendors can put the same event on different days.
const SAME_EVENT: i64 = 7;

/// Without Yahoo such a security has no dividends at all.
pub fn needs_yahoo(ticker: &str, days: &BTreeMap<Date, Bar>) -> bool {
    ticker.contains('-') || days.values().all(|bar| bar.source != Source::Polygon)
}

/// All in Yahoo's words and shares.
#[derive(Deserialize, Serialize)]
struct Paid {
    amount: f64,
    close: f64,
    /// The closing price of the day before.
    before: Option<f64>,
    /// It also names a split then, so the cash is cash.
    split: bool,
}

impl Paid {
    /// What was cash, for each share that was traded on that day at our price.
    fn cash(&self, day: Date, ours: f64, splits: &BTreeMap<Date, Split>) -> Option<f64> {
        let cash = match (splits.get(&day), self.before) {
            (Some(split), Some(before)) if !self.split => split.only_cash(before, self.amount)?,
            _ => self.amount,
        };
        // Yahoo may or may not count in today's shares.
        let measured = ours / self.close;
        let since: f64 = splits
            .range(day..)
            .skip_while(|(on, _)| **on == day)
            .map(|(_, split)| split.ratio())
            .product();
        let off = |times: f64| (measured / times).ln().abs();
        let nearest = if off(since) < off(1.0) { since } else { 1.0 };
        Some(cash * if off(nearest) < NEAR { nearest } else { measured })
    }
}

/// A split that Yahoo names, and its closing prices on both sides.
#[derive(Deserialize, Serialize)]
struct Named {
    split: Split,
    before: (Date, f64),
    after: (Date, f64),
}

impl Named {
    /// Yahoo takes a split out of the prices before it, and ours are as traded. So if it is real, ours are that many
    /// times Yahoo's before it, and no longer after it.
    fn happened(&self, ours: &BTreeMap<Date, Bar>) -> bool {
        let times = |(day, close): (Date, f64)| Some(ours.get(&day)?.close / close);
        let Some((before, after)) = times(self.before).zip(times(self.after)) else {
            return false;
        };
        let (named, seen) = (self.split.ratio().ln(), (before / after).ln());
        (seen - named).abs() < named.abs() / 2.0
    }
}

#[derive(Deserialize, Serialize)]
struct Security {
    /// We have asked from this day on.
    since: Date,
    dividends: BTreeMap<Date, Paid>,
    splits: BTreeMap<Date, Named>,
    /// Polygon's closing prices that are another company's than Yahoo's.
    apart: BTreeMap<Date, f64>,
    /// The retired ids already taken into account.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    joined: BTreeSet<String>,
}

/// By our id.
#[derive(Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Events(
    BTreeMap<String, Security>,
    /// Retired ids waiting for the first entry for the id that stayed.
    #[serde(skip)]
    BTreeMap<String, BTreeSet<String>>,
);

impl Events {
    /// What a retired id has goes to the id that it was joined with. The register alone says so, and each reader does
    /// it, so there is no moment at which the two files disagree.
    pub fn read(store: &Store, register: &Securities) -> Result<Self, String> {
        let mut events: Self = store.read_json(FILE)?.unwrap_or_default();
        for (former, id) in register.retired() {
            events.join(former, id);
        }
        Ok(events)
    }

    pub fn write(&self, store: &Store) -> Result<(), String> {
        store.write(FILE, serde_json::to_vec(self).map_err(|e| e.to_string())?.into())
    }

    /// Keeps the answer of `id` where both have one, but asks again from the start of the longer past.
    fn join(&mut self, former: &str, id: &str) {
        if self.0.get(id).is_some_and(|security| security.joined.contains(former)) {
            return;
        }
        let Some(mut moved) = self.0.remove(former) else {
            if let Some(kept) = self.0.get_mut(id) {
                kept.joined.insert(former.to_owned());
                kept.since = Date::MAX;
            } else {
                self.1.entry(id.to_owned()).or_default().insert(former.to_owned());
            }
            return;
        };
        moved.joined.insert(former.to_owned());
        if let Some(kept) = self.0.remove(id) {
            moved.since = moved.since.max(kept.since);
            moved.dividends.extend(kept.dividends);
            moved.splits.extend(kept.splits);
            moved.apart.extend(kept.apart);
            moved.joined.extend(kept.joined);
        } else if let Some(waiting) = self.1.remove(id) {
            for former in waiting {
                if moved.joined.insert(former) {
                    moved.since = Date::MAX;
                }
            }
        }
        self.0.insert(id.to_owned(), moved);
    }

    /// The day from which to ask about a security that we have since `first`.
    pub fn from(&self, id: &str, first: Date, today: Date) -> Date {
        let known = self.0.get(id).is_some_and(|security| security.since <= first);
        let from = if known {
            first.max(today.saturating_sub(AGAIN.days()))
        } else {
            first
        };
        from.saturating_sub(EARLIER.days())
    }

    /// Replaces what we have for each day that Yahoo answers for. `days` is what we collected, and `splits` are
    /// Polygon's.
    pub fn add(
        &mut self,
        id: &str,
        days: &BTreeMap<Date, Bar>,
        splits: &BTreeMap<Date, Split>,
        answer: Result<yahoo::Found, Fault>,
    ) -> Result<(), String> {
        let found = answer.map_err(|fault| fault.to_string())?;
        let mut dates = found.bars.keys();
        let begin = dates.next().ok_or("Yahoo doesn't know it")?;
        let end = dates.next_back().unwrap_or(begin);
        let first = days.keys().next().copied().unwrap_or(*begin);
        let ours = self.0.entry(id.to_owned()).or_insert_with(|| Security {
            since: first,
            dividends: BTreeMap::new(),
            splits: BTreeMap::new(),
            apart: BTreeMap::new(),
            joined: self.1.remove(id).unwrap_or_default(),
        });
        ours.since = ours.since.min(first);
        ours.splits.retain(|on, _| on <= begin || on > end);
        for (on, split) in found.splits.range(begin..) {
            let close = |(day, bar): (&Date, &Bar)| (*day, bar.close);
            let before = found.bars.range(..on).next_back().map(close);
            let after = found.bars.range(on..).next().map(close);
            let named = before.zip(after).map(|(before, after)| Named {
                split: *split,
                before,
                after,
            });
            ours.splits.extend(named.map(|named| (*on, named)));
        }
        let mut before = None;
        for (day, bar) in &found.bars {
            ours.dividends.remove(day);
            ours.dividends.extend(bar.dividend.map(|amount| {
                let (close, split) = (bar.close, found.lists(*day));
                (
                    *day,
                    Paid {
                        amount,
                        close,
                        before,
                        split,
                    },
                )
            }));
            before = Some(bar.close);
        }
        // One that was repaired since is another price now.
        let held = |day: &Date, close: f64| days.get(day).is_some_and(|bar| bar.close == close);
        ours.apart
            .retain(|day, close| !found.bars.contains_key(day) && held(day, *close));
        for (day, bar) in days.iter().filter(|(_, bar)| bar.source == Source::Polygon) {
            let Some(yahoos) = found.bars.get(day) else { continue };
            let since = |splits: &BTreeMap<Date, Split>| {
                let later = splits.iter().filter(|(on, _)| *on > day);
                later.map(|(_, split)| split.ratio()).product::<f64>()
            };
            let times = bar.close / yahoos.close;
            let mut explained = [1.0, since(&found.splits), since(splits)].into_iter();
            if !explained.any(|split| (times / split).ln().abs() < ANOTHER_COMPANY.ln()) {
                ours.apart.insert(*day, bar.close);
            }
        }
        Ok(())
    }

    /// The securities with another company's prices, and the days that have them.
    pub fn apart(&self) -> impl Iterator<Item = (&String, &BTreeMap<Date, f64>)> {
        let all = self.0.iter().map(|(id, security)| (id, &security.apart));
        all.filter(|(_, days)| !days.is_empty())
    }

    /// Adds the splits that Polygon lacks and that our prices prove.
    pub fn add_splits(&self, id: &str, days: &BTreeMap<Date, Bar>, splits: &mut BTreeMap<Date, Split>) {
        let polygons: BTreeSet<Date> = splits.keys().copied().collect();
        for (on, named) in self.0.get(id).iter().flat_map(|security| &security.splits) {
            if !near(&polygons, *on) && named.happened(days) {
                splits.insert(*on, named.split);
            }
        }
    }

    /// Adds the dividends that Polygon lacks to the days that we collected.
    pub fn add_dividends(&self, id: &str, days: &mut BTreeMap<Date, Bar>, splits: &BTreeMap<Date, Split>) {
        let polygons = days.iter().filter(|(_, bar)| bar.dividend.is_some());
        let polygons: BTreeSet<Date> = polygons.map(|(day, _)| *day).collect();
        for (day, paid) in self.0.get(id).iter().flat_map(|security| &security.dividends) {
            if let Some(bar) = days.get_mut(day).filter(|_| !near(&polygons, *day)) {
                bar.dividend = paid.cash(*day, bar.close, splits);
            }
        }
    }
}

fn near(days: &BTreeSet<Date>, day: Date) -> bool {
    let around = day.saturating_sub(SAME_EVENT.days())..=day.saturating_add(SAME_EVENT.days());
    days.range(around).next().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{MONDAY, THURSDAY, WEDNESDAY},
        sources::yahoo::Found,
    };

    fn bar(close: f64, source: Source) -> Bar {
        Bar {
            open: None,
            high: None,
            low: None,
            close,
            volume: None,
            vwap: None,
            dividend: None,
            source,
        }
    }

    #[test]
    fn a_stock_without_a_settled_price_gets_no_yahoo_dividends() {
        let settled = BTreeMap::from([(WEDNESDAY, bar(10.0, Source::Polygon))]);
        let mixed = BTreeMap::from([
            (WEDNESDAY, bar(10.0, Source::Yahoo)),
            (THURSDAY, bar(10.0, Source::Polygon)),
        ]);
        let evening = BTreeMap::from([(WEDNESDAY, bar(10.0, Source::Yahoo))]);
        assert!(needs_yahoo("BF-B", &settled));
        assert!(needs_yahoo("AAA", &evening));
        assert!(!needs_yahoo("AAA", &mixed));
        assert!(needs_yahoo("AAA", &BTreeMap::new()));
    }

    fn recorded(day: Date, amount: f64) -> Security {
        let paid = Paid {
            amount,
            close: 10.0,
            before: None,
            split: false,
        };
        let named = Named {
            split: Split { from: 1.0, to: amount },
            before: (day.saturating_sub(1.day()), 10.0),
            after: (day, 10.0),
        };
        Security {
            since: day,
            dividends: [(day, paid)].into(),
            splits: [(day, named)].into(),
            apart: [(day, amount)].into(),
            joined: BTreeSet::new(),
        }
    }

    #[test]
    fn joining_loses_a_dividend_only_the_retired_id_had() {
        let mut events = Events::default();
        events.0.insert("OLD".into(), recorded(WEDNESDAY, 2.0));
        events.0.insert("NEW".into(), recorded(THURSDAY, 3.0));
        events.join("NEW", "OLD");
        assert!(!events.0.contains_key("NEW"));
        let kept = &events.0["OLD"];
        for (day, amount) in [(WEDNESDAY, 2.0), (THURSDAY, 3.0)] {
            assert_eq!(kept.dividends[&day].amount, amount);
            assert_eq!(kept.splits[&day].split.to, amount);
            assert_eq!(kept.apart[&day], amount);
        }
    }

    #[test]
    fn joining_overwrites_the_right_ids_answer_for_the_same_day() {
        let mut events = Events::default();
        events.0.insert("OLD".into(), recorded(WEDNESDAY, 2.0));
        events.0.insert("NEW".into(), recorded(WEDNESDAY, 3.0));
        events.join("NEW", "OLD");
        let kept = &events.0["OLD"];
        assert_eq!(kept.dividends[&WEDNESDAY].amount, 2.0);
        assert_eq!(kept.splits[&WEDNESDAY].split.to, 2.0);
        assert_eq!(kept.apart[&WEDNESDAY], 2.0);
    }

    #[test]
    fn a_second_join_lets_the_first_retired_id_win() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let mut events = Events::default();
        for (id, amount) in [("AAA", 2.0), ("BBB", 3.0)] {
            events.0.insert(id.into(), recorded(WEDNESDAY, amount));
        }
        events.write(&store).unwrap();
        let mut register = Securities::default();
        for (id, day) in [("AAA", WEDNESDAY), ("BBB", THURSDAY), ("CCC", MONDAY)] {
            register.see(id, &[id.to_owned()], false, day).unwrap();
        }
        register.join(&[("AAA".into(), "BBB".into())].into()).unwrap();
        register.join(&[("BBB".into(), "CCC".into())].into()).unwrap();
        let events = Events::read(&store, &register).unwrap();
        assert_eq!(events.0["CCC"].dividends[&WEDNESDAY].amount, 3.0);
    }

    #[test]
    fn joining_leaves_since_too_early_to_ask_for_the_whole_past() {
        let mut events = Events::default();
        events.0.insert("OLD".into(), recorded(WEDNESDAY, 2.0));
        events.0.insert("NEW".into(), recorded(THURSDAY, 3.0));
        let today = WEDNESDAY.saturating_add(100.days());
        assert!(events.from("OLD", WEDNESDAY, today) > WEDNESDAY);
        events.join("NEW", "OLD");
        assert_eq!(events.0["OLD"].since, THURSDAY);
        assert_eq!(
            events.from("OLD", WEDNESDAY, today),
            WEDNESDAY.saturating_sub(EARLIER.days())
        );
    }

    #[test]
    fn a_retired_id_without_an_entry_does_not_hide_the_past() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let mut register = Securities::default();
        for (id, day) in [("OLD", WEDNESDAY), ("PAST", THURSDAY), ("NEW", MONDAY)] {
            register.see(id, &[id.to_owned()], false, day).unwrap();
        }
        let same = [("OLD".into(), "NEW".into()), ("PAST".into(), "NEW".into())];
        register.join(&same.into()).unwrap();

        for cached in [Some("NEW"), Some("PAST"), None] {
            let mut events = Events::default();
            if let Some(id) = cached {
                events.0.insert(id.into(), recorded(WEDNESDAY, 2.0));
            }
            events.write(&store).unwrap();

            let mut events = Events::read(&store, &register).unwrap();
            let today = THURSDAY.saturating_add(100.days());
            assert_eq!(
                events.from("NEW", THURSDAY, today),
                THURSDAY.saturating_sub(EARLIER.days())
            );
            let days = BTreeMap::from([(THURSDAY, bar(10.0, Source::Polygon))]);
            let found = Found {
                bars: BTreeMap::from([(THURSDAY, bar(10.0, Source::Yahoo))]),
                splits: BTreeMap::new(),
                currency: None,
                newest: None,
            };
            events.add("NEW", &days, &BTreeMap::new(), Ok(found)).unwrap();
            events.write(&store).unwrap();

            let events = Events::read(&store, &register).unwrap();
            assert_eq!(
                events.from("NEW", THURSDAY, today),
                today.saturating_sub(AGAIN.days()).saturating_sub(EARLIER.days())
            );
            if cached.is_some() {
                let mut second = BTreeMap::from([(WEDNESDAY, bar(10.0, Source::Polygon))]);
                events.add_dividends("NEW", &mut second, &BTreeMap::new());
                assert_eq!(second[&WEDNESDAY].dividend, Some(2.0));
            }
        }
    }

    #[test]
    fn a_short_answer_erases_later_events() {
        let mut events = Events::default();
        events.0.insert("OLD".into(), recorded(THURSDAY, 3.0));
        let found = Found {
            bars: [(WEDNESDAY, bar(10.0, Source::Yahoo))].into(),
            splits: BTreeMap::new(),
            currency: None,
            newest: None,
        };
        let days = [(THURSDAY, bar(3.0, Source::Polygon))].into();
        events.add("OLD", &days, &BTreeMap::new(), Ok(found)).unwrap();
        let kept = &events.0["OLD"];
        assert!(kept.dividends.contains_key(&THURSDAY));
        assert!(kept.splits.contains_key(&THURSDAY));
        assert!(kept.apart.contains_key(&THURSDAY));
    }

    #[test]
    fn a_split_our_prices_show_is_left_out() {
        let happened = |(from, to), ours_before, ours_after, yahoo_before, yahoo_after| {
            let named = Named {
                split: Split { from, to },
                before: (WEDNESDAY, yahoo_before),
                after: (THURSDAY, yahoo_after),
            };
            let ours = BTreeMap::from([
                (WEDNESDAY, bar(ours_before, Source::Polygon)),
                (THURSDAY, bar(ours_after, Source::Polygon)),
            ]);
            named.happened(&ours)
        };
        let triple = (1.0, 3.0);
        assert!(happened(triple, 45.0, 10.0, 15.0, 10.0));
        // A few percent of an ordinary day changes nothing.
        assert!(happened(triple, 44.0, 10.0, 15.0, 10.0));
        assert!(!happened(triple, 10.0, 10.0, 10.0, 10.0));
        assert!(!happened(triple, 10.0, 10.0, 10.0, 5.0));
        assert!(!happened(triple, 10.0, 10.3, 10.0, 10.0));
        let tenth = (10.0, 1.0);
        assert!(happened(tenth, 10.0, 100.0, 100.0, 100.0));
        assert!(happened(tenth, 10.0, 102.0, 100.0, 100.0));
        assert!(!happened(tenth, 100.0, 100.0, 100.0, 100.0));
        assert!(!happened(tenth, 100.0, 102.0, 100.0, 100.0));
    }

    #[test]
    fn another_companys_prices_go_unnoted() {
        let mut events = Events::default();
        let add = |events: &mut Events, id: &str, ours: f64, day: Date, splits: &[(Date, Split)]| {
            let days = BTreeMap::from([(THURSDAY, bar(ours, Source::Polygon))]);
            let found = Found {
                bars: BTreeMap::from([(day, bar(10.0, Source::Yahoo))]),
                splits: BTreeMap::new(),
                currency: None,
                newest: None,
            };
            let splits = splits.iter().copied().collect();
            events.add(id, &days, &splits, Ok(found)).unwrap();
        };
        add(&mut events, "NEAR", 14.0, THURSDAY, &[]);
        add(&mut events, "FAR", 16.0, THURSDAY, &[]);
        let later = [(MONDAY, Split { from: 1.0, to: 3.0 })];
        add(&mut events, "SPLIT", 30.0, THURSDAY, &later);
        // Yahoo answers only for Monday now. Thursday's settled price is unchanged.
        add(&mut events, "FAR", 16.0, MONDAY, &[]);
        let apart: Vec<_> = events
            .apart()
            .map(|(id, days)| (id.as_str(), days.get(&THURSDAY).copied()))
            .collect();
        assert_eq!(apart, [("FAR", Some(16.0))]);
    }
}

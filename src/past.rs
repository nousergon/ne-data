//! Every symbol's whole past: what we collected, its history from before that, and the splits known now.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{Timestamp, civil::Date};
use tracing::warn;

use crate::{
    bar::{Bar, Source},
    dividends::Dividends,
    events::{Events, needs_yahoo},
    history::{Histories, Series},
    http::{Ask, at_once},
    members::Symbols,
    prices,
    securities::Securities,
    sources::yahoo,
    splits::{Split, Splits},
    store::Store,
};

pub struct Pasts<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub symbols: &'a Symbols,
    /// Left out: they are not something one can buy.
    pub levels: BTreeSet<&'a String>,
    pub history_start: Date,
    pub now: Timestamp,
    pub today: Date,
    pub run: &'a str,
}

/// All prices that we have.
pub struct Whole {
    pub sessions: Vec<Date>,
    /// The last session.
    pub last: Date,
    pub symbols: Vec<Past>,
    /// Listed symbols for whose dividends there is no new answer. They keep what we had.
    pub unpaid: Vec<String>,
    /// Until this day we know every dividend that Polygon knows.
    pub dividends_through: Option<Date>,
}

pub struct Past {
    /// Ours, which stays when the ticker changes.
    pub id: String,
    pub ticker: String,
    pub listed: bool,
    /// Whether we collected a price on the last session.
    pub priced: bool,
    /// In the shares of the last session.
    pub bars: BTreeMap<Date, Bar>,
    pub splits: Vec<Adjustment>,
    /// Why its history could not be completed. The next run tries again.
    pub problem: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum State {
    Applied,
    /// A vendor named a split that the prices don't show, so it isn't applied.
    Unseen,
    /// The vendor took it back.
    Withdrawn,
}

/// What a split or a dividend does to all prices and volumes from before its day.
pub struct Adjustment {
    pub symbol: String,
    pub day: Date,
    pub kind: &'static str,
    pub price: f64,
    pub volume: f64,
    pub state: State,
}

/// By our id, as they were traded.
type Collected = BTreeMap<String, BTreeMap<Date, Bar>>;

impl Pasts<'_> {
    /// Those of all symbols, or `only` of some.
    pub fn read(&self, only: Option<&BTreeSet<String>>) -> Result<Whole, String> {
        let splits = Splits::read(self.store)?;
        let register = &self.symbols.securities;
        let dividends = Dividends::read(self.store)?;
        let (sessions, mut collected) = self.collected(&dividends)?;
        if let Some(only) = only {
            collected.retain(|id, _| only.contains(&register.ticker(id, self.today)));
        }
        let last = *sessions.last().ok_or("there are no daily prices yet")?;
        // They are asked for two weeks ahead, so a day on which the vendor was down does no harm.
        if !splits.cover(last) {
            return Err(format!(
                "there is no list of splits up to {last}, and a split would look like a loss"
            ));
        }
        if !sessions.first().is_some_and(|first| dividends.cover(*first, last)) {
            return Err(format!(
                "there is no list of dividends up to {last}, and a dividend would look like a loss"
            ));
        }
        let histories = Histories {
            ask: self.ask,
            store: self.store,
            securities: register,
            sessions: &sessions,
            start: self.history_start,
            now: self.now,
            today: self.today,
            run: self.run,
        };
        let (events, unpaid) = self.events(&collected, &splits)?;
        for (id, days) in &mut collected {
            let [mut splits, _] = splits.of(&register.names(id));
            events.add_splits(id, days, &mut splits);
            events.add_dividends(id, days, &splits);
        }
        let ids: Vec<_> = collected.iter().collect();
        let symbols = at_once(&ids, |(id, days)| {
            let ticker = register.ticker(id, self.today);
            let listed = self.symbols.listed.contains(&ticker);
            let [mut splits, withdrawn] = splits.of(&register.names(id));
            events.add_splits(id, days, &mut splits);
            let (series, problem) = histories.series(id, listed.then_some(&ticker), days, &splits);
            let mut adjustments = Vec::new();
            let bars = in_last_shares(&ticker, &series, &splits, last, &mut adjustments);
            let taken_back = withdrawn
                .into_iter()
                .map(|(on, split)| adjustment(&ticker, on, split, State::Withdrawn));
            adjustments.extend(taken_back);
            if let Some(problem) = &problem {
                warn!(symbol = ticker, problem, "history incomplete");
            }
            Past {
                id: (*id).clone(),
                listed,
                priced: days.contains_key(&last),
                bars,
                splits: adjustments,
                problem,
                ticker,
            }
        });
        Ok(Whole {
            sessions,
            last,
            symbols,
            unpaid,
            dividends_through: dividends.through(),
        })
    }

    /// Asks Yahoo for what Polygon lacks. Returns the listed symbols that have no other source of dividends and for
    /// which there is no new answer. They keep what we had.
    fn events(&self, collected: &Collected, splits: &Splits) -> Result<(Events, Vec<String>), String> {
        let register = &self.symbols.securities;
        let mut events = Events::read(self.store, register)?;
        // `members` can have joined two securities since this run began. Another run can have joined their events then,
        // and the old register would make them wrong again.
        if let Some(id) = register.retired_in(&Securities::read(self.store)?) {
            return Err(format!(
                "{id} was joined with another security during this run, so run it again"
            ));
        }
        let asked = collected.iter().filter_map(|(id, days)| {
            let ticker = register.ticker(id, self.today);
            let current = self.symbols.listed.contains(&ticker) || self.symbols.departed.contains(&ticker);
            let first = days.keys().next()?;
            current.then_some((id, days, ticker, *first))
        });
        let asked: Vec<_> = asked.collect();
        let answers = at_once(&asked, |(id, days, ticker, first)| {
            let from = events.from(id, *first, self.today);
            (
                *id,
                *days,
                ticker.clone(),
                yahoo::bars(self.ask, ticker, from, self.today),
            )
        });
        let (mut without, mut failed) = (Vec::new(), 0);
        for (id, days, ticker, answer) in answers {
            let [splits, _] = splits.of(&register.names(id));
            let Err(problem) = events.add(id, days, &splits, answer) else {
                continue;
            };
            failed += 1;
            if needs_yahoo(&ticker, days) {
                warn!(symbol = ticker, problem, "no new dividends");
                without.extend(self.symbols.listed.contains(&ticker).then_some(ticker));
            }
        }
        if failed > 0 {
            warn!(
                failed,
                asked = asked.len(),
                "Yahoo didn't say whether Polygon lacks a split"
            );
        }
        events.write(self.store)?;
        Ok((events, without))
    }

    /// Every day we have, and every price on them, with its dividend.
    fn collected(&self, dividends: &Dividends) -> Result<(Vec<Date>, Collected), String> {
        let mut sessions = Vec::new();
        let mut collected: Collected = BTreeMap::new();
        for (day, file) in prices::files(self.store)? {
            sessions.push(day);
            for ((day, symbol), mut bar) in file.rows {
                // If Polygon's prices of that day lack the ticker, another company may have had it.
                let known = bar.source == Source::Polygon || !file.about.listed;
                bar.dividend = dividends.on(day, &symbol).filter(|_| known);
                if !self.levels.contains(&symbol) {
                    let id = self.symbols.securities.id(&symbol, day);
                    let taken = collected.get(&id).is_some_and(|days| days.contains_key(&day));
                    if !taken
                        || self
                            .symbols
                            .securities
                            .names(&id)
                            .iter()
                            .any(|name| name.ticker == symbol && name.on(day))
                    {
                        collected.entry(id).or_default().insert(day, bar);
                    }
                }
            }
        }
        Ok((sessions, collected))
    }
}

/// Applies each split to the prices that are still in the shares from before it, the newest split first.
fn in_last_shares(
    symbol: &str,
    series: &Series,
    splits: &BTreeMap<Date, Split>,
    last: Date,
    adjustments: &mut Vec<Adjustment>,
) -> BTreeMap<Date, Bar> {
    let mut same = series.clone();
    for (&on, &split) in splits.range(..=last).rev() {
        // The later splits are done. So if this one is real, it is the step between the last price in the old shares
        // and the next one, which can be from a history and from before the split.
        let old = same.iter().rfind(|(_, (_, shares_of))| *shares_of < on);
        let next = old.and_then(|(day, _)| same.range(*day..).nth(1));
        let seen = match (old, next) {
            (Some((_, (old, _))), Some((_, (next, _)))) => {
                split.seen_between(old.close, next.open.unwrap_or(next.close))
            }
            _ => true,
        };
        let state = if seen { State::Applied } else { State::Unseen };
        adjustments.push(adjustment(symbol, on, split, state));
        let (price, shares) = split.factors();
        for (bar, _) in same.values_mut().filter(|(_, shares_of)| seen && *shares_of < on) {
            *bar = bar.in_other_shares(price, shares);
        }
    }
    same.into_iter().map(|(day, (bar, _))| (day, bar)).collect()
}

fn adjustment(symbol: &str, day: Date, split: Split, state: State) -> Adjustment {
    let (price, shares) = split.factors();
    Adjustment {
        symbol: symbol.into(),
        day,
        kind: "split",
        price,
        volume: 1.0 / shares,
        state,
    }
}

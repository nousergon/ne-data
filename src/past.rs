//! Every symbol's whole past: what we collected, its history from before that, and the splits known now.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{Timestamp, civil::Date};
use tracing::warn;

use crate::{
    bar::Bar,
    dividends::{Dividends, polygon_lacks},
    history::{Histories, Series},
    http::{Ask, at_once},
    members::Symbols,
    prices,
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
        let (sessions, mut collected) = self.collected()?;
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
        let histories = Histories {
            ask: self.ask,
            store: self.store,
            sessions: &sessions,
            start: self.history_start,
            now: self.now,
            today: self.today,
            run: self.run,
        };
        let unpaid = self.add_dividends(&mut collected, &splits)?;
        let ids: Vec<_> = collected.iter().collect();
        let symbols = at_once(&ids, |(id, days)| {
            let ticker = register.ticker(id, self.today);
            let listed = self.symbols.listed.contains(&ticker);
            let [splits, withdrawn] = splits.of(&register.names(id));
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
        })
    }

    /// Those that Polygon lacks. Returns the listed ones for which there is no new answer. They keep what we had.
    fn add_dividends(&self, collected: &mut Collected, splits: &Splits) -> Result<Vec<String>, String> {
        let register = &self.symbols.securities;
        let mut ours = Dividends::read(self.store)?;
        let mut without = Vec::new();
        for (id, days) in collected {
            let ticker = register.ticker(id, self.today);
            let first = days.keys().next().filter(|_| polygon_lacks(&ticker, days));
            let Some(first) = first.copied() else { continue };
            let listed = self.symbols.listed.contains(&ticker);
            if (listed || self.symbols.departed.contains(&ticker))
                && let Err(problem) = ours.update(self.ask, id, &ticker, first, self.today)
            {
                warn!(symbol = ticker, problem, "no new dividends");
                without.extend(listed.then_some(ticker));
            }
            let [splits, _] = splits.of(&register.names(id));
            ours.add_to(id, days, &splits);
        }
        ours.write(self.store)?;
        Ok(without)
    }

    /// Every day we have, and every price on them.
    fn collected(&self) -> Result<(Vec<Date>, Collected), String> {
        let mut sessions = Vec::new();
        let mut collected: Collected = BTreeMap::new();
        for (day, file) in prices::files(self.store)? {
            sessions.push(day);
            for ((day, symbol), bar) in file.rows {
                if !self.levels.contains(&symbol) {
                    let id = self.symbols.securities.id(&symbol, day);
                    collected.entry(id).or_default().insert(day, bar);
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

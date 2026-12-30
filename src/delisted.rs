//! Which stocks left the exchange, and when. A ticker can come back and leave again, so one symbol can have several.

use std::collections::BTreeMap;

use jiff::{ToSpan, civil::Date};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::{http::Ask, sources::polygon, store::Store};

pub(crate) const FILE: &str = "delisted.json";
/// The first time we ask for this many days.
const BACK: i64 = 100;
/// Later we ask from this many days before the last whole answer.
const AGAIN: i64 = 30;

/// One day on which a symbol left the exchange.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Delisting {
    pub day: Date,
    pub name: Option<String>,
    pub figi: Option<String>,
}

/// It is inside the file, so a reader knows what its silence means.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Delisted {
    /// The day of the last whole answer.
    through: Option<Date>,
    by_symbol: BTreeMap<String, Vec<Delisting>>,
}

impl Delisted {
    pub fn read(store: &Store) -> Result<Self, String> {
        Ok(store.read_json(FILE)?.unwrap_or_default())
    }

    pub fn of(&self, symbol: &str) -> &[Delisting] {
        self.by_symbol.get(symbol).map_or(&[], Vec::as_slice)
    }

    /// The day of the last whole answer.
    pub fn through(&self) -> Option<Date> {
        self.through
    }

    /// Asks for what is new, and saves it. A whole answer replaces what we have from the day we asked from. A failed
    /// answer changes nothing, so `through` stays where it was.
    pub fn update(&mut self, ask: &dyn Ask, key: &str, store: &Store, today: Date) -> Result<(), String> {
        let from = self.through().map_or(today.saturating_sub(BACK.days()), |day| {
            day.saturating_sub(AGAIN.days())
        });
        let found = polygon::delisted(ask, key, from).map_err(|fault| fault.to_string())?;
        info!(%from, found = found.len(), "delisted");
        for rows in self.by_symbol.values_mut() {
            rows.retain(|row| row.day < from);
        }
        for (symbol, row) in found {
            self.by_symbol.entry(symbol).or_default().push(row);
        }
        for rows in self.by_symbol.values_mut() {
            rows.sort_by_key(|row| row.day);
        }
        self.by_symbol.retain(|_, rows| !rows.is_empty());
        self.through = Some(today);
        let file = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        store.write(FILE, file.into())
    }
}

pub fn update(ask: &dyn Ask, key: &str, store: &Store, today: Date) -> Result<(), String> {
    Delisted::read(store)?.update(ask, key, store, today)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::{
        fake::{FRIDAY, Fake, MONDAY, THURSDAY},
        http::Fault,
    };

    fn desk() -> (TempDir, Store) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        (folder, store)
    }

    fn row(ticker: &str, day: Date) -> Value {
        json!({
            "ticker": ticker,
            "delisted_utc": format!("{day}T20:00:00Z"),
            "name": format!("{ticker} Inc."),
            "composite_figi": format!("FIGI{ticker}")
        })
    }

    #[test]
    fn an_old_row_on_the_second_page_asks_for_a_third() {
        let (_folder, store) = desk();
        let from = MONDAY.saturating_sub(BACK.days());
        let old = from.yesterday().unwrap();
        let asked = Mutex::new(Vec::new());
        let answers = |url: &str| {
            asked.lock().unwrap().push(url.to_owned());
            Ok(match url {
                url if url.contains("page3") => json!({"results": [row("THIRD", THURSDAY)]}),
                url if url.contains("page2") => json!({
                    "results": [row("OLD", old)],
                    "next_url": "https://api.massive.com/page3"
                }),
                _ => json!({
                    "results": [row("AAA", FRIDAY), row("BBB", THURSDAY)],
                    "next_url": "https://api.massive.com/page2"
                }),
            })
        };
        update(&Fake(&answers), "", &store, MONDAY).unwrap();
        let list = Delisted::read(&store).unwrap();
        let mut found: Vec<&str> = list.by_symbol.keys().map(String::as_str).collect();
        found.sort();
        assert_eq!(found, ["AAA", "BBB"]);
        let asked = asked.into_inner().unwrap();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked.iter().all(|url| !url.contains("page3")), "{asked:?}");
    }

    #[test]
    fn a_row_out_of_order_looks_whole() {
        let (_folder, store) = desk();
        let answers = |_: &str| Ok(json!({"results": [row("OLD", THURSDAY), row("NEW", FRIDAY)]}));
        let problem = update(&Fake(&answers), "", &store, MONDAY).unwrap_err();
        assert!(problem.contains("out of order"), "{problem}");
        assert_eq!(Delisted::read(&store).unwrap().through(), None);
        assert_eq!(store.read(FILE).unwrap(), None);
    }

    #[test]
    fn a_failed_answer_forgets_the_last_whole_one() {
        let (_folder, store) = desk();
        let good = |_: &str| Ok(json!({"results": [row("AAA", FRIDAY)]}));
        update(&Fake(&good), "", &store, MONDAY).unwrap();
        let before = store.read(FILE).unwrap().unwrap();
        let down = |_: &str| Err(Fault::Failed("polygon", "answered 500".into()));
        update(&Fake(&down), "", &store, MONDAY.saturating_add(1.day())).unwrap_err();
        assert_eq!(Delisted::read(&store).unwrap().through(), Some(MONDAY));
        assert_eq!(store.read(FILE).unwrap().unwrap(), before);
        let empty = |_: &str| Ok(json!({"results": []}));
        update(&Fake(&empty), "", &store, MONDAY.saturating_add(1.day())).unwrap_err();
        assert_eq!(Delisted::read(&store).unwrap().through(), Some(MONDAY));
        assert_eq!(store.read(FILE).unwrap().unwrap(), before);
    }

    #[test]
    fn a_whole_answer_forgets_what_is_older_than_the_day_we_ask_from() {
        let (_folder, store) = desk();
        let old = MONDAY.saturating_sub(40.days());
        let recent = MONDAY.saturating_sub(10.days());
        let answers = |_: &str| Ok(json!({"results": [row("AAA", recent), row("AAA", old)]}));
        update(&Fake(&answers), "", &store, MONDAY).unwrap();
        let later = MONDAY.saturating_add(1.day());
        let middle = MONDAY.saturating_sub(20.days());
        let answers = |_: &str| Ok(json!({"results": [row("BBB", middle)]}));
        update(&Fake(&answers), "", &store, later).unwrap();
        let list = Delisted::read(&store).unwrap();
        assert_eq!(list.through(), Some(later));
        let days: Vec<(String, Date)> = list
            .by_symbol
            .iter()
            .flat_map(|(symbol, rows)| rows.iter().map(move |row| (symbol.clone(), row.day)))
            .collect();
        assert_eq!(days, [("AAA".into(), old), ("BBB".into(), middle)]);
    }

    #[test]
    fn the_day_is_not_new_yorks_day() {
        let (_folder, store) = desk();
        let answers = |_: &str| {
            Ok(json!({"results": [{
                "ticker": "AAA",
                "delisted_utc": "2026-03-06T02:00:00Z",
                "name": "AAA Inc.",
                "composite_figi": "FIGIAAA"
            }]}))
        };
        update(&Fake(&answers), "", &store, MONDAY).unwrap();
        let list = Delisted::read(&store).unwrap();
        assert_eq!(list.by_symbol["AAA"][0].day, THURSDAY);
    }
}

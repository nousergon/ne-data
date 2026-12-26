//! The long series of index levels and rates, in one file. Each day it is made anew: what FRED or Yahoo has of the
//! past, and what we collected ourselves on the days that they don't have yet.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{Timestamp, civil::Date};
use tracing::{info, warn};

use crate::{
    bar::{About, Bar, PriceFile, Rows},
    config::Level,
    http::Ask,
    prices,
    sources::{fred, yahoo},
    store::Store,
};

const FILE: &str = "levels.parquet";
/// An answer with fewer days than this share of ours is broken.
const ENOUGH: f64 = 0.95;

pub struct Levels<'a> {
    pub ask: &'a dyn Ask,
    pub store: &'a Store,
    pub levels: &'a BTreeMap<String, Level>,
    pub fred_key: Option<String>,
    pub start: Date,
    pub now: Timestamp,
    pub today: Date,
    pub run: &'a str,
}

impl Levels<'_> {
    /// A level whose source is down keeps its series, and the run fails.
    pub fn build(&self) -> Result<(), String> {
        let held = match self.store.read(FILE)? {
            Some(file) => {
                PriceFile::from_parquet(file)
                    .map_err(|e| format!("can't read {FILE}: {e}"))?
                    .rows
            }
            None => Rows::new(),
        };
        let mut rows = held.clone();
        rows.extend(self.collected()?);
        let mut kept_old = BTreeSet::new();
        for (name, level) in self.levels {
            let ours = held.keys().filter(|(_, symbol)| symbol == name).count();
            match self.past(level) {
                Ok(past) if past.len() as f64 >= ours as f64 * ENOUGH => {
                    rows.extend(past.into_iter().map(|(day, bar)| ((day, name.clone()), bar)));
                }
                Ok(past) => {
                    warn!(name, days = past.len(), ours, "a short answer, so ours stays");
                    kept_old.insert(name.clone());
                }
                Err(problem) => {
                    warn!(name, problem, "ours stays");
                    kept_old.insert(name.clone());
                }
            }
        }
        rows.retain(|(day, symbol), _| *day >= self.start && self.levels.contains_key(symbol));
        info!(
            rows = rows.len(),
            levels = self.levels.len(),
            kept_old = kept_old.len(),
            "levels"
        );
        let missing: Vec<String> = kept_old.into_iter().collect();
        let problem = (!missing.is_empty()).then(|| format!("no new answer for {}", missing.join(" ")));
        let about = About {
            run: self.run.into(),
            written_at: self.now,
            missing,
            ..About::default()
        };
        let file = PriceFile { rows, about }
            .to_parquet()
            .map_err(|e| format!("can't make {FILE}: {e}"))?;
        self.store.write(FILE, file)?;
        problem.map_or(Ok(()), Err)
    }

    fn past(&self, level: &Level) -> Result<BTreeMap<Date, Bar>, String> {
        match (&level.fred, &self.fred_key, &level.yahoo) {
            (Some(series), Some(key), _) => fred::level(self.ask, key, series, self.start, self.today),
            (_, _, Some(name)) => yahoo::bars(self.ask, name, self.start, self.today).map(|found| found.bars),
            _ => return Err("no source".into()),
        }
        .map_err(|fault| fault.to_string())
    }

    fn collected(&self) -> Result<Rows, String> {
        let mut rows = Rows::new();
        for (_, file) in prices::files(self.store)? {
            rows.extend(
                file.rows
                    .into_iter()
                    .filter(|((_, symbol), _)| self.levels.contains_key(symbol)),
            );
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::fake::*;

    #[test]
    fn one_row_replaces_ten_years() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let levels = BTreeMap::from([(
            "VIX".to_owned(),
            Level {
                yahoo: None,
                fred: Some("VIXCLS".into()),
            },
        )]);
        let build = |days: &[(Date, &str)]| {
            let days: Vec<_> = days
                .iter()
                .map(|(day, value)| json!({"date": day, "value": value}))
                .collect();
            let answers = move |_: &str| Ok(json!({"observations": days}));
            let job = Levels {
                ask: &Fake(&answers),
                store: &store,
                levels: &levels,
                fred_key: Some(String::new()),
                start: THURSDAY,
                now: Timestamp::UNIX_EPOCH,
                today: MONDAY,
                run: "test",
            };
            let result = job.build();
            let file = PriceFile::from_parquet(store.read(FILE).unwrap().unwrap()).unwrap();
            (result, file.rows.values().map(|bar| bar.close).collect::<Vec<_>>())
        };
        assert_eq!(
            build(&[(THURSDAY, "15.5"), (FRIDAY, "16"), (MONDAY, ".")]),
            (Ok(()), vec![15.5, 16.0])
        );
        let (result, closes) = build(&[(MONDAY, "17")]);
        assert_eq!(closes, [15.5, 16.0]);
        result.unwrap_err();
    }
}

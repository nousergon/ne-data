//! What the store knows about a finding. The freshness checks use the same lists, even when a read failed.

use std::{
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, BTreeSet},
};

use jiff::{Timestamp, ToSpan, civil::Date};
use serde_json::{Value, json};

use super::Stored;
use crate::{
    delisted::Delisted, dividends::Dividends, raw_show, securities::Securities, sources::polygon, splits::Splits,
};

const NEAR: i64 = 30;

#[derive(Default)]
pub struct Files {
    vendor: RefCell<BTreeMap<Date, Result<Option<Answer>, String>>>,
    register: OnceCell<Result<Securities, String>>,
    delisted: OnceCell<Result<Delisted, String>>,
    splits: OnceCell<Result<Splits, String>>,
    dividends: OnceCell<Result<Dividends, String>>,
}

struct Answer {
    at: Timestamp,
    symbols: BTreeSet<String>,
}

fn read<'a, T>(
    cell: &'a OnceCell<Result<T, String>>,
    file: &str,
    load: impl FnOnce() -> Result<T, String>,
) -> Result<&'a T, &'a str> {
    cell.get_or_init(|| load().map_err(|_| format!("can't read {file}")))
        .as_ref()
        .map_err(String::as_str)
}

impl Stored<'_> {
    pub(super) fn register(&self) -> Result<&Securities, &str> {
        read(&self.files.register, crate::securities::FILE, || {
            Securities::read(self.store)
        })
    }

    pub(super) fn delisted(&self) -> Result<&Delisted, &str> {
        read(&self.files.delisted, crate::delisted::FILE, || {
            Delisted::read(self.store)
        })
    }

    pub(super) fn splits(&self) -> Result<&Splits, &str> {
        read(&self.files.splits, crate::splits::FILE, || Splits::read(self.store))
    }

    fn answer(&self, day: Date) -> Result<Option<Answer>, String> {
        let path = polygon::day_path(day);
        let mut newest = None;
        let last = self.today.min(day.saturating_add(5.days()));
        for run in day.series(1.day()).take_while(|run| *run <= last) {
            raw_show::visit(self.store, run, &path, |file, at, source, url, body| {
                if source == polygon::NAME
                    && url::Url::parse(url).is_ok_and(|url| url.path() == path)
                    && newest.as_ref().is_none_or(|(before, _, _)| at >= *before)
                {
                    newest = Some((at, file.to_owned(), body.to_vec()));
                }
            })?;
        }
        let Some((at, file, body)) = newest else {
            return Ok(None);
        };
        let bars = polygon::kept_day(&body).map_err(|_| format!("can't read {file}"))?;
        Ok(Some(Answer {
            at,
            symbols: bars.into_keys().collect(),
        }))
    }

    pub(super) fn evidence(
        &self,
        check: &str,
        symbol: &str,
        day: Date,
        errors: &mut BTreeSet<String>,
    ) -> Result<String, &str> {
        let first = day.saturating_sub(NEAR.days());
        let last = day.saturating_add(NEAR.days());
        let near = first..=last;
        let delisted: Vec<_> = self
            .delisted()?
            .of(symbol)
            .iter()
            .filter(|row| near.contains(&row.day))
            .map(|row| json!({"day": row.day, "name": row.name}))
            .collect();

        let register = self.register()?;
        let names = register.names(&register.id(symbol, day));
        let [current, withdrawn] = self.splits()?.of(&names);
        let mut splits = Vec::new();
        for (list, withdrawn) in [(current, false), (withdrawn, true)] {
            for (day, split) in list.range(near.clone()) {
                splits.push(json!({"day": day, "from": split.from, "to": split.to, "withdrawn": withdrawn}));
            }
        }
        let dividends = read(&self.files.dividends, crate::dividends::FILE, || {
            Dividends::read(self.store)
        })?;
        let dividends: Vec<_> = dividends
            .between(first, last)
            .filter(|row| row.symbol == symbol)
            .map(|row| json!({"day": row.ex, "amount": row.amount, "currency": row.currency}))
            .collect();

        // The register supplies a fallback name for looking up splits even for an unregistered ticker.
        let known = register
            .entries()
            .iter()
            .any(|entry| entry.tickers.values().any(|ticker| ticker == symbol));
        let names = if known { names } else { Vec::new() };
        let mut evidence = json!({"delisted": delisted, "names": names, "splits": splits, "dividends": dividends});
        if matches!(check, "missing" | "corrected") {
            let mut answers = self.files.vendor.borrow_mut();
            evidence["vendor"] = match answers.entry(day).or_insert_with(|| self.answer(day)) {
                Ok(Some(answer)) => json!({
                    "day": day, "answered_at": answer.at, "had_symbol": answer.symbols.contains(symbol)
                }),
                Ok(None) => Value::Null,
                Err(error) => {
                    errors.insert(error.clone());
                    Value::Null
                }
            };
        }
        Ok(evidence.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        checks::{Problem, tests::Desk},
        fake::{FRIDAY, MONDAY, WEDNESDAY, polygon_answer},
        raw_show::tests::{VISITS, keep},
    };

    fn prices(_: &Stored) -> Result<Vec<Problem>, String> {
        Ok(["GONE", "QTEST-X", "QZERO"]
            .map(|symbol| Problem::at(symbol, Some(WEDNESDAY), "price problem".into()))
            .into())
    }

    fn vendor(line: &Value) -> Value {
        let evidence: Value = serde_json::from_str(line["evidence"].as_str().unwrap()).unwrap();
        evidence.get("vendor").unwrap().clone()
    }

    #[test]
    fn an_older_answer_or_a_zero_close_blames_the_wrong_side() {
        let desk = Desk::new(&[]);
        let url = format!("https://example.com{}?adjusted=false", polygon::day_path(WEDNESDAY));
        let old = polygon_answer(&[("GONE", 2.0)]).to_string();
        let new = polygon_answer(&[("QTEST.X", 3.0), ("QZERO", 0.0)]).to_string();
        keep(
            &desk.store,
            "raw/2026-03-04/first.parquet",
            &[("2026-03-04T20:00:00Z", "polygon", &url, old.as_bytes())],
        );
        let at = "2026-03-05T12:00:00Z";
        keep(
            &desk.store,
            "raw/2026-03-05/second.parquet",
            &[
                (at, "polygon", &url, new.as_bytes()),
                ("2026-03-05T10:00:00Z", "polygon", &url, old.as_bytes()),
                (
                    "2026-03-05T13:00:00Z",
                    "polygon",
                    "https://example.com/other",
                    b"broken",
                ),
            ],
        );
        desk.store
            .write("raw/2026-03-10/late.parquet", "broken".into())
            .unwrap();
        for check in ["missing", "corrected"] {
            let lines = desk.warnings(check, prices, MONDAY.saturating_add(1.day()));
            assert_eq!(lines.len(), 3);
            for (line, had) in lines.iter().zip([false, true, false]) {
                assert_eq!(
                    vendor(line),
                    json!({"day": WEDNESDAY, "answered_at": at, "had_symbol": had})
                );
            }
        }
    }

    #[test]
    fn a_broken_answer_looks_like_a_missing_symbol_or_repeats_the_warning() {
        let desk = Desk::new(&[]);
        let url = format!("https://example.com{}", polygon::day_path(WEDNESDAY));
        let file = "raw/2026-03-09/last.parquet";
        keep(
            &desk.store,
            file,
            &[
                ("2026-03-09T10:00:00Z", "polygon", &url, br#"{"results":[]}"#),
                ("2026-03-09T11:00:00Z", "polygon", &url, b"broken"),
            ],
        );
        assert_eq!(desk.warnings("missing", prices, FRIDAY).len(), 3);
        let check_warning = || {
            let lines = desk.warnings("missing", prices, MONDAY);
            assert_eq!(lines.len(), 4);
            assert!(lines[..3].iter().all(|line| vendor(line).is_null()));
            assert_eq!(lines[3]["check"], "missing");
            assert_eq!(lines[3]["problem"], format!("can't read {file}"));
        };
        check_warning();
        for body in [
            r#"{}"#,
            r#"{"status":"ERROR","results":[]}"#,
            r#"{"resultsCount":1,"results":[]}"#,
        ] {
            keep(
                &desk.store,
                file,
                &[("2026-03-09T11:00:00Z", "polygon", &url, body.as_bytes())],
            );
            check_warning();
        }
        desk.store.write(file, "broken".into()).unwrap();
        check_warning();
    }

    #[test]
    fn raw_is_searched_without_a_price_finding_or_again_for_each_symbol() {
        let desk = Desk::new(&[]);
        VISITS.set(0);
        desk.warnings("other", prices, WEDNESDAY);
        assert_eq!(VISITS.get(), 0);
        desk.warnings("missing", prices, WEDNESDAY);
        assert_eq!(VISITS.get(), 1);
    }
}

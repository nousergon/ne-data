//! What the store knows about a finding. The freshness checks use the same lists, even when a read failed.

use std::cell::OnceCell;

use jiff::{ToSpan, civil::Date};
use serde_json::json;

use super::Stored;
use crate::{delisted::Delisted, dividends::Dividends, securities::Securities, splits::Splits};

const NEAR: i64 = 30;

#[derive(Default)]
pub struct Files {
    register: OnceCell<Result<Securities, String>>,
    delisted: OnceCell<Result<Delisted, String>>,
    splits: OnceCell<Result<Splits, String>>,
    dividends: OnceCell<Result<Dividends, String>>,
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

    pub(super) fn evidence(&self, symbol: &str, day: Date) -> Result<String, &str> {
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
        Ok(json!({"delisted": delisted, "names": names, "splits": splits, "dividends": dividends}).to_string())
    }
}

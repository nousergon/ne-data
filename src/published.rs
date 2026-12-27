//! Which table readers had at a past moment: the newest record in `panel/published/` whose `published_at` is not
//! after it. Records are never changed, so finding it needs only the store, asks no source and writes nothing.

use jiff::Timestamp;

use crate::{
    panel::{self, Published},
    store::Store,
};

/// The newest record published no later than `at`, or the newest of all when `at` is none.
pub fn read(store: &Store, at: Option<Timestamp>) -> Result<Option<(u32, Published)>, String> {
    let mut found: Option<(u32, Published)> = None;
    for name in store.list(panel::PUBLISHED)? {
        let path = format!("{}/{}", panel::PUBLISHED, name);
        let number = name.strip_suffix(".json").and_then(|number| number.parse().ok());
        let number = number.ok_or_else(|| format!("{path} has no number"))?;
        let file = store.read(&path)?.ok_or_else(|| format!("{name} is gone"))?;
        let record: Published = serde_json::from_slice(&file).map_err(|e| format!("can't read {path}: {e}"))?;
        if at.is_some_and(|at| record.published_at > at) {
            continue;
        }
        let newer = match &found {
            Some((old_number, old)) => (record.published_at, number) > (old.published_at, *old_number),
            None => true,
        };
        if newer {
            found = Some((number, record));
        }
    }
    Ok(found)
}

/// Prints the record that was in use at `at`, or the newest when `at` is none.
pub fn run(store: &Store, at: Option<Timestamp>) -> Result<(), String> {
    let (_, record) = read(store, at)?.ok_or_else(|| match at {
        Some(at) => format!("no table was published by {at}"),
        None => "no table was ever published".into(),
    })?;
    println!("{}", serde_json::to_string(&record).map_err(|e| e.to_string())?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn publish(store: &Store, number: u32, published_at: &str, prices: &str) {
        let record = json!({
            "version": 1,
            "day": "2026-03-06",
            "run": "",
            "published_at": published_at,
            "prices": prices,
            "adjustments": "",
            "contributions": "",
            "members": null,
            "rows": 1,
        });
        store
            .write(
                &format!("{}/{number:08}.json", panel::PUBLISHED),
                record.to_string().into(),
            )
            .unwrap();
    }

    #[test]
    fn a_test_of_the_past_reads_a_newer_table() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        publish(&store, 1, "2026-03-06T20:00:00Z", "panel/one.parquet");
        publish(&store, 2, "2026-03-06T21:00:00Z", "panel/two.parquet");
        let at = |text: &str| text.parse::<Timestamp>().unwrap();
        let prices = |at: Option<Timestamp>| read(&store, at).unwrap().map(|(_, record)| record.prices);
        assert_eq!(prices(Some(at("2026-03-06T19:59:59Z"))), None);
        assert_eq!(
            prices(Some(at("2026-03-06T20:00:00Z"))),
            Some("panel/one.parquet".into())
        );
        assert_eq!(
            prices(Some(at("2026-03-06T21:00:00Z"))),
            Some("panel/two.parquet".into())
        );
        assert_eq!(prices(None), Some("panel/two.parquet".into()));
    }
}

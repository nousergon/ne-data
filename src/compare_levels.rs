//! Compare each series with another collector's figure as of the day it was fetched.

use std::{collections::BTreeMap, fs, io::Write, path::Path};

use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{bar::PriceFile, config::Level, levels::FILE, store::Store};

const ROUNDING: f64 = 0.005;

#[derive(Deserialize)]
struct Figures {
    fetched_at: String,
    #[serde(flatten)]
    values: BTreeMap<String, Value>,
}

// Jiff also accepts abbreviated times and offsets. Require the RFC 3339 separators and seconds.
fn fetched_at(text: &str) -> Option<Timestamp> {
    let (time, suffix) = text.split_at_checked(19)?;
    if !matches!(time.get(10..11), Some("T" | "t")) || time.get(16..17) != Some(":") {
        return None;
    }
    let offset = match suffix.strip_prefix('.') {
        Some(fraction) => fraction.trim_start_matches(|c: char| c.is_ascii_digit()),
        None => suffix,
    };
    match offset.as_bytes() {
        [b'Z' | b'z'] | [b'+' | b'-', _, _, b':', _, _] => text.parse().ok(),
        _ => None,
    }
}

pub fn run(
    store: &Store,
    levels: &BTreeMap<String, Level>,
    file: &Path,
    id: &str,
    mut out: impl Write,
) -> Result<(), String> {
    let bytes = fs::read(file).map_err(|_| "can't read the figures")?;
    let figures: Figures =
        serde_json::from_slice(&bytes).map_err(|_| "invalid JSON or missing or invalid fetched_at")?;
    let through = fetched_at(&figures.fetched_at)
        .ok_or("invalid fetched_at")?
        .in_tz("America/New_York")
        .map_err(|_| "can't date fetched_at")?
        .date();
    let file = PriceFile::read(store, FILE)
        .map_err(|_| format!("can't read {FILE}"))?
        .ok_or_else(|| format!("no {FILE}"))?;
    let mut newest = BTreeMap::new();
    for ((day, name), bar) in file.rows.iter().rev() {
        if *day <= through {
            newest.entry(name).or_insert((*day, bar.close));
        }
    }

    // The flattened tracing log reserves "level" for severity and omits absent fields.
    let mut line = |value: Value| writeln!(out, "{value}").map_err(|_| "can't write the comparison");
    let (mut same, mut differs, mut not_compared) = (0, 0, 0);
    for (name, level) in levels {
        let Some(old) = &level.old else {
            not_compared += 1;
            continue;
        };
        let (day, ours) = newest.get(name).copied().unzip();
        let ours = ours.filter(|value| value.is_finite());
        let theirs = figures.values.get(old).and_then(Value::as_f64);
        // Allow for the representation error at exactly 0.005, as in compare.
        if ours
            .zip(theirs)
            .is_some_and(|(a, b)| (a - b).abs() <= ROUNDING + f64::EPSILON * a.abs().max(b.abs()))
        {
            same += 1;
        } else {
            differs += 1;
            line(json!({"run": id, "message": "level differs", "level": name, "day": day,
                        "ours": ours, "theirs": theirs}))?;
        }
    }
    line(
        json!({"run": id, "message": "levels compared", "same": same, "differs": differs,
                "not_compared": not_compared}),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;
    use crate::bar::{Bar, Source};

    fn compare(settings: &str, figures: Value) -> Result<Vec<Value>, String> {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&format!("file://{}", folder.path().display())).unwrap();
        let row = |day, name: &str, close| {
            let bar = Bar {
                open: None,
                high: None,
                low: None,
                close,
                volume: None,
                vwap: None,
                dividend: None,
                source: Source::Fred,
            };
            ((date(2028, 3, day), name.to_owned()), bar)
        };
        let file = PriceFile {
            rows: [
                row(1, "ZQVOL", 15.70),
                row(2, "ZQVOL", 15.68),
                row(3, "ZQRATE", -1.2),
                row(4, "ZQVOL", 15.70),
            ]
            .into(),
            about: Default::default(),
        };
        store.write(FILE, file.to_parquet().unwrap()).unwrap();
        let path = folder.path().join("weekly.json");
        fs::write(&path, figures.to_string()).unwrap();
        let mut out = Vec::new();
        run(&store, &toml::from_str(settings).unwrap(), &path, "test", &mut out)?;
        Ok(std::str::from_utf8(&out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect())
    }

    #[test]
    fn a_later_close_hides_a_difference_before_midnight_in_new_york() {
        let lines = compare(
            r#"ZQVOL = { old = "vol" }
               ZQRATE = { old = "rate" }
               ZQOTHER = { fred = "other" }"#,
            json!({"fetched_at": "2028-03-04T02:00:00.125Z", "vol": 15.70, "rate": -1.205}),
        )
        .unwrap();
        assert_eq!(
            lines,
            [
                json!({"run":"test", "message":"level differs", "level":"ZQVOL", "day":"2028-03-02",
                   "ours":15.68, "theirs":15.70}),
                json!({"run":"test", "message":"levels compared", "same":1, "differs":1, "not_compared":1}),
            ]
        );
    }

    #[test]
    fn a_missing_value_on_either_side_counts_as_same() {
        let lines = compare(
            r#"ZQRATE = { old = "rate" }
               ZQVOL = { old = "vol" }"#,
            json!({"fetched_at": "2028-03-02T18:00:00-05:00", "rate": 0}),
        )
        .unwrap();
        assert_eq!(lines[0].get("ours"), Some(&Value::Null));
        assert_eq!(lines[0]["theirs"], 0.0);
        assert_eq!(lines[1]["ours"], 15.68);
        assert_eq!(lines[1].get("theirs"), Some(&Value::Null));
        assert_eq!(lines[2]["differs"], 2);
    }

    #[test]
    fn missing_or_invalid_fetched_at_uses_the_latest_close() {
        for figures in [
            json!({}),
            json!({"fetched_at":"bad"}),
            json!({"fetched_at":"2028-03-04T02:00Z"}),
        ] {
            assert!(
                compare(r#"ZQVOL = { old = "vol" }"#, figures)
                    .unwrap_err()
                    .contains("fetched_at")
            );
        }
    }
}

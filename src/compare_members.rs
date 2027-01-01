//! Compare each index separately. A symbol can belong to both on the same day.

use std::{collections::BTreeMap, fs, path::Path};

use jiff::civil::Date;
use serde_json::Value;
use tracing::{info, warn};

use crate::{members_on, store::Store};

const INDEXES: [(&str, &str); 2] = [("sp500", "sp500_tickers"), ("sp400", "sp400_tickers")];

fn symbol(text: &str) -> String {
    text.replace('.', "-")
}

fn nonblank(text: &str) -> bool {
    !text.trim().is_empty()
}

fn labels<'a>(file: &'a Value, key: &str) -> Result<BTreeMap<String, &'a str>, String> {
    let mut labels = BTreeMap::new();
    for (name, value) in file[key]
        .as_object()
        .ok_or_else(|| format!("missing or invalid {key}"))?
    {
        let label = value.as_str().ok_or_else(|| format!("invalid text in {key}"))?;
        if !nonblank(name) || labels.insert(symbol(name), label).is_some() {
            return Err(format!("invalid symbol in {key}"));
        }
    }
    Ok(labels)
}

pub fn run(store: &Store, file: &Path) -> Result<(), String> {
    let bytes = fs::read(file).map_err(|_| "can't read member file")?;
    let file: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid member JSON")?;
    let date = file["date"].as_str().ok_or("missing or invalid date")?;
    let day: Date = date.parse().map_err(|_| "invalid date")?;
    if day.to_string() != date || day.year() < 0 {
        return Err("invalid date".into());
    }
    let sectors = labels(&file, "sector_map")?;
    let industries = labels(&file, "sub_industry_map")?;
    let mut theirs = BTreeMap::new();
    for (index, key) in INDEXES {
        for value in file[key]
            .as_array()
            .ok_or_else(|| format!("missing or invalid {key}"))?
        {
            let name = value
                .as_str()
                .filter(|s| nonblank(s))
                .ok_or_else(|| format!("invalid text in {key}"))?;
            if theirs.insert((index, symbol(name)), name).is_some() {
                return Err(format!("duplicate symbol in {key}"));
            }
        }
    }

    // Only the two absence errors are safe to print. Other errors can include store or file contents.
    let members = members_on::on(store, day).map_err(|error| {
        if error.starts_with("no member list exists on ") || error == "there are no member lists yet" {
            error
        } else {
            "can't read our member list".into()
        }
    })?;
    let mut ours = BTreeMap::new();
    let mut spelling = BTreeMap::new();
    for member in &members {
        let name = symbol(&member.symbol);
        spelling.insert(name.clone(), member.symbol.as_str());
        let index = member.index.as_str();
        if INDEXES.iter().any(|&(i, _)| i == index) && ours.insert((index, name), member).is_some() {
            return Err("duplicate member in our list".into());
        }
    }
    if ours.is_empty() && theirs.is_empty() {
        return Err("no members to compare".into());
    }
    let mut differences = Vec::new();
    let mut same = 0;
    for (key, member) in ours {
        let (index, ref name) = key;
        let ticker = member.symbol.as_str();
        if theirs.remove(&key).is_none() {
            differences.push((ticker, index, "only ours", index, ""));
            continue;
        }
        let before = differences.len();
        for (what, our, their) in [
            ("sector", member.sector.as_deref(), sectors.get(name)),
            ("industry", member.industry.as_deref(), industries.get(name)),
        ] {
            let our = our.filter(|s| nonblank(s));
            let their = their.copied().filter(|s| nonblank(s));
            if our.is_none() || our != their {
                differences.push((
                    ticker,
                    index,
                    what,
                    our.unwrap_or("unknown"),
                    their.unwrap_or("unknown"),
                ));
            }
        }
        if differences.len() == before {
            same += 1;
        }
    }
    for ((index, name), ticker) in theirs {
        differences.push((
            spelling.get(&name).copied().unwrap_or(ticker),
            index,
            "only theirs",
            "",
            index,
        ));
    }
    for &(symbol, index, what, ours, theirs) in &differences {
        warn!(symbol, index, what, ours, theirs, "member differs");
    }
    info!(day = %day, same, differs = differences.len(), "members compared");
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use serde_json::json;

    use super::*;

    fn other() -> Value {
        json!({
            "date": "2028-03-03",
            "sp500_tickers": ["ZQB-A"],
            "sp400_tickers": [],
            "sector_map": {"ZQB.A": "Clouds"},
            "sub_industry_map": {"ZQB-A": "Cirrus"}
        })
    }

    fn compare(file: Value) -> (Result<(), String>, Vec<Value>) {
        with_industry(file, json!("Cirrus"))
    }

    fn with_industry(file: Value, industry: Value) -> (Result<(), String>, Vec<Value>) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path();
        let config = path.join("collector.toml");
        fs::write(
            &config,
            format!(
                "store = 'file://{}'\nsymbols = 'unused'\nhistory_start = '2028-01-01'",
                path.display()
            ),
        )
        .unwrap();
        let list = json!({
            "run": "", "written_at": "2028-03-02T22:15:00Z", "joined": [], "left": [], "without_sector": [],
            "members": [{
                "symbol": "ZQB.A", "index": "sp500", "name": "Cloud Nine", "sector": "Clouds",
                "industry": industry, "weight": 1.0, "as_of": "2028-03-02", "ids": []
            }]
        });
        fs::create_dir(path.join("members")).unwrap();
        fs::write(path.join("members/2028-03-02T221500Z.json"), list.to_string()).unwrap();
        let input = path.join("other.json");
        fs::write(&input, file.to_string()).unwrap();
        let command = crate::Command::parse_from([
            "ne-data",
            "--config",
            config.to_str().unwrap(),
            "compare-members",
            input.to_str().unwrap(),
        ]);
        let log = tempfile::NamedTempFile::new().unwrap();
        let result = tracing::subscriber::with_default(crate::json_log(log.reopen().unwrap()), || {
            crate::run(&command, "test").map_err(|e| e.to_string())
        });
        let lines = fs::read_to_string(log.path())
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        (result, lines)
    }

    #[test]
    fn a_changed_sector_logs_just_one_difference() {
        let mut file = other();
        file["sector_map"]["ZQB.A"] = json!("Stars");
        let (result, lines) = compare(file);
        result.unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["message"], "member differs");
        assert_eq!(lines[0]["symbol"], "ZQB.A");
        assert_eq!(lines[0]["what"], "sector");
        assert_eq!(lines[0]["ours"], "Clouds");
        assert_eq!(lines[0]["theirs"], "Stars");
        assert_eq!(lines[1]["message"], "members compared");
        assert_eq!(lines[1]["day"], "2028-03-03");
        assert_eq!(lines[1]["same"], 0);
        assert_eq!(lines[1]["differs"], 1);
    }

    #[test]
    fn a_match_in_one_index_does_not_hide_an_extra_membership() {
        let mut file = other();
        file["sp400_tickers"] = json!(["ZQB-A"]);
        let (result, lines) = compare(file);
        result.unwrap();
        assert_eq!(lines[0]["symbol"], "ZQB.A");
        assert_eq!(lines[0]["what"], "only theirs");
        assert_eq!(lines[0]["theirs"], "sp400");
        assert_eq!(lines[1]["same"], 1);
        assert_eq!(lines[1]["differs"], 1);
    }

    #[test]
    fn a_missing_industry_is_unknown_and_a_malformed_one_stays_private() {
        let (result, lines) = with_industry(other(), Value::Null);
        result.unwrap();
        assert_eq!(lines[0]["what"], "industry");
        assert_eq!(lines[0]["ours"], "unknown");
        assert_eq!(lines[1]["same"], 0);

        let (result, lines) = with_industry(other(), json!(123456));
        assert_eq!(result.unwrap_err(), "can't read our member list");
        assert!(lines.is_empty());
    }

    #[test]
    fn missing_or_blank_labels_report_differences_instead_of_stopping() {
        for (labels, industry) in [
            (json!({}), json!("Cirrus")),
            (json!({"ZQB-A": "  ", "ZQC": ""}), Value::Null),
        ] {
            let mut file = other();
            file["sector_map"] = labels.clone();
            file["sub_industry_map"] = labels;
            let (result, lines) = with_industry(file, industry);
            result.unwrap();
            for (line, what) in lines.iter().zip(["sector", "industry"]) {
                assert_eq!(line["symbol"], "ZQB.A");
                assert_eq!(line["what"], what);
                assert_eq!(line["theirs"], "unknown");
            }
            assert_eq!(lines[2]["same"], 0);
            assert_eq!(lines[2]["differs"], 2);
        }
    }

    #[test]
    fn bad_input_names_the_key_without_logging_a_comparison() {
        for (key, bad) in [
            ("date", json!("2028-03-03T12:00:00")),
            ("sp500_tickers", json!([1])),
            ("sp400_tickers", json!({})),
            ("sector_map", json!({"ZQB-A": false})),
            ("sub_industry_map", Value::Null),
        ] {
            let mut file = other();
            file[key] = bad;
            let (result, lines) = compare(file);
            assert!(result.unwrap_err().contains(key));
            assert!(lines.is_empty());
        }
    }
}

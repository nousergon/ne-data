//! The morning's record for a console, and the list of findings for whoever follows them up. It runs the checks and the
//! comparison with another collector itself, and reads the day's runs from the journal of systemd, which only the
//! machine has. Missing is unknown: a figure that no run said is null, never zero.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use bytes::Bytes;
use jiff::{Timestamp, ToSpan, ZonedDateTime};
use serde_json::{Map, Value, json};
use tracing::{info, warn};

use crate::{
    checks::{self, Found, Stored},
    compare::{self, Compared},
    store::Store,
};

/// The timer units whose runs repeat the normal run. Any other instance repairs older days by hand.
const TIMED: [&str; 4] = ["daily", "sec", "news", "quotes"];
/// A summary longer than this is cut.
const SUMMARY: usize = 1000;

pub struct Report<'a> {
    pub stored: Stored<'a>,
    /// The other collector's newest table, on this machine.
    pub old: Option<&'a Path>,
    /// `journalctl --output=json` of the units' runs.
    pub journal: &'a Path,
    /// Where the record goes.
    pub to: &'a Store,
    pub now: ZonedDateTime,
}

impl Report<'_> {
    /// Writes the findings, the record, and a copy of it for the day. Fails after writing when the record asks for
    /// attention, so that the unit that ran it turns red.
    pub fn run(&self) -> Result<(), String> {
        let found = checks::findings(&self.stored);
        let compared = self.old.map(|old| compare::compared(self.stored.store, old));
        // A journal that can't be read leaves the runs unknown, which the record says.
        let journal = fs::read_to_string(self.journal)
            .inspect_err(|_| warn!("journal not read"))
            .ok();
        let day = self.now.date().to_string();
        let published = self
            .write("findings.json", &for_follow_up(&day, &found))
            .inspect_err(|_| warn!("findings not published"))
            .is_ok();
        let compared = compared.and_then(|done| done.inspect_err(|_| warn!("not compared")).ok());
        let window = (
            at_eight(&self.now, -1)?.as_second() as f64,
            at_eight(&self.now, 0)?.as_second() as f64,
        );
        let record = record(&Inputs {
            found: &found,
            compared: compared.as_ref(),
            journal: journal.as_deref(),
            published,
            release: release(env!("CARGO_PKG_VERSION")),
            window,
            now: &self.now,
        });
        self.write("latest.json", &record)?;
        let time = self.now.strftime("%H%M%S");
        // Never over another report's copy: each run keeps its own.
        let file = serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?;
        self.to.write(&format!("days/{day}/{time}.json"), Bytes::from(file))?;
        let status = record["status"].as_str().unwrap_or_default();
        info!(
            status,
            findings = record["findings"].as_array().map_or(0, Vec::len),
            "reported"
        );
        if status == "ok" {
            Ok(())
        } else {
            Err(format!(
                "the record asks for attention: {}",
                record["summary"].as_str().unwrap_or_default()
            ))
        }
    }

    /// Over the file that is there now, or where none is.
    fn write(&self, name: &str, value: &Value) -> Result<(), String> {
        self.to.read(name)?;
        let file = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
        self.to.write(name, Bytes::from(file))
    }
}

/// 08:00 in New York on this day, or `days` before it. Figures that add up are from one to the next, so a second report
/// on the same day counts the same runs.
fn at_eight(now: &ZonedDateTime, days: i64) -> Result<Timestamp, String> {
    let day = now.date().checked_add(days.days()).map_err(|e| e.to_string())?;
    let eight = day
        .at(8, 0, 0, 0)
        .to_zoned_datetime(now.time_zone().clone())
        .map_err(|e| e.to_string())?;
    Ok(eight.timestamp())
}

/// Cargo's `0.0.1-post2` is the release `0.0.1.post2`. A build that is no release has none.
fn release(version: &str) -> Option<String> {
    (version != "0.0.0").then(|| version.replace("-post", ".post"))
}

/// The findings of the day. `day` is the report's own day, so that a reader can refuse a list of another one.
fn for_follow_up(day: &str, found: &[Found]) -> Value {
    let rows: Vec<_> = found
        .iter()
        .map(|one| {
            let day = one.day.map(|day| day.to_string());
            let item: Vec<_> = [one.symbol.as_deref(), day.as_deref()]
                .into_iter()
                .flatten()
                .filter(|part| !part.is_empty())
                .collect();
            json!({"kind": one.check, "item": item.join(" "), "problem": shown(one), "evidence": one.evidence})
        })
        .collect();
    json!({"day": day, "rows": rows})
}

/// A check that couldn't be done says why only in the log: its error may hold a library's own words.
fn shown(found: &Found) -> &str {
    if found.failed {
        "the check could not be done"
    } else {
        &found.problem
    }
}

struct Inputs<'a> {
    found: &'a [Found],
    compared: Option<&'a Compared>,
    /// None when it couldn't be read.
    journal: Option<&'a str>,
    published: bool,
    release: Option<String>,
    /// From and to, in seconds.
    window: (f64, f64),
    now: &'a ZonedDateTime,
}

/// One run of a unit, from systemd's own lines when it starts and when it ends.
#[derive(Debug, PartialEq)]
struct Run {
    id: String,
    job: String,
    /// None when the journal begins after the run did, so only its end is there.
    minutes: Option<f64>,
    ended: f64,
    result: String,
}

fn text<'a>(line: &'a Value, field: &str) -> Option<&'a str> {
    line.get(field).and_then(Value::as_str)
}

/// The journal's lines, each with its time in seconds, and how many lines aren't one with a time.
fn lines(journal: &str) -> (Vec<(f64, Value)>, usize) {
    let read: Vec<_> = journal
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let line = serde_json::from_str::<Value>(line).ok()?;
            let at = text(&line, "__REALTIME_TIMESTAMP")?.parse::<f64>().ok()? / 1e6;
            Some((at, line))
        })
        .collect();
    let unreadable = read.iter().filter(|line| line.is_none()).count();
    (read.into_iter().flatten().collect(), unreadable)
}

/// The runs that ended inside the window, oldest first.
fn runs(lines: &[(f64, Value)], (from, to): (f64, f64)) -> Vec<Run> {
    let mut started: BTreeMap<&str, Vec<(f64, &Value)>> = BTreeMap::new();
    for (at, line) in lines {
        if let (Some("start"), Some(id)) = (text(line, "JOB_TYPE"), text(line, "INVOCATION_ID")) {
            started.entry(id).or_default().push((*at, line));
        }
    }
    let mut runs: Vec<_> = started
        .into_iter()
        .filter_map(|(id, said)| {
            let ((first, start), (last, end)) = (said.first()?, said.last()?);
            // systemd's first line of a run has no result. If it has one, the run began before the journal does.
            let began = said.len() > 1 && start.get("JOB_RESULT").is_none();
            let job = text(start, "UNIT").unwrap_or_default();
            let job = job.strip_prefix("ne-data@").unwrap_or(job);
            Some(Run {
                id: id.to_owned(),
                job: job.strip_suffix(".service").unwrap_or(job).to_owned(),
                minutes: began.then(|| (last - first) / 60.0),
                ended: *last,
                result: text(end, "JOB_RESULT")?.to_owned(),
            })
        })
        .filter(|run| run.ended >= from && run.ended < to)
        .collect();
    runs.sort_by(|a, b| a.ended.total_cmp(&b.ended));
    runs
}

/// What the program said in its runs, and whether the run counts toward today's figures.
fn said(lines: &[(f64, Value)], runs: &[Run]) -> Vec<(Map<String, Value>, bool)> {
    let counted: BTreeSet<_> = runs.iter().map(|run| run.id.as_str()).collect();
    lines
        .iter()
        .filter_map(|(_, line)| {
            let said = serde_json::from_str::<Value>(text(line, "MESSAGE")?).ok()?;
            let counts = text(line, "_SYSTEMD_INVOCATION_ID").is_some_and(|run| counted.contains(run));
            match said {
                Value::Object(said) => Some((said, counts)),
                _ => None,
            }
        })
        .collect()
}

fn tenths(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

fn utc(seconds: f64) -> Value {
    Timestamp::from_second(seconds.floor() as i64)
        .map_or(Value::Null, |at| json!(at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()))
}

/// The news job logs how many stories went into each part of the digest, as one text.
fn stories(counts: Option<&Value>) -> Value {
    let counts = match counts {
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or(Value::Null),
        Some(other) => other.clone(),
        None => Value::Null,
    };
    let numbers: Option<Vec<_>> = match &counts {
        Value::Object(parts) => Some(parts.values().collect()),
        Value::Array(parts) => Some(parts.iter().collect()),
        _ => None,
    };
    numbers
        .and_then(|numbers| numbers.into_iter().map(Value::as_u64).sum::<Option<u64>>())
        .map_or(Value::Null, Value::from)
}

/// In the form of every check record of the fleet: `schema_version` 1, a status, findings, a summary and rows.
fn record(inputs: &Inputs) -> Value {
    let (lines, unreadable) = inputs.journal.map_or((Vec::new(), 0), lines);
    let runs = runs(&lines, inputs.window);
    let said = said(&lines, &runs);
    let now_of = |message: &'static str| {
        said.iter()
            .filter(move |(said, _)| said.get("message").and_then(Value::as_str) == Some(message))
    };
    let day_of = |message: &'static str| now_of(message).filter(|(_, counts)| *counts).map(|(said, _)| said);

    let mut findings: Vec<_> = inputs
        .found
        .iter()
        .map(|one| json!({"key": one.check, "detail": shown(one)}))
        .collect();
    if inputs.journal.is_none() {
        findings.push(json!({"key": "journal", "detail": "the runs could not be read, so their figures are unknown"}));
    } else if unreadable > 0 {
        findings.push(json!({"key": "journal", "detail": format!("{unreadable} lines could not be read, so the figures may lack runs")}));
    }
    if !inputs.published {
        findings.push(json!({"key": "findings", "detail": "could not publish the findings"}));
    }
    // A table without a day compares nothing.
    if inputs
        .compared
        .is_none_or(|found| found.theirs.is_none() || found.ours.is_none())
    {
        findings.push(json!({"key": "compare", "detail": "not compared with the old collector's table"}));
    }

    let mut jobs: BTreeMap<&str, Vec<&Run>> = BTreeMap::new();
    for run in &runs {
        jobs.entry(&run.job).or_default().push(run);
    }
    let failed = |runs: &[&Run]| runs.iter().filter(|run| run.result != "done").count();
    // Unknown when there is no run, or when one began before the journal.
    let minutes = |runs: &[&Run]| {
        let all: Option<Vec<f64>> = runs.iter().map(|run| run.minutes).collect();
        all.filter(|all| !all.is_empty()).map(|all| tenths(all.iter().sum()))
    };
    let mut rows: Vec<_> = jobs
        .iter()
        .filter_map(|(job, runs)| {
            let last = runs.last()?;
            Some(json!({
                "table": "job", "key": job, "runs": runs.len(), "failed": failed(runs), "minutes": minutes(runs),
                "last_ended": utc(last.ended), "last_result": last.result,
            }))
        })
        .collect();
    let compared = inputs.compared;
    rows.extend(compared.into_iter().flat_map(|found| &found.differences).map(|one| {
        json!({
            "table": "differs", "key": format!("{} {}", one.symbol, one.what), "days": one.days,
            "first": one.first.to_string(), "last": one.last.to_string(), "times": one.times, "why": one.why,
        })
    }));

    // Prices and the digest are what readers have now, so they are the newest run's, in the window or not: a rerun after
    // the report changes them for the next one. The other figures add up over the window's runs.
    let prices =
        now_of("day")
            .map(|(said, _)| said)
            .fold(None, |newest: Option<&Map<String, Value>>, said| match newest {
                Some(newest) if newest.get("day").and_then(Value::as_str) > said.get("day").and_then(Value::as_str) => {
                    Some(newest)
                }
                _ => Some(said),
            });
    let price = |field: &str| prices.and_then(|said| said.get(field)).cloned().unwrap_or(Value::Null);
    let companies: BTreeSet<String> = day_of("company")
        .map(|said| said.get("company").map_or_else(String::new, Value::to_string))
        .collect();
    let reports: Vec<u64> = day_of("holdings")
        .filter_map(|said| said.get("reports").and_then(Value::as_u64))
        .collect();
    let all: Vec<&Run> = runs.iter().collect();
    let today = inputs.now.date().to_string();
    rows.push(json!({
        "table": "day", "key": today, "day": today,
        "release": inputs.release,
        // Starting a timer instance by hand only repeats its normal run. Repairs of older days use another instance.
        "hand_runs": runs.iter().filter(|run| !TIMED.contains(&run.job.as_str())).count(),
        "prices": price("rows"), "prices_missing": price("missing"), "prices_disputed": price("disputed"),
        "companies_updated": companies.len(),
        "holder_reports": (!reports.is_empty()).then(|| reports.iter().sum::<u64>()),
        "stories_in_digest": stories(now_of("news").next_back().and_then(|(said, _)| said.get("counts"))),
        "same_as_old": compared.map(|found| found.same),
        "symbols_unlike_old": compared.map(|found| found.symbols),
        "unexplained": compared.map(|found| found.unexplained),
        "ours_last": compared.and_then(|found| found.ours.clone()),
        "theirs_last": compared.and_then(|found| found.theirs.clone()),
        "failed_runs": failed(&all),
        "minutes": minutes(&all),
    }));

    let summary = if findings.is_empty() {
        "every kind of data is complete and new".to_owned()
    } else {
        let said: Vec<_> = findings
            .iter()
            .map(|one| {
                format!(
                    "{}: {}",
                    one["key"].as_str().unwrap_or_default(),
                    one["detail"].as_str().unwrap_or_default()
                )
            })
            .collect();
        said.join("; ").chars().take(SUMMARY).collect()
    };
    let ran = utc(inputs.now.timestamp().as_second() as f64);
    json!({
        "schema_version": 1, "check_id": "ne-data-check", "label": "Market data",
        "status": if findings.is_empty() { "ok" } else { "attention" },
        "ran_at": ran, "cadence_minutes": 1440, "deep_link": null, "findings": findings,
        "summary": summary, "generated_utc": ran, "rows": rows,
    })
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;
    use crate::checks::tests::Desk;

    fn now() -> ZonedDateTime {
        date(2026, 3, 4).at(9, 30, 0, 0).in_tz("America/New_York").unwrap()
    }

    fn seconds(hour: i8, days: i64) -> i64 {
        let day = date(2026, 3, 4).checked_add(days.days()).unwrap();
        day.at(hour, 0, 0, 0)
            .in_tz("America/New_York")
            .unwrap()
            .timestamp()
            .as_second()
    }

    /// systemd's line when a run starts or ends, and one that the program said in it.
    fn journal(lines: &[Value]) -> String {
        lines.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")
    }

    fn systemd(id: &str, unit: &str, at: i64, result: Option<&str>) -> Value {
        let mut line = json!({"JOB_TYPE": "start", "INVOCATION_ID": id, "UNIT": unit, "__REALTIME_TIMESTAMP": (at * 1_000_000).to_string()});
        if let Some(result) = result {
            line["JOB_RESULT"] = json!(result);
        }
        line
    }

    fn program(run: &str, at: i64, said: Value) -> Value {
        json!({"_SYSTEMD_INVOCATION_ID": run, "MESSAGE": said.to_string(), "__REALTIME_TIMESTAMP": (at * 1_000_000).to_string()})
    }

    fn inputs<'a>(journal: &'a str, found: &'a [Found], now: &'a ZonedDateTime) -> Inputs<'a> {
        Inputs {
            found,
            compared: None,
            journal: Some(journal),
            published: true,
            release: Some("0.0.1.post2".into()),
            window: (seconds(8, -1) as f64, seconds(8, 0) as f64),
            now,
        }
    }

    fn day_row(record: &Value) -> &Value {
        record["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["table"] == "day")
            .unwrap()
    }

    #[test]
    fn a_run_that_ended_before_yesterday_morning_is_not_counted_again() {
        let now = now();
        let text = journal(&[
            systemd("old", "ne-data@daily.service", seconds(6, -1), None),
            systemd("old", "ne-data@daily.service", seconds(7, -1), Some("done")),
            program("old", seconds(7, -1), json!({"message": "holdings", "reports": 5})),
            systemd("new", "ne-data@daily.service", seconds(20, -1), None),
            systemd("new", "ne-data@daily.service", seconds(20, -1) + 90, Some("failed")),
            program("new", seconds(20, -1), json!({"message": "holdings", "reports": 2})),
            systemd("hand", "ne-data@back.service", seconds(21, -1), None),
            systemd("hand", "ne-data@back.service", seconds(21, -1) + 60, Some("done")),
        ]);
        let record = record(&inputs(&text, &[], &now));
        let jobs: Vec<_> = record["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["table"] == "job")
            .collect();
        assert_eq!(jobs.len(), 2);
        assert_eq!(
            (
                jobs[1]["key"].as_str(),
                jobs[1]["runs"].as_u64(),
                jobs[1]["failed"].as_u64()
            ),
            (Some("daily"), Some(1), Some(1))
        );
        assert_eq!(jobs[1]["minutes"], json!(1.5));
        let day = day_row(&record);
        assert_eq!(
            (
                day["holder_reports"].as_u64(),
                day["hand_runs"].as_u64(),
                day["failed_runs"].as_u64()
            ),
            (Some(2), Some(1), Some(1))
        );
        assert_eq!(day["release"], "0.0.1.post2");
    }

    #[test]
    fn a_figure_that_no_run_said_is_unknown() {
        let now = now();
        let record = record(&inputs("", &[], &now));
        let day = day_row(&record);
        for figure in [
            "prices",
            "stories_in_digest",
            "same_as_old",
            "unexplained",
            "ours_last",
            "holder_reports",
            "minutes",
        ] {
            assert_eq!(day[figure], Value::Null, "{figure}");
        }
        // Without a comparison the record can't say the switch is safe, so it asks.
        assert_eq!(record["status"], "attention");
        assert_eq!(record["findings"][0]["key"], "compare");
    }

    #[test]
    fn a_run_that_began_before_the_journal_has_unknown_minutes() {
        let now = now();
        let text = journal(&[systemd("cut", "ne-data@daily.service", seconds(20, -1), Some("done"))]);
        let record = record(&inputs(&text, &[], &now));
        assert_eq!(day_row(&record)["minutes"], Value::Null);
        assert_eq!(day_row(&record)["failed_runs"], 0);
    }

    #[test]
    fn a_journal_cut_short_is_a_finding() {
        let now = now();
        let text = format!(
            "{}\n{{\"MESSAGE\": \"half",
            systemd("one", "ne-data@daily.service", seconds(20, -1), None)
        );
        let record = record(&inputs(&text, &[], &now));
        let keys: Vec<_> = record["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|one| one["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["journal", "compare"]);
    }

    #[test]
    fn the_digest_counts_each_part_of_the_news() {
        assert_eq!(stories(Some(&json!("{\"macro\": 3, \"tech\": 2}"))), json!(5));
        assert_eq!(stories(Some(&json!("not a count"))), Value::Null);
    }

    #[test]
    fn a_build_that_is_no_release_names_none() {
        assert_eq!(release("0.0.1-post2").as_deref(), Some("0.0.1.post2"));
        assert_eq!(release("0.0.0"), None);
    }

    #[test]
    fn a_finding_names_its_stock_and_day_for_follow_up() {
        let found = [Found {
            check: "missing",
            problem: "no price".into(),
            symbol: Some("AAA".into()),
            day: Some(date(2026, 3, 3)),
            evidence: None,
            failed: false,
        }];
        let list = for_follow_up("2026-03-04", &found);
        assert_eq!(
            list,
            json!({"day": "2026-03-04", "rows": [{"kind": "missing", "item": "AAA 2026-03-03", "problem": "no price", "evidence": null}]})
        );
    }

    #[test]
    fn a_report_that_asks_for_attention_still_writes_its_record() {
        let desk = Desk::new(&[]);
        let out = tempfile::tempdir().unwrap();
        let to = Store::open(&format!("file://{}", out.path().display())).unwrap();
        let journal = tempfile::NamedTempFile::new().unwrap();
        let report = Report {
            stored: desk.stored(crate::fake::WEDNESDAY),
            old: None,
            journal: journal.path(),
            to: &to,
            now: now(),
        };
        assert!(report.run().unwrap_err().starts_with("the record asks for attention"));
        // A second report on the same day replaces the record and keeps a copy of each.
        let again = Report {
            now: now().checked_add(1.minute()).unwrap(),
            ..report
        };
        assert!(again.run().is_err());
        assert!(to.read_json::<Value>("findings.json").unwrap().is_some());
        assert_eq!(
            to.read_json::<Value>("latest.json").unwrap().unwrap()["check_id"],
            "ne-data-check"
        );
        assert_eq!(to.list("days/2026-03-04").unwrap(), ["093000.json", "093100.json"]);
    }
}

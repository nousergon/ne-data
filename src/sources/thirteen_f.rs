//! Form 13F, in which a big holder tells the SEC what it had at the end of a quarter.

use std::collections::BTreeMap;

use jiff::{
    Timestamp,
    civil::{Date, DateTime},
};
use quick_xml::de::from_str;
use serde::Deserialize;

/// Before this day the values were in thousands of dollars.
const IN_DOLLARS: Date = jiff::civil::date(2023, 1, 3);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Paper {
    pub cusip: String,
    /// `SH` for shares, `PRN` for the amount of a bond.
    pub kind: String,
    /// `Put` or `Call`. The amount is then that of the shares behind the option.
    pub option: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Held {
    pub amount: f64,
    /// In dollars, as the holder says.
    pub value: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// The last day of the quarter that it is about.
    pub period: Date,
    pub filed: Date,
    pub accepted: Timestamp,
    /// `RESTATEMENT` replaces the holder's report, `NEW HOLDINGS` adds to it. `None` if it isn't an amendment.
    pub amendment: Option<String>,
    /// A holder names the same paper once for each of its managers. We keep the sum.
    pub held: BTreeMap<Paper, Held>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Submission {
    form_data: Form,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Form {
    cover_page: Cover,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cover {
    report_calendar_or_quarter: String,
    amendment_info: Option<Amendment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Amendment {
    amendment_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Table {
    #[serde(default)]
    info_table: Vec<Line>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Line {
    cusip: String,
    value: f64,
    shrs_or_prn_amt: Amount,
    put_call: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Amount {
    ssh_prnamt: f64,
    ssh_prnamt_type: String,
}

/// Reads the whole text of a filing: a header, the form, and the table.
pub fn report(text: &str) -> Option<Report> {
    let header = |name: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(name))
            .map(str::trim)
    };
    let accepted = DateTime::strptime("%Y%m%d%H%M%S", header("<ACCEPTANCE-DATETIME>")?).ok()?;
    let filed = Date::strptime("%Y%m%d", header("FILED AS OF DATE:")?).ok()?;
    let mut parts = text
        .split("<XML>")
        .skip(1)
        .filter_map(|part| part.split("</XML>").next());
    let cover = from_str::<Submission>(parts.next()?.trim()).ok()?.form_data.cover_page;
    let mut held: BTreeMap<Paper, Held> = BTreeMap::new();
    if let Some(table) = parts.next() {
        for line in from_str::<Table>(table.trim()).ok()?.info_table {
            let paper = Paper {
                // Some leave out the zeros in front.
                cusip: format!("{:0>9}", line.cusip.trim().to_uppercase()),
                kind: line.shrs_or_prn_amt.ssh_prnamt_type.trim().to_uppercase(),
                option: line
                    .put_call
                    .map(|option| option.trim().to_owned())
                    .filter(|option| !option.is_empty()),
            };
            let sum = held.entry(paper).or_default();
            sum.amount += line.shrs_or_prn_amt.ssh_prnamt;
            sum.value += line.value * if filed < IN_DOLLARS { 1000.0 } else { 1.0 };
        }
    }
    Some(Report {
        period: Date::strptime("%m-%d-%Y", cover.report_calendar_or_quarter.trim()).ok()?,
        filed,
        accepted: accepted.in_tz("America/New_York").ok()?.timestamp(),
        amendment: cover.amendment_info.and_then(|info| info.amendment_type),
        held,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(filed: &str, lines: &[(&str, f64, &str)]) -> String {
        let line = |(cusip, amount, option): &(&str, f64, &str)| {
            format!(
                "<n:infoTable><n:cusip>{cusip}</n:cusip><n:value>7</n:value><n:shrsOrPrnAmt><n:sshPrnamt>{amount}</n:sshPrnamt>\
                 <n:sshPrnamtType>SH</n:sshPrnamtType></n:shrsOrPrnAmt>{option}</n:infoTable>"
            )
        };
        let lines: String = lines.iter().map(line).collect();
        format!(
            "<ACCEPTANCE-DATETIME>20260306173000\nFILED AS OF DATE:\t\t{filed}\n<XML>\n<edgarSubmission><formData><coverPage>\
             <reportCalendarOrQuarter>12-31-2025</reportCalendarOrQuarter></coverPage></formData></edgarSubmission></XML>\
             <XML>\n<n:informationTable xmlns:n=\"x\">{lines}</n:informationTable></XML>"
        )
    }

    #[test]
    fn an_option_counts_as_shares_and_thousands_as_dollars() {
        let lines = [
            ("037833100", 1.0, ""),
            ("37833100", 2.0, ""),
            ("037833100", 3.0, "<n:putCall>Put</n:putCall>"),
            ("037833100", 1.0, "<n:putCall> Put</n:putCall>"),
        ];
        let sums = |filed| {
            let report = report(&text(filed, &lines)).unwrap();
            report
                .held
                .into_values()
                .map(|held| (held.amount, held.value))
                .collect::<Vec<_>>()
        };
        assert_eq!(sums("20260309"), [(3.0, 14.0), (4.0, 14.0)]);
        assert_eq!(sums("20221230"), [(3.0, 14000.0), (4.0, 14000.0)]);
    }

    #[test]
    fn a_report_counts_before_anybody_could_read_it() {
        let report = report(&text("20260309", &[])).unwrap();
        assert_eq!(report.accepted.to_string(), "2026-03-06T22:30:00Z");
        assert_eq!(report.filed, crate::fake::MONDAY);
    }
}

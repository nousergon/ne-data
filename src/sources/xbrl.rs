//! The numbers in one filing, read from the filing itself. The SEC's own collection of them (`companyfacts`) lacks
//! the newest reports of some companies for months, and never says so.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
};

use jiff::civil::Date;
use quick_xml::{
    NsReader,
    events::{BytesStart, Event},
    name::{Namespace, ResolveResult},
};

use super::sec::Fact;

/// The common vocabularies, by the start of their address. A company's own words can't be compared, so the SEC's
/// collection has none either.
const FAMILIES: [(&str, &str); 8] = [
    ("http://fasb.org/us-gaap/", "us-gaap"),
    ("http://fasb.org/srt/", "srt"),
    ("http://xbrl.sec.gov/dei/", "dei"),
    // Until 2010.
    ("http://xbrl.us/us-gaap/", "us-gaap"),
    ("http://xbrl.us/dei/", "dei"),
    ("http://xbrl.sec.gov/ecd/", "ecd"),
    ("http://xbrl.sec.gov/invest/", "invest"),
    ("https://xbrl.ifrs.org/taxonomy/", "ifrs-full"),
];

/// What a number is about: from when, until when.
#[derive(Clone, Copy, Default)]
struct Period {
    start: Option<Date>,
    end: Option<Date>,
    /// Only a part of the company, such as one of its divisions.
    part: bool,
}

struct Number {
    concept: String,
    context: String,
    unit: String,
    value: f64,
    /// To how many decimals it is exact: `-6` in millions.
    exact: i32,
}

/// `None` if it isn't such a file. One whose numbers are all about parts of the company, or
/// in its own words, has none. The facts come without the day on which they were filed, which the file can't know.
pub fn facts(file: &str, accession: &str, form: &str, filed: Date) -> Option<Vec<Fact>> {
    let mut reader = NsReader::from_str(file);
    let mut periods: HashMap<String, Period> = HashMap::new();
    let mut units: HashMap<String, String> = HashMap::new();
    let mut numbers = Vec::new();
    let mut focus: BTreeMap<&str, String> = BTreeMap::new();
    // What we are in: a context or a unit.
    let (mut inside, mut period, mut unit) = (String::new(), Period::default(), String::new());
    loop {
        let (space, event) = reader.read_resolved_event().ok()?;
        match event {
            Event::Start(tag) => {
                let name = tag.local_name().as_ref().to_owned();
                let family = family(&space);
                match name.as_str() {
                    "context" | "unit" => {
                        (inside, period, unit) = (attribute(&tag, "id")?, Period::default(), String::new());
                    }
                    "segment" | "scenario" => period.part = true,
                    "startDate" => period.start = day(&mut reader, &tag),
                    "endDate" | "instant" => period.end = day(&mut reader, &tag),
                    "measure" => {
                        let measure = text(&mut reader, &tag)?;
                        unit.push_str(measure.rsplit(':').next()?);
                    }
                    "unitDenominator" => unit.push('/'),
                    "DocumentFiscalYearFocus" if family.is_some() => {
                        focus.insert("year", text(&mut reader, &tag)?);
                    }
                    "DocumentFiscalPeriodFocus" if family.is_some() => {
                        focus.insert("period", text(&mut reader, &tag)?);
                    }
                    _ => {
                        // Only a number has a unit.
                        if let (Some(family), Some(unit)) = (family, attribute(&tag, "unitRef")) {
                            let context = attribute(&tag, "contextRef")?;
                            if let Ok(value) = text(&mut reader, &tag)?.parse() {
                                numbers.push(Number {
                                    concept: format!("{family}:{name}"),
                                    context,
                                    unit,
                                    value,
                                    // `INF` is exact, and old files may not say.
                                    exact: attribute(&tag, "decimals")
                                        .map_or(i32::MIN, |decimals| decimals.parse().unwrap_or(i32::MAX)),
                                });
                            }
                        }
                    }
                }
            }
            Event::End(tag) => match tag.local_name().as_ref() {
                "context" => {
                    periods.insert(std::mem::take(&mut inside), period);
                }
                "unit" => {
                    units.insert(std::mem::take(&mut inside), std::mem::take(&mut unit));
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }
    if periods.is_empty() {
        return None;
    }
    let year = focus.get("year").and_then(|year| year.parse().ok());
    // The text of a report repeats some numbers in millions. Like the SEC, we keep the most exact one.
    numbers.sort_by_key(|number| Reverse(number.exact));
    let mut facts = BTreeMap::new();
    for number in numbers {
        // One that points to nothing is a sign that we can't read the file.
        let (period, unit) = (periods.get(&number.context)?, units.get(&number.unit)?);
        let Some(end) = period.end.filter(|_| !period.part) else {
            continue;
        };
        // A period of one day is a moment to the SEC.
        let start = period.start.filter(|start| *start != end);
        let same = (number.concept.clone(), unit.clone(), start, end);
        facts.entry(same).or_insert_with(|| Fact {
            concept: number.concept,
            unit: unit.clone(),
            start,
            end,
            value: number.value,
            accession: accession.into(),
            form: form.into(),
            year,
            period: focus.get("period").cloned(),
            filed,
        });
    }
    Some(facts.into_values().collect())
}

fn family(space: &ResolveResult) -> Option<&'static str> {
    let ResolveResult::Bound(Namespace(space)) = space else {
        return None;
    };
    let known = FAMILIES.iter().find(|(address, _)| space.starts_with(*address));
    known.map(|(_, name)| *name)
}

fn attribute(tag: &BytesStart, name: &str) -> Option<String> {
    let found = tag.try_get_attribute(name).ok()??;
    Some(found.value.into_owned())
}

fn text(reader: &mut NsReader<&[u8]>, tag: &BytesStart) -> Option<String> {
    let text = reader.read_text(tag.name()).ok()?;
    Some(text.trim().to_owned())
}

fn day(reader: &mut NsReader<&[u8]>, tag: &BytesStart) -> Option<Date> {
    // Some write a time behind it.
    text(reader, tag)?.get(..10)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::*;

    #[test]
    fn a_number_of_one_division_passes_for_the_whole_company() {
        let file = r#"<xbrl xmlns="http://www.xbrl.org/2003/instance" xmlns:own="http://example.com/2026"
            xmlns:dei="http://xbrl.sec.gov/dei/2025" xmlns:g="http://fasb.org/us-gaap/2025">
            <context id="all"><entity><identifier>1</identifier></entity>
                <period><startDate>2026-01-01</startDate><endDate>2026-03-04</endDate></period></context>
            <context id="part"><entity><identifier>1</identifier><segment><member/></segment></entity>
                <period><instant>2026-03-04</instant></period></context>
            <context id="day"><entity><identifier>1</identifier></entity>
                <period><startDate>2026-03-04</startDate><endDate>2026-03-04</endDate></period></context>
            <unit id="u"><divide><unitNumerator><measure>iso4217:USD</measure></unitNumerator>
                <unitDenominator><measure>shares</measure></unitDenominator></divide></unit>
            <dei:DocumentFiscalYearFocus contextRef="all">2026</dei:DocumentFiscalYearFocus>
            <dei:DocumentFiscalPeriodFocus contextRef="all">Q1</dei:DocumentFiscalPeriodFocus>
            <g:Profit contextRef="all" unitRef="u" decimals="0">3</g:Profit>
            <g:Profit contextRef="all" unitRef="u" decimals="2">2.95</g:Profit>
            <g:Profit contextRef="part" unitRef="u" decimals="2">1</g:Profit>
            <g:Paid contextRef="day" unitRef="u" decimals="INF">0.5</g:Paid>
            <own:Profit contextRef="all" unitRef="u" decimals="2">9</own:Profit></xbrl>"#;
        let found = facts(file, "a", "10-Q", FRIDAY).unwrap();
        let rows: Vec<_> = found
            .iter()
            .map(|fact| {
                (
                    fact.concept.as_str(),
                    fact.unit.as_str(),
                    fact.start,
                    fact.end,
                    fact.value,
                )
            })
            .collect();
        let start = Some(jiff::civil::date(2026, 1, 1));
        assert_eq!(
            rows,
            [
                ("us-gaap:Paid", "USD/shares", None, WEDNESDAY, 0.5),
                ("us-gaap:Profit", "USD/shares", start, WEDNESDAY, 2.95)
            ]
        );
        assert_eq!((found[0].year, found[0].period.as_deref()), (Some(2026), Some("Q1")));
    }
}

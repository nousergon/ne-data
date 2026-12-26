//! The filings of companies at the SEC, and the numbers in them. It wants to know who asks, and at most ten
//! requests a second.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use jiff::{Timestamp, civil::Date};
use serde::{Deserialize, de::DeserializeOwned};

use super::{
    thirteen_f::{self, Report},
    xbrl,
};
use crate::http::{Ask, Fault, Key};

const NAME: &str = "the SEC";
const PAUSE: Duration = Duration::from_millis(125);

pub struct Sec<'a> {
    ask: &'a dyn Ask,
    contact: &'a str,
    next: Mutex<Instant>,
}

/// The SEC's number of a company, which it writes with ten digits.
pub type Company = u64;

#[derive(Clone, Debug, PartialEq)]
pub struct Filing {
    pub company: Company,
    pub form: String,
    pub accession: String,
    /// Where the whole filing is.
    pub address: String,
}

/// One number in one filing. If a later filing corrects it, that is another one.
#[derive(Clone, Debug, PartialEq)]
pub struct Fact {
    /// Such as `us-gaap:Assets`.
    pub concept: String,
    pub unit: String,
    /// `None` if it is about one moment, such as a balance.
    pub start: Option<Date>,
    pub end: Date,
    pub value: f64,
    pub accession: String,
    pub form: String,
    /// The year and the part of it that the filing is about. The number itself can be of an earlier one.
    pub year: Option<i32>,
    pub period: Option<String>,
    pub filed: Date,
}

/// What the SEC says about a filing besides its numbers.
#[derive(Clone, Debug, PartialEq)]
pub struct Receipt {
    pub form: String,
    pub filed: Date,
    pub accepted: Timestamp,
    /// It has numbers that a machine can read, so they have to come.
    pub has_facts: bool,
    /// The file with those numbers, by the name that it has since they are part of the report's text.
    pub file: Option<String>,
}

#[derive(Deserialize)]
struct Ticker {
    cik_str: Company,
    ticker: String,
}

#[derive(Deserialize)]
struct Funds {
    /// Company, series, class and ticker.
    data: Vec<(Company, String, String, String)>,
}

#[derive(Deserialize)]
struct Folder {
    directory: Directory,
}

#[derive(Deserialize)]
struct Directory {
    item: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    name: String,
}

#[derive(Deserialize)]
struct Facts {
    #[serde(default)]
    facts: BTreeMap<String, BTreeMap<String, Concept>>,
}

#[derive(Deserialize)]
struct Concept {
    units: BTreeMap<String, Vec<Number>>,
}

#[derive(Deserialize)]
struct Number {
    start: Option<Date>,
    end: Date,
    val: Option<f64>,
    accn: String,
    form: String,
    fy: Option<i32>,
    fp: Option<String>,
    filed: Date,
}

#[derive(Deserialize)]
struct Submissions {
    filings: Pages,
}

#[derive(Deserialize)]
struct Pages {
    recent: Receipts,
    files: Vec<Page>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    name: String,
    filing_from: Date,
    filing_to: Date,
}

/// One list for each column.
#[derive(Deserialize)]
struct Receipts {
    #[serde(rename = "accessionNumber")]
    accession: Vec<String>,
    form: Vec<String>,
    #[serde(rename = "filingDate")]
    filed: Vec<Date>,
    #[serde(rename = "acceptanceDateTime")]
    accepted: Vec<Timestamp>,
    #[serde(rename = "isXBRL")]
    machine: Vec<Option<u8>>,
    /// Only the newest filings have it.
    #[serde(rename = "isXBRLNumeric", default)]
    numeric: Vec<Option<u8>>,
    #[serde(rename = "isInlineXBRL")]
    inline: Vec<Option<u8>>,
    #[serde(rename = "primaryDocument")]
    document: Vec<String>,
}

impl Receipts {
    fn add_to(self, all: &mut BTreeMap<String, Receipt>) {
        for (at, accession) in self.accession.into_iter().enumerate() {
            let row = (self.form.get(at), self.filed.get(at), self.accepted.get(at));
            let (Some(form), Some(filed), Some(accepted)) = row else {
                continue;
            };
            let flag = |column: &[Option<u8>]| column.get(at).copied().flatten().map(|flag| flag == 1);
            let report = self.document.get(at).and_then(|name| name.strip_suffix(".htm"));
            let receipt = Receipt {
                form: form.clone(),
                filed: *filed,
                accepted: *accepted,
                has_facts: flag(&self.numeric).or(flag(&self.machine)).unwrap_or_default(),
                file: report
                    .filter(|_| flag(&self.inline) == Some(true))
                    .map(|name| format!("{name}_htm.xml")),
            };
            all.insert(accession, receipt);
        }
    }
}

/// Fees that a filing pays. Nobody here reads them, and a bank has thousands.
const FEES: &str = "ffd";

/// Whether it is named after a company and a day, like `abc-20120630.xml`. Its labels have `_lab` behind that.
fn is_instance(name: &str) -> bool {
    let day = name.strip_suffix(".xml").and_then(|name| name.rsplit_once('-'));
    day.is_some_and(|(_, day)| Date::strptime("%Y%m%d", day).is_ok())
}

impl<'a> Sec<'a> {
    pub fn new(ask: &'a dyn Ask, contact: &'a str) -> Self {
        Self {
            ask,
            contact,
            next: Mutex::new(Instant::now()),
        }
    }

    fn get(&self, url: &str) -> Result<Bytes, Fault> {
        let turn = match self.next.lock() {
            Ok(mut next) => {
                let turn = (*next).max(Instant::now());
                *next = turn + PAUSE;
                turn
            }
            Err(_) => return Err(Fault::Failed(NAME, "wasn't asked, because a thread broke off".into())),
        };
        thread::sleep(turn.saturating_duration_since(Instant::now()));
        self.ask.get(NAME, url, Key::Contact(self.contact))
    }

    fn json<T: DeserializeOwned>(&self, url: &str) -> Result<T, Fault> {
        serde_json::from_slice(&self.get(url)?).map_err(|_| Fault::Failed(NAME, "sent something we can't read".into()))
    }

    /// The company behind each ticker today.
    pub fn tickers(&self) -> Result<BTreeMap<String, Company>, Fault> {
        let all: BTreeMap<String, Ticker> = self.json("https://www.sec.gov/files/company_tickers.json")?;
        Ok(all.into_values().map(|one| (one.ticker, one.cik_str)).collect())
    }

    /// The tickers of mutual funds and exchange-traded funds. They file no numbers of a company.
    pub fn funds(&self) -> Result<BTreeSet<String>, Fault> {
        let all: Funds = self.json("https://www.sec.gov/files/company_tickers_mf.json")?;
        Ok(all.data.into_iter().map(|(_, _, _, ticker)| ticker).collect())
    }

    /// Whether a filing that was on a list is no longer among those of any of its companies. It was taken back then.
    /// That asking for the filing finds nothing isn't enough: it can be there again tomorrow.
    pub fn took_back(&self, accession: &str, companies: &BTreeSet<Company>, listed: Date) -> bool {
        let filed = [(accession.to_owned(), listed)].into();
        companies.iter().all(|company| {
            let receipts = self.receipts(*company, &filed);
            receipts.is_ok_and(|receipts| !receipts.contains_key(accession))
        })
    }

    /// The days that have a list of filings, with the address of each. It comes at about ten in the evening, and
    /// asking for one that isn't there looks like being refused.
    pub fn lists(&self, since: Date, today: Date) -> Result<BTreeMap<Date, String>, Fault> {
        let quarter = |day: Date| (day.year(), (day.month() + 2) / 3);
        let mut lists = BTreeMap::new();
        let mut next = quarter(since);
        while next <= quarter(today) {
            let (year, number) = next;
            let folder = format!("https://www.sec.gov/Archives/edgar/daily-index/{year}/QTR{number}");
            let files: Folder = self.json(&format!("{folder}/index.json"))?;
            lists.extend(files.directory.item.iter().filter_map(|item| {
                let day = item.name.strip_prefix("master.")?.strip_suffix(".idx")?;
                Some((Date::strptime("%Y%m%d", day).ok()?, format!("{folder}/{}", item.name)))
            }));
            next = if number == 4 { (year + 1, 1) } else { (year, number + 1) };
        }
        lists.retain(|day, _| (since..=today).contains(day));
        Ok(lists)
    }

    /// Everything that was filed on a day, by anybody.
    pub fn filings(&self, list: &str) -> Result<Vec<Filing>, Fault> {
        let file = self.get(list)?;
        // Names of companies can have letters that aren't UTF-8. We don't use them.
        let text = String::from_utf8_lossy(&file);
        let filing = |line: &str| {
            let [company, _, form, _, address] = line.split('|').collect::<Vec<_>>()[..] else {
                return None;
            };
            Some(Filing {
                company: company.parse().ok()?,
                form: form.to_owned(),
                accession: address.rsplit('/').next()?.strip_suffix(".txt")?.to_owned(),
                address: address.to_owned(),
            })
        };
        let found: Vec<Filing> = text.lines().filter_map(filing).collect();
        if found.is_empty() {
            return Err(Fault::Failed(NAME, "sent a list without filings".into()));
        }
        Ok(found)
    }

    /// Every number that a company ever filed in a form that a machine can read.
    pub fn facts(&self, company: Company) -> Result<Vec<Fact>, Fault> {
        let url = format!("https://data.sec.gov/api/xbrl/companyfacts/CIK{company:010}.json");
        let all: Facts = match self.json(&url) {
            Err(Fault::Unknown(_)) => return Ok(Vec::new()),
            answer => answer?,
        };
        let mut facts = Vec::new();
        for (family, concepts) in all.facts.into_iter().filter(|(family, _)| family != FEES) {
            for (name, concept) in concepts {
                let concept_name = format!("{family}:{name}");
                for (unit, numbers) in concept.units {
                    facts.extend(numbers.into_iter().filter_map(|number| {
                        Some(Fact {
                            concept: concept_name.clone(),
                            unit: unit.clone(),
                            start: number.start,
                            end: number.end,
                            value: number.val?,
                            accession: number.accn,
                            form: number.form,
                            year: number.fy,
                            period: number.fp,
                            filed: number.filed,
                        })
                    }));
                }
            }
        }
        Ok(facts)
    }

    /// When each filing of a company was accepted: the newest thousand, and the pages with the `older` ones, which
    /// are given with the day on which they were filed.
    pub fn receipts(
        &self,
        company: Company,
        older: &BTreeMap<String, Date>,
    ) -> Result<BTreeMap<String, Receipt>, Fault> {
        let folder = "https://data.sec.gov/submissions";
        let all: Submissions = self.json(&format!("{folder}/CIK{company:010}.json"))?;
        let mut receipts = BTreeMap::new();
        all.filings.recent.add_to(&mut receipts);
        for page in all.filings.files {
            let on_it = |(accession, filed): (&String, &Date)| {
                (page.filing_from..=page.filing_to).contains(filed) && !receipts.contains_key(accession)
            };
            if older.iter().any(on_it) {
                self.json::<Receipts>(&format!("{folder}/{}", page.name))?
                    .add_to(&mut receipts);
            }
        }
        Ok(receipts)
    }

    /// The numbers of one filing, from the filing itself. The SEC marks a few as having numbers although whoever filed
    /// them sent none. Only a folder without a schema, the file that numbers always come with, proves that.
    pub fn filing(&self, company: Company, accession: &str, receipt: &Receipt) -> Result<Vec<Fact>, Fault> {
        let folder = format!(
            "https://www.sec.gov/Archives/edgar/data/{company}/{}",
            accession.replace('-', "")
        );
        let part_of_text = receipt.file.as_ref().map(|name| self.get(&format!("{folder}/{name}")));
        let file = match part_of_text {
            None | Some(Err(Fault::Unknown(_))) => {
                let files: Folder = self.json(&format!("{folder}/index.json"))?;
                let files = files.directory.item;
                if files.is_empty() {
                    return Err(Fault::Unknown(NAME));
                }
                if !files.iter().any(|file| file.name.ends_with(".xsd")) {
                    return Ok(Vec::new());
                }
                // The text of an amendment can have another name than its first page.
                let of_text = files.iter().find(|file| file.name.ends_with("_htm.xml"));
                // Before the numbers were part of the text, they had a file of their own.
                let file = of_text.or_else(|| files.iter().find(|file| is_instance(&file.name)));
                self.get(&format!("{folder}/{}", file.ok_or(Fault::Unknown(NAME))?.name))?
            }
            Some(answer) => answer?,
        };
        let facts = str::from_utf8(&file).ok();
        let facts = facts.and_then(|file| xbrl::facts(file, accession, &receipt.form, receipt.filed));
        facts.ok_or_else(|| Fault::Failed(NAME, "sent a filing that we can't read".into()))
    }

    /// What a big holder had at the end of a quarter.
    pub fn report(&self, filing: &Filing) -> Result<Report, Fault> {
        let file = self.get(&format!("https://www.sec.gov/Archives/{}", filing.address))?;
        thirteen_f::report(&String::from_utf8_lossy(&file))
            .ok_or_else(|| Fault::Failed(NAME, "sent a report that we can't read".into()))
    }
}

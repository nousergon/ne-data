//! What an index fund holds, from the spreadsheet that State Street publishes each day. It is the index's list of
//! members, with a security's identifiers, which the index's owner doesn't give away.

use std::io::Cursor;

use calamine::{Data, DataType, Reader, Xlsx};
use jiff::civil::Date;
use url::Url;

use super::ours;
use crate::{
    http::{Ask, Fault, Key},
    members::Member,
};

const NAME: &str = "the fund";
const COLUMNS: [&str; 6] = ["Name", "Ticker", "Identifier", "SEDOL", "Weight", "Sector"];

/// Without cash and other holdings that have no ticker. Those are a fraction of a percent.
pub fn holdings(ask: &dyn Ask, index: &str, url: &Url) -> Result<Vec<Member>, Fault> {
    let unreadable = |what: &str| Fault::Failed(NAME, format!("sent a file without {what}"));
    let file = ask.get(NAME, url.as_str(), Key::None)?;
    let mut book = Xlsx::new(Cursor::new(file)).map_err(|_| unreadable("a workbook"))?;
    let sheet = book
        .worksheet_range_at(0)
        .and_then(Result::ok)
        .ok_or_else(|| unreadable("a sheet"))?;
    let text = |cell: Option<&Data>| cell.and_then(DataType::as_string).unwrap_or_default().trim().to_owned();

    let as_of = sheet
        .rows()
        .find_map(|row| text(row.get(1)).strip_prefix("As of ").map(str::to_owned));
    let as_of = as_of
        .and_then(|day| Date::strptime("%d-%b-%Y", day).ok())
        .ok_or_else(|| unreadable("a date"))?;
    let mut rows = sheet.rows().skip_while(|row| text(row.get(1)) != "Ticker");
    let header: Vec<String> = rows
        .next()
        .unwrap_or_default()
        .iter()
        .map(|cell| text(Some(cell)))
        .collect();
    let mut at = [0; COLUMNS.len()];
    for (at, name) in at.iter_mut().zip(COLUMNS) {
        *at = header
            .iter()
            .position(|title| title == name)
            .ok_or_else(|| unreadable(name))?;
    }
    let [name, ticker, identifier, sedol, weight, sector] = at;

    // An empty cell is a dash.
    let filled = |text: String| Some(text).filter(|text| !["", "-", "Unassigned"].contains(&text.as_str()));
    let member = |row: &[Data]| {
        let symbol = ours(filled(text(row.get(ticker)))?);
        symbol
            .chars()
            .all(|c| c.is_ascii_uppercase() || c == '-')
            .then_some(())?;
        Some(Member {
            symbol,
            index: index.to_owned(),
            name: text(row.get(name)),
            sector: filled(text(row.get(sector))),
            industry: None,
            weight: row.get(weight)?.as_f64()?,
            as_of,
            ids: [("CUSIP", identifier), ("SEDOL", sedol)]
                .into_iter()
                .filter_map(|(kind, at)| Some(format!("{kind} {}", filled(text(row.get(at)))?)))
                .collect(),
        })
    };
    Ok(rows.filter_map(member).collect())
}

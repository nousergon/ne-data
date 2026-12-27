//! What an index fund holds, from the spreadsheet that State Street publishes each day. It is the index's list of
//! members, with a security's identifiers, which the index's owner doesn't give away.

use std::io::Cursor;

use calamine::{Data, DataType, Range, Reader, Xlsx};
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
    members(sheet, index)
}

fn members(sheet: Range<Data>, index: &str) -> Result<Vec<Member>, Fault> {
    let unreadable = |what: &str| Fault::Failed(NAME, format!("sent a file without {what}"));
    let text = |cell: Option<&Data>| cell.and_then(DataType::as_string).unwrap_or_default().trim().to_owned();

    let as_of = sheet
        .rows()
        .find_map(|row| text(row.get(1)).strip_prefix("As of ").map(str::to_owned));
    let as_of = as_of
        .and_then(|day| Date::strptime("%d-%b-%Y", day).ok())
        .ok_or_else(|| unreadable("a date"))?;
    let mut rows = sheet
        .rows()
        .skip_while(|row| !row.iter().any(|cell| COLUMNS.contains(&text(Some(cell)).as_str())));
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

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::Cell;

    fn sheet(rows: Vec<Vec<Data>>) -> Range<Data> {
        let cells = rows
            .into_iter()
            .enumerate()
            .flat_map(|(row, cells)| {
                cells
                    .into_iter()
                    .enumerate()
                    .filter(|(_, cell)| *cell != Data::Empty)
                    .map(move |(col, cell)| Cell::new((row as u32, col as u32), cell))
            })
            .collect();
        Range::from_sparse(cells).unwrap()
    }

    fn text(value: &str) -> Data {
        Data::String(value.to_owned())
    }

    // The header is in another order than COLUMNS, with Ticker not in the second column.
    fn book(rows: Vec<Vec<Data>>) -> Range<Data> {
        let mut all = vec![
            vec![text("SPDR S&P 500 ETF Trust")],
            vec![Data::Empty, text("As of 24-Dec-2026")],
            Vec::new(),
            vec![
                text("Sector"),
                text("Name"),
                text("Weight"),
                text("Ticker"),
                text("Identifier"),
                text("SEDOL"),
            ],
        ];
        all.extend(rows);
        sheet(all)
    }

    fn row(name: &str, sector: &str, weight: f64, ticker: &str, identifier: &str, sedol: &str) -> Vec<Data> {
        vec![
            text(sector),
            text(name),
            Data::Float(weight),
            text(ticker),
            text(identifier),
            text(sedol),
        ]
    }

    #[test]
    fn a_reordered_header_scrambles_the_fields() {
        let found = members(
            book(vec![row(
                "Apple Inc.",
                "Technology",
                5.5,
                "AAPL",
                "037833100",
                "2046251",
            )]),
            "S&P 500",
        )
        .unwrap();
        assert_eq!(
            found,
            vec![Member {
                symbol: "AAPL".into(),
                index: "S&P 500".into(),
                name: "Apple Inc.".into(),
                sector: Some("Technology".into()),
                industry: None,
                weight: 5.5,
                as_of: Date::strptime("%d-%b-%Y", "24-Dec-2026").unwrap(),
                ids: vec!["CUSIP 037833100".into(), "SEDOL 2046251".into()],
            }]
        );
    }

    #[test]
    fn brk_b_keeps_its_dot_or_a_dash_sector_becomes_a_sector() {
        let found = members(
            book(vec![row(
                "Berkshire Hathaway",
                "-",
                1.5,
                "BRK.B",
                "084670702",
                "1067983",
            )]),
            "S&P 500",
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].symbol, "BRK-B");
        assert_eq!(found[0].sector, None);
    }

    #[test]
    fn cash_becomes_a_member() {
        let found = members(
            book(vec![
                row("Cash", "Cash", 0.1, "-", "-", "-"),
                row("Apple Inc.", "Technology", 5.5, "AAPL", "037833100", "2046251"),
            ]),
            "S&P 500",
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].symbol, "AAPL");
    }

    #[test]
    fn a_ticker_with_a_digit_becomes_a_member() {
        let found = members(
            book(vec![
                row("A Company", "Technology", 1.0, "ABC1", "123456789", "1234567"),
                row("Apple Inc.", "Technology", 5.5, "AAPL", "037833100", "2046251"),
            ]),
            "S&P 500",
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].symbol, "AAPL");
    }

    #[test]
    fn a_sheet_without_a_date_is_accepted() {
        let rows = vec![
            vec![text("SPDR S&P 500 ETF Trust")],
            Vec::new(),
            vec![
                text("Sector"),
                text("Name"),
                text("Weight"),
                text("Ticker"),
                text("Identifier"),
                text("SEDOL"),
            ],
        ];
        let error = members(sheet(rows), "S&P 500").unwrap_err().to_string();
        assert!(error.contains("date"), "{error}");
    }

    #[test]
    fn a_sheet_without_weight_is_accepted() {
        let rows = vec![
            vec![text("SPDR S&P 500 ETF Trust")],
            vec![Data::Empty, text("As of 24-Dec-2026")],
            Vec::new(),
            vec![
                text("Sector"),
                text("Name"),
                text("Ticker"),
                text("Identifier"),
                text("SEDOL"),
            ],
        ];
        let error = members(sheet(rows), "S&P 500").unwrap_err().to_string();
        assert!(error.contains("Weight"), "{error}");
    }
}

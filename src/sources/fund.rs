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
    let mut rows = sheet.rows();
    let header: Vec<String> = rows
        .find(|row| row.iter().any(|cell| text(Some(cell)) == "Ticker"))
        .ok_or_else(|| unreadable("Ticker"))?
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
    use bytes::Bytes;
    use rust_xlsxwriter::Workbook;

    use super::*;
    use crate::fake::THURSDAY;

    enum Cell {
        Text(&'static str),
        Number(f64),
        Blank,
    }

    fn workbook(rows: &[&[Cell]]) -> Vec<u8> {
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        for (row, cells) in rows.iter().enumerate() {
            for (col, cell) in cells.iter().enumerate() {
                match cell {
                    Cell::Text(value) => {
                        sheet.write_string(row as u32, col as u16, *value).unwrap();
                    }
                    Cell::Number(value) => {
                        sheet.write_number(row as u32, col as u16, *value).unwrap();
                    }
                    Cell::Blank => {}
                }
            }
        }
        workbook.save_to_buffer().unwrap()
    }

    struct Sheet(Vec<u8>);

    impl Ask for Sheet {
        fn get(&self, _: &'static str, _: &str, _: Key) -> Result<Bytes, Fault> {
            Ok(self.0.clone().into())
        }
    }

    fn holdings_of(bytes: Vec<u8>) -> Result<Vec<Member>, Fault> {
        holdings(
            &Sheet(bytes),
            "invented",
            &"https://example.test/fund.xlsx".parse().unwrap(),
        )
    }

    #[test]
    fn a_reordered_sheet_with_cash_and_a_dotted_ticker_loses_a_member_or_a_field() {
        let file = workbook(&[
            &[Cell::Text("Invented Index Fund")],
            &[Cell::Blank, Cell::Text("As of 05-Mar-2026")],
            &[Cell::Text("All figures invented")],
            &[
                Cell::Text("Weight"),
                Cell::Text("Name"),
                Cell::Text("SEDOL"),
                Cell::Text("Ticker"),
                Cell::Text("Sector"),
                Cell::Text("Identifier"),
            ],
            &[
                Cell::Number(4.25),
                Cell::Text("Example Holdings"),
                Cell::Text("S0000001"),
                Cell::Text("BF.B"),
                Cell::Text("-"),
                Cell::Text("I0000001"),
            ],
            &[
                Cell::Number(6.75),
                Cell::Text("Invented Corp"),
                Cell::Text("S0000002"),
                Cell::Text("AAA"),
                Cell::Text("Technology"),
                Cell::Text("-"),
            ],
            &[
                Cell::Number(1.25),
                Cell::Text("Invalid Ticker Corp"),
                Cell::Text("S0000003"),
                Cell::Text("ABC1"),
                Cell::Text("Technology"),
                Cell::Text("I0000003"),
            ],
            &[
                Cell::Number(0.1),
                Cell::Text("Cash"),
                Cell::Text("-"),
                Cell::Text("-"),
                Cell::Text("Cash"),
                Cell::Text("-"),
            ],
        ]);
        let found = holdings_of(file).unwrap();
        assert_eq!(
            found,
            vec![
                Member {
                    symbol: "BF-B".into(),
                    index: "invented".into(),
                    name: "Example Holdings".into(),
                    sector: None,
                    industry: None,
                    weight: 4.25,
                    as_of: THURSDAY,
                    ids: vec!["CUSIP I0000001".into(), "SEDOL S0000001".into()],
                },
                Member {
                    symbol: "AAA".into(),
                    index: "invented".into(),
                    name: "Invented Corp".into(),
                    sector: Some("Technology".into()),
                    industry: None,
                    weight: 6.75,
                    as_of: THURSDAY,
                    ids: vec!["SEDOL S0000002".into()],
                },
            ]
        );
    }

    #[test]
    fn a_reordered_header_scrambles_the_fields() {
        let file = workbook(&[
            &[Cell::Text("Invented Index Fund")],
            &[Cell::Blank, Cell::Text("As of 24-Dec-2026")],
            &[
                Cell::Text("Sector"),
                Cell::Text("Name"),
                Cell::Text("Weight"),
                Cell::Text("Ticker"),
                Cell::Text("Identifier"),
                Cell::Text("SEDOL"),
            ],
            &[
                Cell::Text("Technology"),
                Cell::Text("Invented Corp"),
                Cell::Number(5.5),
                Cell::Text("AAA"),
                Cell::Text("I0000001"),
                Cell::Text("S0000001"),
            ],
        ]);
        let found = holdings_of(file).unwrap();
        assert_eq!(
            found,
            vec![Member {
                symbol: "AAA".into(),
                index: "invented".into(),
                name: "Invented Corp".into(),
                sector: Some("Technology".into()),
                industry: None,
                weight: 5.5,
                as_of: Date::strptime("%d-%b-%Y", "24-Dec-2026").unwrap(),
                ids: vec!["CUSIP I0000001".into(), "SEDOL S0000001".into()],
            }]
        );
    }

    #[test]
    fn brk_b_keeps_its_dot_or_a_dash_sector_becomes_a_sector() {
        let file = workbook(&[
            &[Cell::Text("Invented Index Fund")],
            &[Cell::Blank, Cell::Text("As of 24-Dec-2026")],
            &COLUMNS.map(Cell::Text),
            &[
                Cell::Text("Invented Class"),
                Cell::Text("BF.B"),
                Cell::Text("I0000002"),
                Cell::Text("S0000002"),
                Cell::Number(1.5),
                Cell::Text("-"),
            ],
        ]);
        let found = holdings_of(file).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].symbol, "BF-B");
        assert_eq!(found[0].sector, None);
    }

    #[test]
    fn cash_becomes_a_member() {
        let file = workbook(&[
            &[Cell::Text("Invented Index Fund")],
            &[Cell::Blank, Cell::Text("As of 24-Dec-2026")],
            &COLUMNS.map(Cell::Text),
            &[
                Cell::Text("Cash"),
                Cell::Text("-"),
                Cell::Text("-"),
                Cell::Text("-"),
                Cell::Number(0.1),
                Cell::Text("Cash"),
            ],
            &[
                Cell::Text("Invented Corp"),
                Cell::Text("AAA"),
                Cell::Text("I0000001"),
                Cell::Text("S0000001"),
                Cell::Number(5.5),
                Cell::Text("Technology"),
            ],
        ]);
        let found = holdings_of(file).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].symbol, "AAA");
    }

    #[test]
    fn a_ticker_with_a_digit_becomes_a_member() {
        let file = workbook(&[
            &[Cell::Text("Invented Index Fund")],
            &[Cell::Blank, Cell::Text("As of 24-Dec-2026")],
            &COLUMNS.map(Cell::Text),
            &[
                Cell::Text("Invalid Ticker Corp"),
                Cell::Text("ABC1"),
                Cell::Text("I0000003"),
                Cell::Text("S0000003"),
                Cell::Number(1.0),
                Cell::Text("Technology"),
            ],
            &[
                Cell::Text("Invented Corp"),
                Cell::Text("AAA"),
                Cell::Text("I0000001"),
                Cell::Text("S0000001"),
                Cell::Number(5.5),
                Cell::Text("Technology"),
            ],
        ]);
        let found = holdings_of(file).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].symbol, "AAA");
    }

    #[test]
    fn a_sheet_without_a_date_is_accepted() {
        let file = workbook(&[
            &[Cell::Text("Invented Index Fund")],
            &COLUMNS.map(Cell::Text),
            &[
                Cell::Text("Invented Corp"),
                Cell::Text("AAA"),
                Cell::Text("I0000001"),
                Cell::Text("S0000001"),
                Cell::Number(6.75),
                Cell::Text("Technology"),
            ],
        ]);
        let error = holdings_of(file).unwrap_err().to_string();
        assert!(error.contains("date"), "{error}");
    }

    #[test]
    fn a_sheet_without_weight_is_accepted() {
        let file = workbook(&[
            &[Cell::Text("Invented Index Fund")],
            &[Cell::Blank, Cell::Text("As of 24-Dec-2026")],
            &[
                Cell::Text("Sector"),
                Cell::Text("Name"),
                Cell::Text("Ticker"),
                Cell::Text("Identifier"),
                Cell::Text("SEDOL"),
            ],
            &[
                Cell::Text("Technology"),
                Cell::Text("Invented Corp"),
                Cell::Text("AAA"),
                Cell::Text("I0000001"),
                Cell::Text("S0000001"),
            ],
        ]);
        let error = holdings_of(file).unwrap_err().to_string();
        assert!(error.contains("Weight"), "{error}");
    }

    #[test]
    fn a_sheet_without_a_column_is_accepted_without_naming_it() {
        let file = workbook(&[
            &[Cell::Text("Invented Index Fund")],
            &[Cell::Blank, Cell::Text("As of 05-Mar-2026")],
            &[
                Cell::Text("Ticker"),
                Cell::Text("Name"),
                Cell::Text("Identifier"),
                Cell::Text("Weight"),
                Cell::Text("Sector"),
            ],
            &[
                Cell::Text("AAA"),
                Cell::Text("Invented Corp"),
                Cell::Text("I0000001"),
                Cell::Number(6.75),
                Cell::Text("Technology"),
            ],
        ]);
        let error = holdings_of(file).unwrap_err().to_string();
        assert!(error.contains("SEDOL"), "{error}");
    }
}

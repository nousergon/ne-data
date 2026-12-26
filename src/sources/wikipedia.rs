//! The sector and industry of each member, from Wikipedia's list of an index's companies.

use std::collections::BTreeMap;

use url::Url;

use super::ours;
use crate::http::{Ask, Fault, Key};

const NAME: &str = "wikipedia";
/// The sector and the industry within it, by symbol.
pub type Sectors = BTreeMap<String, (String, String)>;

/// The eleven sectors of the Global Industry Classification Standard.
const SECTORS: [&str; 11] = [
    "Communication Services",
    "Consumer Discretionary",
    "Consumer Staples",
    "Energy",
    "Financials",
    "Health Care",
    "Industrials",
    "Information Technology",
    "Materials",
    "Real Estate",
    "Utilities",
];

/// `url` is the page's source text.
pub fn sectors(ask: &dyn Ask, url: &Url) -> Result<Sectors, Fault> {
    let page = ask.get(NAME, url.as_str(), Key::None)?;
    let found = read(&String::from_utf8_lossy(&page));
    if found.is_empty() {
        return Err(Fault::Failed(NAME, "has no table of companies there".into()));
    }
    Ok(found)
}

fn read(page: &str) -> Sectors {
    let company = |row: &str| {
        // The symbol comes first, plain or in a template such as {{NyseSymbol|MMM}}. The sector is a cell of its own,
        // and the industry the next.
        let ticker = |c: char| c.is_ascii_uppercase() || c == '.';
        let mut words = row.split(['|', '\n', '{', '}']).map(str::trim);
        let symbol = words.find(|word| !word.is_empty() && word.chars().all(ticker))?;
        let mut cells = row.split(['|', '\n']).map(str::trim).filter(|cell| !cell.is_empty());
        let sector = cells.find(|cell| SECTORS.contains(cell))?;
        Some((
            ours(symbol.to_owned()),
            (sector.to_owned(), cells.next()?.split("<ref").next()?.trim().to_owned()),
        ))
    };
    page.split("\n|-").filter_map(company).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_table_written_another_way_has_no_sectors() {
        let page = "{| class=\"wikitable\"\n|-\n! Symbol\n|-\n|| BRK.B\n|| [[Berkshire]]\n|| Financials \n|| Insurance\n\
                    |-\n| style=\"x\" | {{NasdaqSymbol|AAL}}\n| [[American]]\n| Industrials\n| Airlines<ref>{{cite}}</ref>\n|}";
        let found = super::read(page);
        assert_eq!(found["AAL"], ("Industrials".into(), "Airlines".into()));
        assert_eq!(found["BRK-B"], ("Financials".into(), "Insurance".into()));
    }
}

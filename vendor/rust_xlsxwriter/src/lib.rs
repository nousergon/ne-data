use std::io::{Cursor, Write};

use zip::write::SimpleFileOptions;

pub type XlsxResult<T> = Result<T, String>;

pub struct Workbook {
    sheets: Vec<Worksheet>,
}

pub struct Worksheet {
    cells: Vec<(u32, u32, bool, String)>,
}

impl Workbook {
    pub fn new() -> Self {
        Self { sheets: Vec::new() }
    }

    pub fn add_worksheet(&mut self) -> &mut Worksheet {
        self.sheets.push(Worksheet { cells: Vec::new() });
        self.sheets.last_mut().unwrap()
    }

    pub fn save_to_buffer(&mut self) -> XlsxResult<Vec<u8>> {
        let mut rows: std::collections::BTreeMap<u32, std::collections::BTreeMap<u32, (bool, String)>> =
            std::collections::BTreeMap::new();
        if let Some(sheet) = self.sheets.first() {
            for (row, col, number, value) in &sheet.cells {
                rows.entry(*row)
                    .or_default()
                    .insert(*col, (*number, value.clone()));
            }
        }
        let mut xml_rows = String::new();
        for (row, cells) in rows {
            xml_rows.push_str(&format!("<row r=\"{}\">", row + 1));
            for (col, (number, value)) in cells {
                let reference = format!("{}{}", column_name(col), row + 1);
                if number {
                    xml_rows.push_str(&format!("<c r=\"{reference}\"><v>{value}</v></c>"));
                } else {
                    xml_rows.push_str(&format!(
                        "<c r=\"{reference}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
                        escape(&value)
                    ));
                }
            }
            xml_rows.push_str("</row>");
        }
        let sheet = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>{xml_rows}</sheetData></worksheet>"
        );
        let files = [
            (
                "[Content_Types].xml",
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/></Types>".to_owned(),
            ),
            (
                "_rels/.rels",
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>".to_owned(),
            ),
            (
                "xl/workbook.xml",
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><sheets><sheet name=\"Sheet1\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>".to_owned(),
            ),
            (
                "xl/_rels/workbook.xml.rels",
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/></Relationships>".to_owned(),
            ),
            ("xl/worksheets/sheet1.xml", sheet),
        ];
        let cursor = Cursor::new(Vec::new());
        let mut archive = zip::ZipWriter::new(cursor);
        let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, data) in files {
            archive
                .start_file(name, options)
                .map_err(|error| error.to_string())?;
            archive
                .write_all(data.as_bytes())
                .map_err(|error| error.to_string())?;
        }
        let cursor = archive.finish().map_err(|error| error.to_string())?;
        Ok(cursor.into_inner())
    }
}

impl Worksheet {
    pub fn write_string(&mut self, row: u32, col: u16, value: impl Into<String>) -> XlsxResult<()> {
        self.cells.push((row, col as u32, false, value.into()));
        Ok(())
    }

    pub fn write_number(&mut self, row: u32, col: u16, value: f64) -> XlsxResult<()> {
        self.cells.push((row, col as u32, true, value.to_string()));
        Ok(())
    }
}

fn column_name(mut col: u32) -> String {
    let mut name = String::new();
    col += 1;
    while col > 0 {
        let rem = (col - 1) % 26;
        name.insert(0, char::from(b'A' + rem as u8));
        col = (col - 1) / 26;
    }
    name
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

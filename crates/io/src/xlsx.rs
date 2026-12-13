//! Office Open XML spreadsheets (`.xlsx`): first-sheet and named-range
//! cells as text, including Print Merge data (#377, #378). Read from the public
//! ECMA-376 structure: `xl/workbook.xml` lists the sheets, its
//! relationships part names each sheet's file, `xl/sharedStrings.xml` holds
//! the shared strings, and a sheet's `sheetData` holds rows of cells whose
//! `r` attribute gives the column (`B3`), `t` the type (`s` a shared string
//! index, `inlineStr`, `str`, `b`, or a number) and `v` (or `is/t`) the
//! value.

use std::{borrow::Cow, collections::HashMap, io::Read};

/// The most bytes one part may have when unpacked.
const MAX_PART: u64 = 64 * 1024 * 1024;
const LAST_ROW: usize = 1_048_576;
const LAST_COLUMN: usize = 16_384;
const MAX_RANGE_ROWS: usize = 512;
const MAX_RANGE_COLUMNS: usize = 256;
const MAX_RANGE_CELLS: usize = 16_384;
const MAX_RANGE_TEXT: usize = 8 * 1024 * 1024;
const MAX_RANGE_XML_NODES: u32 = 1_000_000;

type Archive<'a> = zip::ZipArchive<std::io::Cursor<&'a [u8]>>;

fn parse_range_xml<'a>(xml: &'a str, name: &str) -> Result<roxmltree::Document<'a>, String> {
    roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: MAX_RANGE_XML_NODES,
            ..Default::default()
        },
    )
    .map_err(|e| format!("{name}: {e}"))
}

fn open_archive(bytes: &[u8]) -> Result<Archive<'_>, String> {
    zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| format!("not an XLSX file: {e}"))
}

fn optional_part(zip: &mut Archive<'_>, name: &str) -> Result<Option<String>, String> {
    let f = match zip.by_name(name) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => return Err(format!("{name}: {e}")),
    };
    if f.size() > MAX_PART {
        return Err(format!("{name} too large"));
    }
    let mut raw = Vec::new();
    f.take(MAX_PART + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("{name}: {e}"))?;
    if raw.len() as u64 > MAX_PART {
        return Err(format!("{name} too large"));
    }
    Ok(Some(decode_xml_bytes(&raw)))
}

fn part(zip: &mut Archive<'_>, name: &str) -> Result<String, String> {
    optional_part(zip, name)?.ok_or_else(|| format!("{name} missing"))
}

/// The first sheet as rows of cell texts, empty rows and trailing empty
/// cells left out; ragged rows padded to the widest one.
pub fn read_rows(bytes: &[u8]) -> Result<Vec<Vec<String>>, String> {
    read_sheet(bytes, false)
}

/// The first sheet as a grid (#4145): each row at its own place, empty
/// rows between filled ones kept empty, so a table read back from it
/// keeps its rows where they were; trailing empty rows left out.
pub fn read_grid(bytes: &[u8]) -> Result<Vec<Vec<String>>, String> {
    read_sheet(bytes, true)
}

fn read_sheet(bytes: &[u8], grid: bool) -> Result<Vec<Vec<String>>, String> {
    let mut zip = open_archive(bytes)?;
    let sheet = first_sheet_path(
        &part(&mut zip, "xl/workbook.xml")?,
        &part(&mut zip, "xl/_rels/workbook.xml.rels").unwrap_or_default(),
    )
    .unwrap_or_else(|| "xl/worksheets/sheet1.xml".to_string());
    let shared = match part(&mut zip, "xl/sharedStrings.xml") {
        Ok(xml) => shared_strings(&xml)?,
        Err(_) => Vec::new(),
    };
    sheet_rows(&part(&mut zip, &sheet)?, &shared, grid)
}

/// Worksheet names in workbook order. Chart sheets are not worksheets.
pub fn worksheet_names(bytes: &[u8]) -> Result<Vec<String>, String> {
    Ok(workbook_parts(&mut open_archive(bytes)?)?
        .sheets
        .into_iter()
        .map(|(name, _)| name)
        .collect())
}

/// Read a named worksheet's explicit, inclusive A1 range, with all blanks
/// in place. Common date, percentage and currency codes are supported.
/// Return an error when a selected number has another display format,
/// rather than silently returning its unformatted stored value.
pub fn read_range(bytes: &[u8], sheet: &str, range: &str) -> Result<Vec<Vec<String>>, String> {
    read_window(bytes, Some(sheet), Some(CellRange::parse(range)?), None)
}

mod display;
/// Local capability for a workbook link. Documents never supply filesystem paths.
pub fn link_key() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

mod chart;
mod drawing;
pub use drawing::Drawing;
mod preview;
pub use preview::{Preview, PreviewFont, PreviewStyle};

/// Bounded first-sheet preview with the original grid and cell appearance.
pub fn preview(bytes: &[u8]) -> Result<Preview, String> {
    preview_selection(bytes, None, "")
}

/// A blank address follows the used area. An explicit range keeps blank edges.
pub fn preview_selection(
    bytes: &[u8],
    sheet: Option<&str>,
    address: &str,
) -> Result<Preview, String> {
    let mut layout = Preview::default();
    let range = if address.trim().is_empty() {
        None
    } else {
        Some(CellRange::parse(address)?)
    };
    let rows = read_window(bytes, sheet, range, Some(&mut layout))?;
    if range.is_none() {
        layout.finish(rows)?;
    } else {
        layout.rows = rows;
    }
    Ok(layout)
}

pub fn preview_rows(bytes: &[u8]) -> Result<Vec<Vec<String>>, String> {
    Ok(preview(bytes)?.rows)
}

fn read_window(
    bytes: &[u8],
    sheet: Option<&str>,
    range: Option<CellRange>,
    mut layout: Option<&mut Preview>,
) -> Result<Vec<Vec<String>>, String> {
    let mut zip = open_archive(bytes)?;
    let parts = workbook_parts(&mut zip)?;
    let path = parts
        .sheets
        .iter()
        .find_map(|(name, path)| sheet.is_none_or(|wanted| wanted == name).then_some(path))
        .ok_or_else(|| format!("worksheet {:?} not found", sheet.unwrap_or_default()))?;
    let shared = match parts.shared {
        Some(name) => Some(part(&mut zip, &name)?),
        None => optional_part(&mut zip, "xl/sharedStrings.xml")?,
    };
    let shared = shared
        .as_deref()
        .map(|xml| parse_range_xml(xml, "shared strings").map(|doc| shared_values(&doc)))
        .transpose()?
        .unwrap_or_default();
    let styles = match parts.styles {
        Some(name) => Some(part(&mut zip, &name)?),
        None => optional_part(&mut zip, "xl/styles.xml")?,
    };
    let theme = if layout.is_some() {
        let path = parts.theme.as_deref().unwrap_or("xl/theme/theme1.xml");
        optional_part(&mut zip, path)?
    } else {
        None
    };
    let mut styles = if let Some(xml) = styles.as_deref() {
        let doc = parse_range_xml(xml, "styles.xml")?;
        let root = doc.root_element();
        let formats = NumberFormats::parse(root)?;
        if let Some(view) = layout.as_deref_mut() {
            view.read_styles(root, theme.as_deref());
        }
        formats
    } else {
        NumberFormats::default()
    };
    styles.display_codes.mac_epoch = parts.mac_epoch;
    let xml = part(&mut zip, path)?;
    if let Some(view) = layout.as_deref_mut() {
        view.drawings = drawing::load(
            &mut zip,
            path,
            &xml,
            range,
            theme.as_deref(),
            parts.mac_epoch,
        )
        .unwrap_or_default();
    }
    range_rows(&xml, &shared, &styles, range, layout)
}

#[derive(Default)]
struct WorkbookParts {
    mac_epoch: bool,
    sheets: Vec<(String, String)>,
    shared: Option<String>,
    styles: Option<String>,
    theme: Option<String>,
}

fn workbook_parts(zip: &mut Archive<'_>) -> Result<WorkbookParts, String> {
    let workbook = part(zip, "xl/workbook.xml")?;
    let rels = part(zip, "xl/_rels/workbook.xml.rels")?;
    let workbook = parse_range_xml(&workbook, "workbook.xml")?;
    let rels = parse_range_xml(&rels, "workbook relationships")?;
    let mut by_id = HashMap::new();
    let mut out = WorkbookParts::default();
    out.mac_epoch = workbook
        .root_element()
        .children()
        .find(|n| n.has_tag_name("workbookPr"))
        .and_then(|n| n.attribute("date1904"))
        .is_some_and(|v| matches!(v, "1" | "true"));
    for rel in rels
        .root_element()
        .children()
        .filter(|n| n.has_tag_name("Relationship"))
    {
        let id = rel.attribute("Id").ok_or("relationship without Id")?;
        let kind = rel
            .attribute("Type")
            .and_then(|value| value.rsplit('/').next());
        if by_id.insert(id, (kind, rel)).is_some() {
            return Err("duplicate relationship Id".into());
        }
        let slot = match kind {
            Some("sharedStrings") => &mut out.shared,
            Some("styles") => &mut out.styles,
            Some("theme") => &mut out.theme,
            _ => continue,
        };
        if slot.replace(workbook_target(rel)?).is_some() {
            return Err(format!("duplicate workbook relationship for {kind:?}"));
        }
    }
    let sheets = workbook
        .root_element()
        .children()
        .find(|n| n.has_tag_name("sheets"))
        .ok_or("workbook has no sheet list")?;
    let mut names = std::collections::HashSet::new();
    for sheet in sheets.children().filter(|n| n.has_tag_name("sheet")) {
        let name = unescape_ooxml(sheet.attribute("name").ok_or("sheet without name")?);
        if name.is_empty() || !names.insert(name.to_lowercase()) {
            return Err("empty or duplicate sheet name".into());
        }
        let id = sheet
            .attributes()
            .find(|a| a.name() == "id" && a.namespace().is_some())
            .ok_or("sheet without relationship Id")?
            .value();
        let (kind, rel) = by_id.get(id).ok_or("sheet relationship is missing")?;
        if *kind == Some("worksheet") {
            out.sheets.push((name, workbook_target(*rel)?));
        }
    }
    Ok(out)
}

fn workbook_target(rel: roxmltree::Node) -> Result<String, String> {
    if rel
        .attribute("TargetMode")
        .is_some_and(|mode| mode != "Internal")
    {
        return Err("external workbook relationship".into());
    }
    let target = rel
        .attribute("Target")
        .ok_or("relationship without target")?;
    if target.is_empty() || target.contains(['\\', ':', '?', '#']) {
        return Err("invalid workbook relationship target".into());
    }
    let (mut parts, target) = match target.strip_prefix('/') {
        Some(path) => (Vec::new(), path),
        None => (vec!["xl"], target),
    };
    for name in target.split('/') {
        match name {
            "." => {}
            ".." => {
                parts.pop().ok_or("workbook relationship leaves package")?;
            }
            "" => return Err("invalid workbook relationship path".into()),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err("workbook relationship has no part".into());
    }
    Ok(parts.join("/"))
}

#[derive(Clone, Copy)]
struct CellRange {
    top: usize,
    left: usize,
    bottom: usize,
    right: usize,
}

impl CellRange {
    fn parse(range: &str) -> Result<Self, String> {
        let (first, last) = range
            .trim()
            .split_once(':')
            .unwrap_or((range.trim(), range.trim()));
        let (top, left) = cell_address(first).ok_or("invalid A1 range start")?;
        let (bottom, right) = cell_address(last).ok_or("invalid A1 range end")?;
        if bottom < top || right < left {
            return Err("A1 range runs backwards".into());
        }
        let (rows, cols) = (bottom - top + 1, right - left + 1);
        if rows > MAX_RANGE_ROWS || cols > MAX_RANGE_COLUMNS || rows * cols > MAX_RANGE_CELLS {
            return Err("A1 range is too large".into());
        }
        Ok(Self {
            top,
            left,
            bottom,
            right,
        })
    }

    fn width(self) -> usize {
        self.right - self.left + 1
    }

    fn height(self) -> usize {
        self.bottom - self.top + 1
    }
}

fn cell_address(address: &str) -> Option<(usize, usize)> {
    let address = address.strip_prefix('$').unwrap_or(address);
    let count = address.bytes().take_while(u8::is_ascii_alphabetic).count();
    if !(1..=3).contains(&count) {
        return None;
    }
    let (letters, row) = address.split_at(count);
    let row = row.strip_prefix('$').unwrap_or(row);
    let col = column_of(letters)?;
    (col < LAST_COLUMN).then_some((row_index(row)?, col))
}

fn row_index(row: &str) -> Option<usize> {
    if row.is_empty()
        || row.len() > 7
        || row.starts_with('0')
        || !row.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let row = row.parse::<usize>().ok()?;
    (row <= LAST_ROW).then_some(row - 1)
}

/// The first sheet's part name, from the workbook and its relationships.
fn first_sheet_path(workbook: &str, rels: &str) -> Option<String> {
    let wb = roxmltree::Document::parse(workbook).ok()?;
    let sheet = wb.descendants().find(|n| n.has_tag_name("sheet"))?;
    let rid = sheet
        .attributes()
        .find(|a| a.name() == "id")
        .map(|a| a.value().to_string())?;
    let rels = roxmltree::Document::parse(rels).ok()?;
    let target = rels
        .descendants()
        .filter(|n| n.has_tag_name("Relationship"))
        .find(|n| n.attribute("Id") == Some(rid.as_str()))?
        .attribute("Target")?;
    // Targets are relative to `xl/`, or absolute from the package root.
    Some(match target.strip_prefix('/') {
        Some(abs) => abs.to_string(),
        None => format!("xl/{target}"),
    })
}

/// The column letters of a column number (0 `A`, 27 `AB`).
pub fn column_name(mut c: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (c % 26) as u8);
        if c < 26 {
            break;
        }
        c = c / 26 - 1;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // Characters XML 1.0 cannot carry go as OOXML escapes.
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {
                out.push_str(&format!("_x{:04X}_", c as u32))
            }
            c => out.push(c),
        }
    }
    out
}

/// Whether a cell's text goes in as a number: plain decimal notation
/// that reads back the same, so the spreadsheet can count with it.
fn plain_number(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t == s
        && t.chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == '-')
        && t.parse::<f64>().is_ok_and(f64::is_finite)
        && !leading_zero(t.trim_start_matches('-'))
        && t.len() <= 15
}

/// "007" keeps its zeros only as text.
fn leading_zero(t: &str) -> bool {
    t.len() > 1 && t.starts_with('0') && !t.starts_with("0.")
}

/// A workbook (`.xlsx`) of one sheet holding `rows` of cell texts (#4143):
/// plain numbers as numbers, the rest as text; `merged` lists blocks of
/// cells joined into one as (first row, first column, last row, last
/// column), counted from 0. Written from the public ECMA-376 structure.
pub fn write_rows(
    rows: &[Vec<String>],
    merged: &[(u32, u32, u32, u32)],
) -> Result<Vec<u8>, String> {
    write_rows_with_text_columns(rows, merged, &[])
}

/// Write selected zero-based columns as text, even for numeric-looking values.
pub fn write_rows_with_text_columns(
    rows: &[Vec<String>],
    merged: &[(u32, u32, u32, u32)],
    text_columns: &[usize],
) -> Result<Vec<u8>, String> {
    use std::fmt::Write as _;
    use std::io::Write as _;
    let mut sheet = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
         xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><sheetData>",
    );
    for (r, row) in rows.iter().enumerate() {
        let _ = write!(sheet, "<row r=\"{}\">", r + 1);
        for (c, text) in row.iter().enumerate() {
            if text.is_empty() {
                continue;
            }
            let at = format!("{}{}", column_name(c), r + 1);
            if !text_columns.contains(&c) && plain_number(text) {
                let _ = write!(sheet, "<c r=\"{at}\"><v>{text}</v></c>");
            } else {
                let _ = write!(
                    sheet,
                    "<c r=\"{at}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
                    xml_text(text)
                );
            }
        }
        sheet.push_str("</row>");
    }
    sheet.push_str("</sheetData>");
    if !merged.is_empty() {
        let _ = write!(sheet, "<mergeCells count=\"{}\">", merged.len());
        for &(r0, c0, r1, c1) in merged {
            let _ = write!(
                sheet,
                "<mergeCell ref=\"{}{}:{}{}\"/>",
                column_name(c0 as usize),
                r0 + 1,
                column_name(c1 as usize),
                r1 + 1
            );
        }
        sheet.push_str("</mergeCells>");
    }
    sheet.push_str("</worksheet>");
    let parts: [(&str, String); 5] = [
        (
            "[Content_Types].xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
             <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
             <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
             <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
             <Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>\
             <Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\
             </Types>"
                .into(),
        ),
        (
            "_rels/.rels",
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
             <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\
             </Relationships>"
                .into(),
        ),
        (
            "xl/workbook.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
             <workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
             xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
             <sheets><sheet name=\"Sheet1\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>"
                .into(),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
             <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/>\
             </Relationships>"
                .into(),
        ),
        ("xl/worksheets/sheet1.xml", sheet),
    ];
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, xml) in parts {
        zip.start_file(name, opts).map_err(|e| e.to_string())?;
        zip.write_all(xml.as_bytes()).map_err(|e| e.to_string())?;
    }
    zip.finish()
        .map(|c| c.into_inner())
        .map_err(|e| e.to_string())
}

/// A workbook of `table`'s cells (#4143): each cell's text in its place,
/// merged cells merged, for a table that has no workbook of its own.
pub fn write_xlsx(table: &tracedraw_core::document::Table) -> Result<Vec<u8>, String> {
    let merged: Vec<(u32, u32, u32, u32)> = table
        .cells
        .iter()
        .filter(|c| c.row_span > 1 || c.col_span > 1)
        .map(|c| (c.row, c.col, c.row + c.row_span - 1, c.col + c.col_span - 1))
        .collect();
    write_rows(&table.text_rows(), &merged)
}

/// Decode an XML part from UTF-8, UTF-16 with BOM, or the character set
/// named in its `<?xml ... encoding="..."?>` prolog (`windows-1251`,
/// `gbk`, `shift_jis`, `windows-1250`, etc.), stripping any non-UTF-8
/// `encoding=` declaration so `roxmltree` parses the resulting UTF-8.
fn decode_xml_bytes(raw: &[u8]) -> String {
    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return strip_xml_encoding(&String::from_utf16_lossy(&units));
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return strip_xml_encoding(&String::from_utf16_lossy(&units));
    }
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_string();
    }
    let head = &raw[..raw.len().min(200)];
    let head_ascii: String = head.iter().map(|&b| b as char).collect();
    let enc = xml_declared_encoding(&head_ascii)
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::WINDOWS_1251);
    let (cow, _, _) = enc.decode(raw);
    strip_xml_encoding(&cow)
}

fn xml_declared_encoding(head: &str) -> Option<&str> {
    let end = head.find("?>")?;
    let decl = &head[..end];
    let pos = decl.find("encoding")?;
    let after = decl[pos + "encoding".len()..].trim_start();
    let after = after.strip_prefix('=')?.trim_start();
    let q = after.chars().next().filter(|&c| c == '"' || c == '\'')?;
    let rest = &after[1..];
    let close = rest.find(q)?;
    Some(&rest[..close])
}

fn strip_xml_encoding(xml: &str) -> String {
    match xml
        .find("?>")
        .filter(|&end| xml[..end].starts_with("<?xml"))
    {
        Some(end) => format!("<?xml version=\"1.0\"?>{}", &xml[end + 2..]),
        None => xml.to_string(),
    }
}

fn ooxml_escape_at(bytes: &[u8], i: usize) -> Option<u16> {
    let slice = bytes.get(i..i.checked_add(7)?)?;
    if slice[0] != b'_' || !matches!(slice[1], b'x' | b'X') || slice[6] != b'_' {
        return None;
    }
    let hex = std::str::from_utf8(&slice[2..6]).ok()?;
    u16::from_str_radix(hex, 16).ok()
}

/// Unescape OOXML `_xHHHH_` hex escapes (`ECMA-376` 22.4.2.4), including
/// surrogate pairs.
fn unescape_ooxml(s: &str) -> String {
    if !s.contains("_x") && !s.contains("_X") {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut units: Vec<u16> = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(u) = ooxml_escape_at(bytes, i) {
            units.push(u);
            i += 7;
            continue;
        }
        let ch = s[i..].chars().next().unwrap_or('\u{FFFD}');
        let mut buf = [0u16; 2];
        for u in ch.encode_utf16(&mut buf) {
            units.push(*u);
        }
        i += ch.len_utf8();
    }
    String::from_utf16_lossy(&units)
}

/// The text of a string item: its `t`, or its runs' `t`s together
/// (phonetic runs left out).
fn item_text(n: roxmltree::Node) -> String {
    let mut s = String::new();
    for t in n.descendants().filter(|d| d.has_tag_name("t")) {
        if t.ancestors().any(|a| a.has_tag_name("rPh")) {
            continue;
        }
        s.push_str(t.text().unwrap_or(""));
    }
    unescape_ooxml(&s)
}

fn shared_strings(xml: &str) -> Result<Vec<String>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| format!("sharedStrings.xml: {e}"))?;
    Ok(shared_values(&doc))
}

fn shared_values(doc: &roxmltree::Document<'_>) -> Vec<String> {
    doc.root_element()
        .children()
        .filter(|n| n.has_tag_name("si"))
        .map(item_text)
        .collect()
}

/// The column of a cell reference (`A1` 0, `AB7` 27).
pub fn column_of(r: &str) -> Option<usize> {
    let letters: String = r.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    if letters.is_empty() || letters.len() > 3 {
        return None;
    }
    let mut n = 0usize;
    for c in letters.chars() {
        n = n * 26 + (c.to_ascii_uppercase() as usize - 'A' as usize + 1);
    }
    Some(n - 1)
}

/// A number as a cell shows it plainly: whole numbers without a decimal
/// point, others without trailing zeros.
fn number_text(v: &str) -> String {
    match v.parse::<f64>() {
        Ok(x) if x.is_finite() && x.fract() == 0.0 && x.abs() < 1e15 => format!("{}", x as i64),
        Ok(x) if x.is_finite() => format!("{x}"),
        _ => v.to_string(),
    }
}

#[derive(Clone, Copy)]
enum NumberFormat {
    General,
    Integer(usize),
}

#[derive(Default)]
struct NumberFormats {
    display_codes: display::DisplayCodes,
    cells: Vec<u32>,
    custom: HashMap<u32, NumberFormat>,
}

impl NumberFormats {
    fn parse(root: roxmltree::Node) -> Result<Self, String> {
        if !root.has_tag_name("styleSheet") {
            return Err("invalid spreadsheet styles part".into());
        }
        let mut out = Self::default();
        if let Some(formats) = root.children().find(|n| n.has_tag_name("numFmts")) {
            let mut ids = std::collections::HashSet::new();
            for fmt in formats.children().filter(|n| n.has_tag_name("numFmt")) {
                let id = number_format_id(fmt)?.ok_or("number format without Id")?;
                if !ids.insert(id) {
                    return Err("duplicate number format Id".into());
                }
                let code = fmt
                    .attribute("formatCode")
                    .ok_or("number format without code")?;
                if code.len() <= 512 {
                    out.display_codes.custom.insert(id, code.to_owned());
                }
                if code.eq_ignore_ascii_case("General") {
                    out.custom.insert(id, NumberFormat::General);
                } else if (1..=32).contains(&code.len()) && code.bytes().all(|b| b == b'0') {
                    out.custom.insert(id, NumberFormat::Integer(code.len()));
                }
            }
        }
        let base: Vec<u32> = root
            .children()
            .find(|n| n.has_tag_name("cellStyleXfs"))
            .into_iter()
            .flat_map(|n| n.children().filter(|n| n.has_tag_name("xf")))
            .map(|xf| number_format_id(xf).map(|id| id.unwrap_or(0)))
            .collect::<Result<_, _>>()?;
        if let Some(formats) = root.children().find(|n| n.has_tag_name("cellXfs")) {
            for xf in formats.children().filter(|n| n.has_tag_name("xf")) {
                let direct = number_format_id(xf)?;
                let use_direct = match xf.attribute("applyNumberFormat") {
                    Some("0" | "false") => false,
                    None | Some("1" | "true") => true,
                    Some(_) => return Err("invalid applyNumberFormat value".into()),
                };
                let id = if let Some(id) = direct.filter(|_| use_direct) {
                    id
                } else {
                    match style_index(xf, "xfId")? {
                        Some(i) => *base.get(i).ok_or("number format base style not found")?,
                        None => 0,
                    }
                };
                out.cells.push(id);
            }
        }
        Ok(out)
    }

    fn display(&self, value: &str, style: usize) -> Result<String, String> {
        let id = if style == 0 && self.cells.is_empty() {
            0
        } else {
            *self.cells.get(style).ok_or("cell style not found")?
        };
        let number = value
            .parse::<f64>()
            .ok()
            .filter(|x| x.is_finite())
            .ok_or("invalid cell number")?;
        if let Some(text) = self.display_codes.render(id, number) {
            return Ok(text);
        }
        let format = match id {
            0 => NumberFormat::General,
            1 => NumberFormat::Integer(1),
            _ => *self
                .custom
                .get(&id)
                .ok_or_else(|| format!("unsupported number format {id}"))?,
        };
        match format {
            NumberFormat::General => Ok(number_text(value)),
            NumberFormat::Integer(pad) if number.fract() == 0.0 && number.abs() < 1e15 => {
                let digits = number.abs() as i64;
                let sign = if number < 0.0 { "-" } else { "" };
                Ok(format!("{sign}{digits:0pad$}"))
            }
            NumberFormat::Integer(_) => {
                Err("zero-padding requires a whole number within 15 digits".into())
            }
        }
    }
}

fn number_format_id(node: roxmltree::Node) -> Result<Option<u32>, String> {
    node.attribute("numFmtId")
        .map(|v| v.parse().map_err(|_| "invalid number format Id".into()))
        .transpose()
}

fn style_index(node: roxmltree::Node, attr: &str) -> Result<Option<usize>, String> {
    node.attribute(attr)
        .map(|v| v.parse().map_err(|_| format!("invalid {attr} style index")))
        .transpose()
}

fn range_column_styles(
    root: roxmltree::Node,
    range: CellRange,
) -> Result<Vec<Option<usize>>, String> {
    let mut styles = vec![None; range.width()];
    let mut next = 0;
    for cols in root.children().filter(|n| n.has_tag_name("cols")) {
        for col in cols.children().filter(|n| n.has_tag_name("col")) {
            let style = style_index(col, "style")?;
            let column = |attr| {
                col.attribute(attr)
                    .and_then(|n| n.parse::<usize>().ok())
                    .filter(|n| (1..=LAST_COLUMN).contains(n))
                    .map(|n| n - 1)
            };
            let min = column("min").ok_or("invalid first column style index")?;
            let max = column("max")
                .filter(|n| *n >= min)
                .ok_or("invalid last column style index")?;
            if min < next {
                return Err("column styles overlap or run backwards".into());
            }
            next = max + 1;
            let first = min.max(range.left);
            let last = max.min(range.right);
            if first <= last {
                styles[first - range.left..=last - range.left].fill(style);
            }
        }
    }
    Ok(styles)
}

fn sheet_row(row: roxmltree::Node, next_row: usize) -> Result<usize, String> {
    let index = match row.attribute("r") {
        Some(r) => row_index(r).ok_or("invalid worksheet row reference")?,
        None => {
            let first = row
                .children()
                .filter(|n| n.has_tag_name("c"))
                .find_map(|n| n.attribute("r"));
            match first {
                Some(r) => cell_address(r).ok_or("invalid worksheet cell reference")?.0,
                None => next_row,
            }
        }
    };
    Ok(index)
}

fn range_rows(
    xml: &str,
    shared: &[String],
    formats: &NumberFormats,
    range: Option<CellRange>,
    mut layout: Option<&mut Preview>,
) -> Result<Vec<Vec<String>>, String> {
    let doc = parse_range_xml(xml, "worksheet")?;
    let root = doc.root_element();
    if !root.has_tag_name("worksheet") {
        return Err("selected part is not a worksheet".into());
    }
    let data = root
        .children()
        .find(|n| n.has_tag_name("sheetData"))
        .ok_or("worksheet has no cell data")?;
    let range = match range {
        Some(range) => range,
        None => preview::used(data, layout.as_deref_mut().ok_or("missing preview")?)?,
    };
    let mut rows = vec![vec![String::new(); range.width()]; range.height()];
    let columns = range_column_styles(root, range)?;
    let preview = layout.is_some();
    if let Some(view) = layout.as_deref_mut() {
        view.drawings.retain_mut(|d| d.relative_to(range));
        view.grid(root, range, &columns);
    }
    let mut next_row = 0;
    let mut text_bytes = 0usize;
    for row in data.children().filter(|n| n.has_tag_name("row")) {
        let index = sheet_row(row, next_row)?;
        if index < next_row || index >= LAST_ROW {
            return Err("worksheet rows repeat or run backwards".into());
        }
        next_row = index + 1;
        if !(range.top..=range.bottom).contains(&index) {
            continue;
        }
        let row_style = match row.attribute("customFormat") {
            Some("1" | "true") => style_index(row, "s")?,
            None | Some("0" | "false") => None,
            Some(_) => return Err("invalid worksheet row customFormat value".into()),
        };
        if let Some(view) = layout.as_deref_mut() {
            view.row(index - range.top, row, row_style);
        }
        let mut next_col = 0;
        for cell in row.children().filter(|n| n.has_tag_name("c")) {
            let col = if let Some(r) = cell.attribute("r") {
                let (cell_row, col) = cell_address(r).ok_or("invalid worksheet cell reference")?;
                if cell_row != index {
                    return Err("cell reference does not match its worksheet row".into());
                }
                col
            } else {
                next_col
            };
            if col < next_col || col >= LAST_COLUMN {
                return Err("worksheet cells repeat or run backwards".into());
            }
            next_col = col + 1;
            if !(range.left..=range.right).contains(&col) {
                continue;
            }
            let offset = col - range.left;
            if let Some(view) = layout.as_deref_mut() {
                if matches!(cell.attribute("t"), None | Some("n") | Some("d")) {
                    view.numeric.insert((index - range.top, offset));
                }
                if let Some(style) = style_index(cell, "s")? {
                    view.cell(index - range.top, offset, style);
                }
            }
            let decode = || {
                let displayed = range_cell_text(cell, shared)?;
                match displayed {
                    RangeCell::Value(text) => Ok(text),
                    RangeCell::Number(value) => {
                        let style = style_index(cell, "s")?
                            .or(row_style)
                            .or(columns[offset])
                            .unwrap_or(0);
                        match formats.display(value, style) {
                            Ok(text) => Ok(Cow::Owned(text)),
                            Err(_) if preview => Ok(Cow::Owned(value.to_string())),
                            Err(e) => Err(e),
                        }
                    }
                }
            };
            let text =
                decode().map_err(|e: String| format!("{}{}: {e}", column_name(col), index + 1))?;
            text_bytes += text.len();
            if text_bytes > MAX_RANGE_TEXT {
                return Err("selected range text is too large".into());
            }
            rows[index - range.top][offset] = text.into_owned();
        }
    }
    Ok(rows)
}

enum RangeCell<'a> {
    Value(Cow<'a, str>),
    Number(&'a str),
}

fn range_cell_text<'a>(
    cell: roxmltree::Node<'a, '_>,
    shared: &'a [String],
) -> Result<RangeCell<'a>, String> {
    use RangeCell::{Number, Value};
    let value = cell
        .children()
        .find(|n| n.has_tag_name("v"))
        .and_then(|n| n.text());
    let v = value.unwrap_or("");
    let kind = cell.attribute("t");
    if value.is_none() && kind != Some("inlineStr") && cell.children().any(|n| n.has_tag_name("f"))
    {
        return Err("formula has no cached result".into());
    }
    match kind {
        Some("s") => {
            let text = v
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|i| shared.get(i))
                .ok_or("missing or invalid shared string")?;
            Ok(Value(Cow::Borrowed(text)))
        }
        Some("inlineStr") => {
            let text = cell
                .children()
                .find(|n| n.has_tag_name("is"))
                .map(item_text)
                .unwrap_or_default();
            Ok(Value(Cow::Owned(text)))
        }
        Some("b") => match v.trim() {
            "0" => Ok(Value(Cow::Borrowed("FALSE"))),
            "1" => Ok(Value(Cow::Borrowed("TRUE"))),
            _ => Err("invalid boolean cell value".into()),
        },
        Some("str" | "e") => Ok(Value(Cow::Owned(unescape_ooxml(v)))),
        None | Some("n") if v.trim().is_empty() => Ok(Value(Cow::Borrowed(""))),
        None | Some("n") => Ok(Number(v.trim())),
        _ => Err("unsupported spreadsheet cell value type".into()),
    }
}

fn sheet_rows(xml: &str, shared: &[String], grid: bool) -> Result<Vec<Vec<String>>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| format!("worksheet: {e}"))?;
    let Some(data) = doc.descendants().find(|n| n.has_tag_name("sheetData")) else {
        return Ok(Vec::new());
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    for row in data.children().filter(|n| n.has_tag_name("row")) {
        // Its place (`r`, from 1), for a grid.
        let at = row
            .attribute("r")
            .and_then(|r| r.trim().parse::<usize>().ok())
            .filter(|r| (1..=1_048_576).contains(r))
            .map(|r| r - 1);
        let mut cells: Vec<String> = Vec::new();
        let mut next = 0usize;
        for c in row.children().filter(|n| n.has_tag_name("c")) {
            let col = c.attribute("r").and_then(column_of).unwrap_or(next);
            next = col + 1;
            if col > 16_383 {
                continue;
            }
            let v = c
                .children()
                .find(|n| n.has_tag_name("v"))
                .and_then(|n| n.text())
                .unwrap_or("");
            let text = match c.attribute("t") {
                Some("s") => v
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| shared.get(i).cloned())
                    .unwrap_or_default(),
                Some("inlineStr") => c
                    .children()
                    .find(|n| n.has_tag_name("is"))
                    .map(item_text)
                    .unwrap_or_default(),
                Some("b") => (if v.trim() == "1" { "TRUE" } else { "FALSE" }).to_string(),
                Some("str") | Some("e") => unescape_ooxml(v),
                _ => number_text(v.trim()),
            };
            if cells.len() <= col {
                cells.resize(col + 1, String::new());
            }
            cells[col] = text;
        }
        while cells.last().is_some_and(|s| s.is_empty()) {
            cells.pop();
        }
        if grid {
            let at = at.unwrap_or(rows.len()).max(rows.len());
            if !cells.is_empty() {
                rows.resize(at, Vec::new());
                rows.push(cells);
            }
        } else if !cells.is_empty() {
            rows.push(cells);
        }
    }
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    for r in &mut rows {
        r.resize(width, String::new());
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn specified_columns_keep_numeric_looking_values_as_text() {
        use std::io::Read;

        let rows = vec![vec!["42".into(), "7000000".into()]];
        let bytes = write_rows_with_text_columns(&rows, &[], &[0]).unwrap();
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut xml = String::new();
        zip.by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        assert!(xml.contains("<c r=\"A1\" t=\"inlineStr\">"));
        assert!(xml.contains("<c r=\"B1\"><v>7000000</v></c>"));
    }

    fn package(parts: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let o: zip::write::SimpleFileOptions = Default::default();
            for &(name, body) in parts {
                z.start_file(name, o).unwrap();
                z.write_all(body.as_bytes()).unwrap();
            }
            z.finish().unwrap();
        }
        buf.into_inner()
    }

    /// A workbook made here, as a spreadsheet program writes one.
    fn book(sheet: &str, shared: &str) -> Vec<u8> {
        package(&[
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Cards" sheetId="1" r:id="rId7"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId7" Type="worksheet" Target="worksheets/cards.xml"/></Relationships>"#,
            ),
            ("xl/worksheets/cards.xml", sheet),
            ("xl/sharedStrings.xml", shared),
        ])
    }

    #[test]
    fn preview_keeps_styled_blanks_merges_and_sheet_dimensions() {
        let bytes = package(&[
            (
                "xl/workbook.xml",
                r#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Prices" r:id="x"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships><Relationship Id="x" Type="worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            ),
            (
                "xl/theme/theme1.xml",
                r#"<theme><clrScheme><accent1><srgbClr val="336699"/></accent1></clrScheme></theme>"#,
            ),
            (
                "xl/styles.xml",
                r#"<styleSheet><fonts><font/><font><name val="Arial"/><sz val="14"/><b/><i/><u val="double"/><strike/><color rgb="FF112233"/></font></fonts><fills><fill/><fill><patternFill patternType="solid"><fgColor theme="4"/></patternFill></fill></fills><cellXfs><xf/><xf fontId="1" fillId="1"/></cellXfs></styleSheet>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                r#"<worksheet><sheetFormatPr defaultRowHeight="15" defaultColWidth="9"/><cols><col min="2" max="3" width="17"/></cols><sheetData><row r="1" ht="28"><c r="A1" s="1" t="inlineStr"><is><t>Title</t></is></c></row><row r="3"><c r="B3" s="1"/></row></sheetData><mergeCells><mergeCell ref="A1:C2"/><mergeCell ref="B2:D3"/><mergeCell ref="bad"/></mergeCells></worksheet>"#,
            ),
        ]);
        let p = preview(&bytes).unwrap();
        assert_eq!(p.rows[0][0], "Title");
        assert_eq!(p.widths, [Some(9.0), Some(17.0), Some(17.0)]);
        assert_eq!(p.heights_pt, [Some(28.0), Some(15.0), Some(15.0)]);
        assert_eq!(p.merges, vec![[0, 0, 1, 2]]);
        assert_eq!(p.indices[2][1], 1);
        assert_eq!(p.styles[1].fill, Some([51, 102, 153]));
        let font = &p.fonts[p.styles[1].font];
        assert_eq!(font.color, Some([17, 34, 51]));
        assert_eq!(font.size_pt, Some(14.0));
        assert!(font.bold && font.italic && font.strike);
        assert_eq!(font.underline, tracedraw_core::LineStyle::DoubleThin);
    }

    #[test]
    fn workbook_preview_preserves_internal_gaps_and_bounds_sparse_sheets() {
        let bytes = write_rows(
            &[
                vec!["Title".into()],
                vec!["".into(), "".into()],
                vec!["".into(), "42".into()],
            ],
            &[],
        )
        .unwrap();
        assert_eq!(
            preview_rows(&bytes).unwrap(),
            vec![vec!["Title", ""], vec!["", ""], vec!["", "42"],]
        );
        assert!(preview_rows(b"invalid").is_err());
        let mut wide = vec!["a".to_string(); 33];
        wide[31] = "last".into();
        let bytes = write_rows(&vec![wide; 129], &[]).unwrap();
        let preview = preview_rows(&bytes).unwrap();
        assert_eq!(preview.len(), 129);
        assert_eq!(preview[127].len(), 33);
        assert_eq!(preview[127][31], "last");
        let bytes = write_rows(&vec![vec!["x".to_owned(); 40]; 513], &[]).unwrap();
        let bounded = super::preview(&bytes).unwrap();
        assert!(bounded.clipped);
        assert!(bounded.rows.len() * bounded.widths.len() <= MAX_RANGE_CELLS);
    }

    #[test]
    fn auto_range_finds_distant_cells_and_preserves_manual_edges() {
        let book = two_sheets(
            r#"<worksheet><cols><col min="35" max="35" width="19"/></cols><sheetData>
            <row r="259" ht="25"><c r="AI259"><v>42</v></c></row>
            <row r="261"><c r="AJ261"><v>7</v></c></row></sheetData>
            <mergeCells><mergeCell ref="AI259:AJ259"/></mergeCells></worksheet>"#,
        );
        let auto = preview_selection(&book, Some("Данные"), "").unwrap();
        assert_eq!(auto.rows.len(), 3);
        assert_eq!(auto.rows[0][0], "42");
        assert_eq!(auto.merges, [[0, 0, 0, 1]]);
        assert_eq!(auto.widths[0], Some(19.0));
        assert_eq!(auto.heights_pt[0], Some(25.0));
        let manual = preview_selection(&book, Some("Данные"), "AH258:AK262").unwrap();
        assert_eq!(manual.rows.len(), 5);
        assert_eq!(manual.rows[1][1], "42");
        assert_eq!(manual.rows[4].len(), 4);
        assert!(preview_selection(&book, Some("Данные"), "A1:XFD1000").is_err());
    }

    fn two_sheets(second: &str) -> Vec<u8> {
        package(&[
            (
                "xl/workbook.xml",
                r#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><bookViews><workbookView activeTab="1"/></bookViews><sheets><sheet name="First" r:id="rId8"/><sheet name="Charts" r:id="rId2"/><sheet name="Данные" r:id="rId7"/></sheets></workbook>"#,
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<Relationships><Relationship Id="rId8" Type="worksheet" Target="worksheets/first.xml"/><Relationship Id="rId2" Type="chartsheet" Target="chartsheets/chart.xml"/><Relationship Id="rId7" Type="worksheet" Target="/xl/worksheets/exact.xml"/><Relationship Id="rId3" Type="styles" Target="resources/styles.xml"/><Relationship Id="rId4" Type="sharedStrings" Target="resources/strings.xml"/></Relationships>"#,
            ),
            (
                "xl/worksheets/first.xml",
                r#"<worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>First only</t></is></c></row></sheetData></worksheet>"#,
            ),
            ("xl/worksheets/exact.xml", second),
            (
                "xl/resources/styles.xml",
                r#"<styleSheet><numFmts>
                    <numFmt numFmtId="164" formatCode="00000"/>
                    <numFmt numFmtId="165" formatCode="0.00;[Red](0.00)"/>
                </numFmts><cellStyleXfs><xf numFmtId="164"/></cellStyleXfs>
                <cellXfs><xf numFmtId="0"/><xf numFmtId="164"/><xf numFmtId="165"/>
                    <xf numFmtId="0" xfId="0" applyNumberFormat="0"/>
                </cellXfs></styleSheet>"#,
            ),
            (
                "xl/resources/strings.xml",
                "<sst><si><t>Я 7 10</t></si></sst>",
            ),
        ])
    }

    #[test]
    fn explicit_rectangle_preserves_unicode_text_types_and_empty_edges() {
        let bytes = two_sheets(
            r#"<worksheet><sheetData>
            <row r="1"><c r="C1"><v>99</v></c></row>
            <row r="3"><c r="B3" t="s"><v>0</v></c>
                <c r="C3" t="inlineStr"><is><t>Привет 42</t></is></c>
                <c r="D3" t="inlineStr"><is><t>00042</t></is></c>
                <c r="E3"><v>1234567890</v></c>
            </row>
            <row r="4"><c r="C4" s="1"><v>42</v></c></row>
        </sheetData></worksheet>"#,
        );
        assert_eq!(worksheet_names(&bytes).unwrap(), ["First", "Данные"]);
        assert_eq!(read_rows(&bytes).unwrap(), [["First only"]]);
        assert_eq!(
            read_range(&bytes, "Данные", "$b$2:$E$5").unwrap(),
            [
                ["", "", "", ""],
                ["Я 7 10", "Привет 42", "00042", "1234567890"],
                ["", "00042", "", ""],
                ["", "", "", ""],
            ]
        );
        assert!(read_range(&bytes, "Charts", "A1").is_err());
        assert!(read_range(&bytes, "Missing", "A1").is_err());
    }

    #[test]
    fn number_formats_apply_to_default_styles_or_decline_unsupported_values() {
        let bytes = two_sheets(
            r#"<worksheet><cols><col min="2" max="2" style="1"/></cols><sheetData>
            <row r="1"><c r="A1" s="3"><v>-42</v></c><c r="B1"><v>4</v></c><c r="C1" s="2"><v>3.5</v></c></row>
            <row r="2" s="1" customFormat="1"><c r="A2"><v>7</v></c><c r="B2" s="0"><v>3.50</v></c></row>
            <row r="3"><c r="A3" s="1"><v>4.5</v></c><c r="B3"><f>A2+1</f></c></row>
        </sheetData></worksheet>"#,
        );
        assert_eq!(
            read_range(&bytes, "Данные", "A1:B2").unwrap(),
            [["-00042", "00004"], ["00007", "3.5"]]
        );
        assert!(read_range(&bytes, "Данные", "C1")
            .unwrap_err()
            .contains("unsupported number format"));
        assert!(read_range(&bytes, "Данные", "A3")
            .unwrap_err()
            .contains("whole number"));
        assert!(read_range(&bytes, "Данные", "B3")
            .unwrap_err()
            .contains("no cached result"));
    }

    #[test]
    fn malformed_coordinates_and_overlarge_ranges_are_rejected() {
        let bytes = book("<worksheet><sheetData/></worksheet>", "<sst/>");
        for range in [
            "A0", "A01", "XFE1", "A1048577", "A1:B2:C3", "B1:A1", "Cards!A1", "A1:A513", "A1:IW1",
            "A1:IV65",
        ] {
            assert!(read_range(&bytes, "Cards", range).is_err(), "{range}");
        }
        assert_eq!(read_range(&bytes, "Cards", "XFD1048576").unwrap(), [[""]]);
        for body in [
            r#"<row r="2"><c r="A1"><v>1</v></c></row>"#,
            r#"<row r="2"><c r="A2"/><c r="A2"/></row>"#,
            r#"<row r="2"/><row r="2"/>"#,
            r#"<row r="100"/><row r="2"/>"#,
            r#"<row r="2"><c r="A2" t="s"><v>1</v></c></row>"#,
        ] {
            let sheet = format!("<worksheet><sheetData>{body}</sheetData></worksheet>");
            assert!(
                read_range(&book(&sheet, "<sst/>"), "Cards", "A1:B3").is_err(),
                "{body}"
            );
        }
        assert!(worksheet_names(b"not a ZIP").is_err());
    }

    #[test]
    fn the_first_sheet_reads_as_rows_of_text() {
        let shared = r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>Name</t></si><si><t>Photo</t></si><si><r><t>Ana </t></r><r><t>Silva</t></r></si><si><t>ana.jpg</t></si></sst>"#;
        let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
            <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c><c r="C1" t="inlineStr"><is><t>ID</t></is></c></row>
            <row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2" t="s"><v>3</v></c><c r="C2"><v>1042</v></c></row>
            <row r="4"><c r="A4" t="str"><v>Bo</v></c><c r="C4"><v>2.50</v></c><c r="D4"/></row>
        </sheetData></worksheet>"#;
        let rows = read_rows(&book(sheet, shared)).unwrap();
        assert_eq!(
            rows,
            vec![
                vec!["Name".to_string(), "Photo".into(), "ID".into()],
                vec!["Ana Silva".into(), "ana.jpg".into(), "1042".into()],
                vec!["Bo".into(), "".into(), "2.5".into()],
            ]
        );
    }

    #[test]
    fn column_letters_and_bad_input() {
        assert_eq!(column_of("A1"), Some(0));
        assert_eq!(column_of("Z9"), Some(25));
        assert_eq!(column_of("AB7"), Some(27));
        assert_eq!(column_of("12"), None);
        assert!(read_rows(b"not a zip").is_err());
    }

    #[test]
    fn written_workbooks_read_back() {
        // #4143: a table's cells as a workbook, read back the same.
        let rows = vec![
            vec!["Item".to_string(), "Qty".into(), "Note".into()],
            vec!["Paper <A4> & co".into(), "12".into(), "".into()],
            vec!["Ink".into(), "007".into(), "line\none".into()],
        ];
        let bytes = write_rows(&rows, &[(0, 0, 0, 1)]).unwrap();
        assert_eq!(read_rows(&bytes).unwrap(), rows);
        // An empty row keeps its place in a grid.
        let gap = vec![
            vec!["a".to_string(), "b".into()],
            vec!["".into(), "".into()],
            vec!["c".into(), "".into()],
        ];
        let bytes = write_rows(&gap, &[]).unwrap();
        assert_eq!(read_grid(&bytes).unwrap(), gap);
        assert_eq!(read_rows(&bytes).unwrap().len(), 2);
        assert_eq!(column_name(0), "A");
        assert_eq!(column_name(25), "Z");
        assert_eq!(column_name(26), "AA");
        assert_eq!(column_name(27), "AB");
        assert_eq!(column_name(701), "ZZ");
        assert_eq!(column_name(702), "AAA");
        assert!(plain_number("12") && plain_number("-3.5") && plain_number("0.25"));
        assert!(!plain_number("007") && !plain_number("1,5") && !plain_number(" 4"));
    }

    #[test]
    fn multilingual_cells_legacy_xml_encodings_and_ooxml_escapes_read() {
        let shared = r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>Позиция</t></si><si><t>日本語</t></si><si><t>مرحبا</t></si><si><t>A_x0020_B_x0416_</t></si></sst>"#;
        let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
            <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c><c r="C1" t="s"><v>2</v></c><c r="D1" t="s"><v>3</v></c></row>
        </sheetData></worksheet>"#;
        let rows = read_rows(&book(sheet, shared)).unwrap();
        assert_eq!(
            rows,
            vec![vec![
                "Позиция".to_string(),
                "日本語".into(),
                "مرحبا".into(),
                "A BЖ".into()
            ]]
        );

        // Non-UTF-8 sharedStrings.xml declared as windows-1251.
        let xml_1251 = "<?xml version=\"1.0\" encoding=\"windows-1251\"?><sst xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><si><t>Бумага</t></si></sst>";
        let (raw_1251, _, _) = encoding_rs::WINDOWS_1251.encode(xml_1251);
        let decoded = decode_xml_bytes(&raw_1251);
        assert_eq!(
            shared_strings(&decoded).unwrap(),
            vec!["Бумага".to_string()]
        );
    }
}

//! A narrow HTML clipboard reader. Explicit cells, including empty ones,
//! can preserve a selection's dimensions when plain text loses them.

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_ROWS: usize = 512;
const MAX_COLUMNS: usize = 256;
const MAX_CELLS: usize = 16_384;
const MAX_INLINE_DEPTH: usize = 32;

/// Read one explicit rectangular table. An unsupported structure has no
/// trustworthy geometry, so let the other clipboard representations win.
pub(super) fn parse(html: &str) -> Option<Vec<Vec<String>>> {
    if html.len() > MAX_BYTES {
        return None;
    }
    let mut rest = html.trim_end_matches('\0');
    if rest.contains('\0') {
        return None;
    }
    let mut grid = Grid::default();
    while !rest.is_empty() {
        if let Some(comment) = rest.strip_prefix("<!--") {
            let end = comment.find("-->")?;
            rest = comment.get(end + 3..)?;
        } else if let Some(markup) = rest.strip_prefix('<') {
            let end = tag_end(markup)?;
            let body = markup.get(..end)?;
            rest = markup.get(end + 1..)?;
            if body.starts_with(['!', '?']) {
                if grid.active() {
                    return None;
                }
                continue;
            }
            let tag = Tag::parse(body)?;
            if !grid.active()
                && !tag.closing
                && one_of(tag.name, &["script", "style", "title", "textarea"])
            {
                rest = skip_raw_text(rest, tag.name)?;
            } else {
                grid.tag(tag)?;
            }
        } else {
            let end = rest.find('<').unwrap_or(rest.len());
            grid.text(rest.get(..end)?)?;
            rest = rest.get(end..)?;
        }
    }
    (grid.finished && !grid.rows.is_empty()).then_some(grid.rows)
}

fn one_of(name: &str, set: &[&str]) -> bool {
    set.iter().any(|s| name.eq_ignore_ascii_case(s))
}

fn html_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

fn tag_end(input: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in input.bytes().enumerate() {
        if let Some(mark) = quote {
            if c == mark {
                quote = None;
            }
        } else {
            match c {
                b'\'' | b'"' => quote = Some(c),
                b'>' => return Some(i),
                b'<' => return None,
                _ => {}
            }
        }
    }
    None
}

/// Raw text outside the table can contain "<table>" in a string or
/// stylesheet. Such bytes are not markup.
fn skip_raw_text<'a>(input: &'a str, name: &str) -> Option<&'a str> {
    let bytes = input.as_bytes();
    for (i, prefix) in bytes.windows(name.len() + 2).enumerate() {
        if prefix.starts_with(b"</") && prefix.get(2..)?.eq_ignore_ascii_case(name.as_bytes()) {
            let after = input
                .get(i + prefix.len()..)?
                .trim_start_matches(html_space);
            if let Some(rest) = after.strip_prefix('>') {
                return Some(rest);
            }
        }
    }
    None
}

struct Tag<'a> {
    name: &'a str,
    closing: bool,
    empty: bool,
    spans_cells: bool,
}

impl<'a> Tag<'a> {
    fn parse(input: &'a str) -> Option<Self> {
        let closing = input.starts_with('/');
        let input = input.strip_prefix('/').unwrap_or(input);
        let len = input
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_'))
            .count();
        let (name, mut attrs) = input.split_at_checked(len)?;
        if !name.as_bytes().first()?.is_ascii_alphabetic()
            || !attrs.starts_with(html_space) && !attrs.starts_with('/') && !attrs.is_empty()
        {
            return None;
        }
        let mut empty = false;
        let mut spans_cells = false;
        let mut span_attrs = [false; 2];
        loop {
            attrs = attrs.trim_start_matches(html_space);
            if attrs.is_empty() {
                break;
            }
            if closing {
                return None;
            }
            if attrs == "/" {
                empty = true;
                break;
            }
            let key_end = attrs
                .find(|c: char| html_space(c) || matches!(c, '=' | '/' | '\'' | '"'))
                .unwrap_or(attrs.len());
            if key_end == 0 {
                return None;
            }
            let (key, tail) = attrs.split_at_checked(key_end)?;
            attrs = tail.trim_start_matches(html_space);
            let mut value = None;
            if let Some(tail) = attrs.strip_prefix('=') {
                let tail = tail.trim_start_matches(html_space);
                let first = tail.chars().next()?;
                if matches!(first, '\'' | '"') {
                    let tail = tail.get(1..)?;
                    let end = tail.find(first)?;
                    value = tail.get(..end);
                    attrs = tail.get(end + 1..)?;
                    if !attrs.is_empty() && !attrs.starts_with(html_space) && attrs != "/" {
                        return None;
                    }
                } else {
                    let end = tail.find(html_space).unwrap_or(tail.len());
                    let (unquoted, remainder) = tail.split_at_checked(end)?;
                    if unquoted.contains(['"', '\'', '=', '`']) {
                        return None;
                    }
                    value = Some(unquoted);
                    attrs = remainder;
                }
            }
            if let Some(index) = ["rowspan", "colspan"]
                .iter()
                .position(|attr| key.eq_ignore_ascii_case(attr))
            {
                spans_cells |= span_attrs[index] || value.map(str::trim) != Some("1");
                span_attrs[index] = true;
            }
        }
        Some(Self {
            name,
            closing,
            empty,
            spans_cells,
        })
    }

    fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }
}

#[derive(Default)]
struct Grid<'a> {
    started: bool,
    finished: bool,
    section: Option<&'a str>,
    colgroup: bool,
    rows: Vec<Vec<String>>,
    row: Option<Vec<String>>,
    cell: Option<Cell<'a>>,
    cells: usize,
}

impl<'a> Grid<'a> {
    fn active(&self) -> bool {
        self.started && !self.finished
    }

    fn tag(&mut self, tag: Tag<'a>) -> Option<()> {
        if tag.is("table") {
            if tag.empty {
                return None;
            }
            if tag.closing {
                if !self.active() || self.row.is_some() || self.section.is_some() || self.colgroup {
                    return None;
                }
                self.finished = true;
            } else {
                if self.started {
                    return None;
                }
                self.started = true;
            }
            return Some(());
        }
        if !self.active() {
            return Some(());
        }
        if one_of(tag.name, &["td", "th"]) {
            if tag.empty || tag.spans_cells {
                return None;
            }
            let row = self.row.as_mut()?;
            if tag.closing {
                let cell = self.cell.take()?;
                if !tag.is(cell.tag) || !cell.inline.is_empty() {
                    return None;
                }
                row.push(cell.finish());
                self.cells += 1;
            } else {
                if self.cell.is_some() || row.len() >= MAX_COLUMNS || self.cells >= MAX_CELLS {
                    return None;
                }
                self.cell = Some(Cell::new(tag.name));
            }
        } else if tag.is("tr") {
            if tag.empty || self.cell.is_some() || self.colgroup {
                return None;
            }
            if tag.closing {
                let row = self.row.take()?;
                if row.is_empty()
                    || self
                        .rows
                        .first()
                        .is_some_and(|first| first.len() != row.len())
                {
                    return None;
                }
                self.rows.push(row);
            } else {
                if self.row.is_some() || self.rows.len() >= MAX_ROWS {
                    return None;
                }
                self.row = Some(Vec::new());
            }
        } else if let Some(cell) = self.cell.as_mut() {
            cell.tag(tag)?;
        } else if one_of(tag.name, &["thead", "tbody", "tfoot"]) {
            if tag.empty || self.row.is_some() || self.colgroup {
                return None;
            }
            if tag.closing {
                if !tag.is(self.section.take()?) {
                    return None;
                }
            } else if self.section.replace(tag.name).is_some() {
                return None;
            }
        } else if tag.is("colgroup") {
            if tag.empty
                || self.row.is_some()
                || self.section.is_some()
                || !self.rows.is_empty()
                || tag.closing != self.colgroup
            {
                return None;
            }
            self.colgroup = !tag.closing;
        } else if !(tag.is("col") && self.colgroup && !tag.closing) {
            return None;
        }
        Some(())
    }

    fn text(&mut self, text: &str) -> Option<()> {
        if let Some(cell) = self.cell.as_mut() {
            cell.text(text)?;
        } else if self.active() && !text.chars().all(html_space) {
            return None;
        }
        Some(())
    }
}

struct Cell<'a> {
    tag: &'a str,
    inline: Vec<&'a str>,
    value: String,
    space: bool,
    line: bool,
}

impl<'a> Cell<'a> {
    fn new(tag: &'a str) -> Self {
        Self {
            tag,
            inline: Vec::new(),
            value: String::new(),
            space: false,
            line: false,
        }
    }

    fn tag(&mut self, tag: Tag<'a>) -> Option<()> {
        if !tag.closing && tag.is("br") {
            self.value.push('\n');
            self.space = false;
            self.line = false;
        } else if !tag.closing && tag.is("wbr") {
            // A wrapping hint does not insert a line break.
        } else {
            let block = one_of(tag.name, &["div", "p"]);
            if !block
                && !one_of(
                    tag.name,
                    &[
                        "span", "font", "a", "b", "strong", "i", "em", "u", "s", "strike", "small",
                        "big", "sup", "sub", "mark", "code", "abbr", "label", "o:p",
                    ],
                )
            {
                return None;
            }
            if block {
                self.line = true;
            }
            if tag.closing {
                if !tag.is(self.inline.pop()?) {
                    return None;
                }
            } else if !tag.empty {
                if self.inline.len() >= MAX_INLINE_DEPTH {
                    return None;
                }
                self.inline.push(tag.name);
            }
        }
        Some(())
    }

    fn push(&mut self, c: char, literal: bool) {
        if !literal && html_space(c) {
            self.space = true;
            return;
        }
        if !self.value.is_empty() && !self.value.ends_with('\n') {
            if self.line {
                self.value.push('\n');
            } else if self.space {
                self.value.push(' ');
            }
        }
        self.space = false;
        self.line = false;
        self.value.push(c);
    }

    fn text(&mut self, mut input: &str) -> Option<()> {
        while let Some(amp) = input.find('&') {
            for c in input.get(..amp)?.chars() {
                self.push(c, false);
            }
            input = input.get(amp + 1..)?;
            let len = input
                .bytes()
                .take(32)
                .take_while(|c| c.is_ascii_alphanumeric() || *c == b'#')
                .count();
            if len > 0 && input.as_bytes().get(len) == Some(&b';') {
                self.push(entity(input.get(..len)?)?, true);
                input = input.get(len + 1..)?;
            } else {
                self.push('&', true);
            }
        }
        for c in input.chars() {
            self.push(c, false);
        }
        Some(())
    }

    fn finish(self) -> String {
        if self.value == "\n" {
            // A single BR is the clipboard's placeholder for an empty cell.
            String::new()
        } else {
            self.value
        }
    }
}

fn entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = if let Some(hex) = number.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            number.parse().ok()?
        };
        // HTML remaps these legacy codes. Do not silently turn them into
        // controls where another clipboard representation has the text.
        if code == 0 || (0x80..=0x9f).contains(&code) {
            return None;
        }
        return char::from_u32(code);
    }
    Some(match name {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "hellip" => '\u{2026}',
        "copy" | "COPY" => '©',
        "reg" | "REG" => '®',
        "trade" => '™',
        "euro" => '€',
        "pound" => '£',
        "cent" => '¢',
        "laquo" => '«',
        "raquo" => '»',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_selection_preserves_every_explicit_row_and_column() {
        let blank = "<td><br></td>";
        let row = format!("<tr>{}</tr>", blank.repeat(4));
        let middle = format!("<tr>{blank}<td>ALPHA</td><td>00042</td>{blank}</tr>");
        let html = format!(
            "<!DOCTYPE html><html><head><style>td {{ color:red }}</style></head>
             <body><table><colgroup span='4'></colgroup>{}{middle}{}</table></body></html>",
            row.repeat(3),
            row.repeat(3),
        );
        let rows = parse(&html).expect("explicit 7 by 4 table");
        assert_eq!(rows.len(), 7);
        assert!(rows.iter().all(|row| row.len() == 4));
        assert_eq!(rows[3], ["", "ALPHA", "00042", ""]);
        assert_eq!(rows.iter().flatten().filter(|s| !s.is_empty()).count(), 2);
    }

    #[test]
    fn case_entities_and_breaks_in_cell_markup() {
        let html = r#"Version:1.0
            <html><head><script>let a = "<table>";</script></head><body>
            <!-- <table>ignored</table> -->
            <TaBlE><THEAD><TR><TH colspan = "1">Name</TH><TH>Note</TH></TR></THEAD>
            <tBoDy><Tr><Td ROWSPAN=1><SPAn title="> 'x'">Ё &AMP; &lt;&gt;</span></tD>
            <TD>A<Br />&#x41;&#66; &quot;&apos;&nbsp;C<!-- text --></TD></tr></tBoDy>
            </TABLE></body></html>"#;
        let rows = parse(html).expect("table");
        assert_eq!(rows, [["Name", "Note"], ["Ё & <>", "A\nAB \"'\u{a0}C"]]);
        assert_eq!(
            parse("<table><tr><td><div>first</div><p>second</p></td></tr></table>").unwrap(),
            [["first\nsecond"]],
        );
        assert_eq!(
            parse("<table><tr><td>&ndash;&mdash;&hellip;</td></tr></table>").unwrap(),
            [["\u{2013}\u{2014}\u{2026}"]],
        );
    }

    #[test]
    fn rejects_malformed_ambiguous_or_unfaithful_tables() {
        for html in [
            "",
            "<table></table>",
            "<table><tr></tr></table>",
            "<table><tr><td>one</td>",
            "<table><tr><td>one<td>two</td></tr></table>",
            "<table><tr><td>one</th></tr></table>",
            "<table><tr><td>one</td></tr><tr><td>a</td><td>b</td></tr></table>",
            "<table><tr><td><table><tr><td>x</td></tr></table></td></tr></table>",
            "<table><tr><td>x</td></tr></table><table><tr><td>y</td></tr></table>",
            "<table><tr><td ROWSPAN='2'>x</td></tr></table>",
            "<table><tr><td colspan=0>x</td></tr></table>",
            "<table><tr><td rowspan=1 ROWSPAN=1>x</td></tr></table>",
            "<table><tr><td><b>x</strong></td></tr></table>",
            "<table><tr><td>&unknown;</td></tr></table>",
            "<table><tr><td>&#128;</td></tr></table>",
            "<table><colgroup/><tr><td>x</td></tr></table>",
            "<table><tr><td title='broken=x>text</td></tr></table>",
            "<table><tr>loose content<td>x</td></tr></table>",
            "<table><tbody><tr><td>x</td></tr></table>",
        ] {
            assert!(parse(html).is_none(), "{html}");
        }
    }

    #[test]
    fn input_rows_columns_and_cell_budget_are_independently_bounded() {
        fn table(rows: usize, cols: usize) -> String {
            let row = format!("<tr>{}</tr>", "<td></td>".repeat(cols));
            format!("<table>{}</table>", row.repeat(rows))
        }
        for html in [
            " ".repeat(MAX_BYTES + 1),
            table(MAX_ROWS + 1, 1),
            table(1, MAX_COLUMNS + 1),
            table(MAX_CELLS / MAX_COLUMNS + 1, MAX_COLUMNS),
        ] {
            assert!(parse(&html).is_none());
        }
        assert!(parse(&table(MAX_CELLS / MAX_COLUMNS, MAX_COLUMNS)).is_some());
    }
}

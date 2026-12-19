//! Appearance of the bounded first-sheet preview. Keep the original workbook untouched.
use super::{cell_address, parse_range_xml, CellRange};
use roxmltree::Node;

type Rgb = [u8; 3];

#[derive(Default)]
pub struct PreviewFont {
    pub family: Option<String>,
    pub size_pt: Option<f64>,
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub underline: tracedraw_core::LineStyle,
    pub color: Option<Rgb>,
}

#[derive(Default, Clone, Copy)]
pub struct PreviewStyle {
    pub font: usize,
    pub horizontal: Option<tracedraw_core::TextAlign>,
    pub vertical: Option<tracedraw_core::VerticalAlign>,
    /// Top, right, bottom and left. Width in points and RGB colour.
    /// An absent border record differs from an explicitly empty record.
    pub edges: Option<[Option<(f64, Rgb)>; 4]>,
    pub fill: Option<Rgb>,
}

#[derive(Default)]
pub struct Preview {
    pub drawings: Vec<super::Drawing>,
    /// True when the used rectangle exceeds the safe preview budget.
    pub clipped: bool,
    pub numeric: std::collections::HashSet<(usize, usize)>,
    pub rows: Vec<Vec<String>>,
    pub widths: Vec<Option<f64>>,
    pub heights_pt: Vec<Option<f64>>,
    pub fonts: Vec<PreviewFont>,
    pub normal_font: usize,
    pub styles: Vec<PreviewStyle>,
    pub indices: Vec<Vec<usize>>,
    explicit: std::collections::HashSet<(usize, usize)>,
    /// Top, left, bottom and right, zero-based and inclusive.
    pub merges: Vec<[usize; 4]>,
}

fn child<'a, 'b>(node: Node<'a, 'b>, tag: &str) -> Option<Node<'a, 'b>> {
    node.children().find(|n| n.has_tag_name(tag))
}

fn dimension(n: Node, name: &str, limit: f64) -> Option<f64> {
    n.attribute(name)?
        .parse::<f64>()
        .ok()
        .filter(|v| *v > 0.0 && *v <= limit)
}

pub(super) fn rgb(value: &str) -> Option<Rgb> {
    if !matches!(value.len(), 6 | 8) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(value, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}

const THEME: [&str; 12] = [
    "lt1", "dk1", "lt2", "dk2", "accent1", "accent2", "accent3", "accent4", "accent5", "accent6",
    "hlink", "folHlink",
];
const INDEXED: [u32; 64] = [
    0, 0xffffff, 0xff0000, 0x00ff00, 0x0000ff, 0xffff00, 0xff00ff, 0x00ffff, 0, 0xffffff, 0xff0000,
    0x00ff00, 0x0000ff, 0xffff00, 0xff00ff, 0x00ffff, 0x800000, 0x008000, 0x000080, 0x808000,
    0x800080, 0x008080, 0xc0c0c0, 0x808080, 0x9999ff, 0x993366, 0xffffcc, 0xccffff, 0x660066,
    0xff8080, 0x0066cc, 0xccccff, 0x000080, 0xff00ff, 0xffff00, 0x00ffff, 0x800080, 0x800000,
    0x008080, 0x0000ff, 0x00ccff, 0xccffff, 0xccffcc, 0xffff99, 0x99ccff, 0xff99cc, 0xcc99ff,
    0xffcc99, 0x3366ff, 0x33cccc, 0x99cc00, 0xffcc00, 0xff9900, 0xff6600, 0x666699, 0x969696,
    0x003366, 0x339966, 0x003300, 0x333300, 0x993300, 0x993366, 0x333399, 0x333333,
];

// Tint changes HSL lightness, keeping hue and saturation fixed.
pub(super) fn tint(rgb: Rgb, t: f64) -> Rgb {
    if t == 0.0 {
        return rgb;
    }
    let [r, g, b] = rgb.map(f64::from);
    let l = (r.max(g).max(b) + r.min(g).min(b)) / 2.0;
    let next = if t < 0.0 {
        l * (1.0 + t)
    } else {
        l + t * (255.0 - l)
    };
    let scale = next.min(255.0 - next) / l.min(255.0 - l).max(0.5);
    rgb.map(|c| {
        (next + (f64::from(c) - l) * scale)
            .round()
            .clamp(0.0, 255.0) as u8
    })
}

impl Preview {
    pub(super) fn read_styles(&mut self, root: Node, theme: Option<&str>) {
        let theme = theme.and_then(|xml| parse_range_xml(xml, "theme").ok());
        let scheme = theme
            .as_ref()
            .and_then(|doc| doc.descendants().find(|n| n.has_tag_name("clrScheme")));
        let palette = THEME.map(|tag| {
            let entry = child(scheme?, tag)?.children().find(Node::is_element)?;
            rgb(entry
                .attribute("lastClr")
                .or_else(|| entry.attribute("val"))?)
        });
        let custom: Vec<_> = child(root, "colors")
            .and_then(|n| child(n, "indexedColors"))
            .into_iter()
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name("rgbColor"))
            .take(64)
            .map(|n| n.attribute("rgb").and_then(rgb))
            .collect();
        let color = |n: Node| -> Option<Rgb> {
            let base = if let Some(v) = n.attribute("rgb") {
                rgb(v)?
            } else if let Some(v) = n.attribute("theme") {
                palette.get(v.parse::<usize>().ok()?).copied().flatten()?
            } else {
                let i = n.attribute("indexed")?.parse::<usize>().ok()?;
                let [_, r, g, b] = INDEXED.get(i)?.to_be_bytes();
                custom.get(i).copied().flatten().unwrap_or([r, g, b])
            };
            let t = n
                .attribute("tint")
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|v| (-1.0..=1.0).contains(v))
                .unwrap_or(0.0);
            Some(tint(base, t))
        };
        let borders: Vec<_> = child(root, "borders").into_iter()
            .flat_map(|n| n.children()).filter(|n| n.has_tag_name("border"))
            .take(65536).map(|border| {
                ["top", "right", "bottom", "left"].map(|side| {
                    let edge = child(border, side)?;
                    let width = match edge.attribute("style")? {
                        "none" => return None,
                        "hair" => 0.25,
                        "medium" | "mediumDashed" | "mediumDashDot" | "mediumDashDotDot" => 1.5,
                        "thick" | "double" => 2.25,
                        _ => 0.75,
                    };
                    Some((width, child(edge, "color").and_then(color).unwrap_or([0; 3])))
                })
            }).collect();
        if let Some(fonts) = child(root, "fonts") {
            for f in fonts
                .children()
                .filter(|n| n.has_tag_name("font"))
                .take(65536)
            {
                let flag = |tag| {
                    child(f, tag)
                        .is_some_and(|v| !matches!(v.attribute("val"), Some("0" | "false" | "off")))
                };
                self.fonts.push(PreviewFont {
                    family: child(f, "name")
                        .and_then(|v| v.attribute("val"))
                        .filter(|s| !s.is_empty() && s.len() <= 256)
                        .map(str::to_owned),
                    size_pt: child(f, "sz").and_then(|n| dimension(n, "val", 409.0)),
                    bold: flag("b"),
                    italic: flag("i"),
                    strike: flag("strike"),
                    underline: match child(f, "u").map(|n| n.attribute("val").unwrap_or("single")) {
                        Some("double" | "doubleAccounting") => {
                            tracedraw_core::LineStyle::DoubleThin
                        }
                        Some("single" | "singleAccounting") => {
                            tracedraw_core::LineStyle::SingleThin
                        }
                        _ => tracedraw_core::LineStyle::None,
                    },
                    color: child(f, "color").and_then(color),
                });
            }
        }
        let fills: Vec<_> = child(root, "fills")
            .into_iter()
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name("fill"))
            .take(65536)
            .map(|n| {
                let pat = child(n, "patternFill")?;
                if pat.attribute("patternType") != Some("solid") {
                    return None;
                }
                color(child(pat, "fgColor")?)
            })
            .collect();
        let bases: Vec<_> = child(root, "cellStyleXfs")
            .into_iter()
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name("xf"))
            .take(65536)
            .collect();
        self.normal_font = bases
            .first()
            .and_then(|n| n.attribute("fontId"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if let Some(xfs) = child(root, "cellXfs") {
            for xf in xfs.children().filter(|n| n.has_tag_name("xf")).take(65536) {
                let base = xf
                    .attribute("xfId")
                    .and_then(|s| s.parse::<usize>().ok())
                    .and_then(|i| bases.get(i));
                let id = |attr: &str, apply: &str| {
                    let own = xf
                        .attribute(attr)
                        .filter(|_| !matches!(xf.attribute(apply), Some("0" | "false")));
                    own.or_else(|| base.and_then(|n| n.attribute(attr)))
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0)
                };
                let alignment = child(xf, "alignment")
                    .filter(|_| !matches!(xf.attribute("applyAlignment"), Some("0" | "false")))
                    .or_else(|| base.and_then(|n| child(*n, "alignment")));
                use tracedraw_core::{TextAlign, VerticalAlign};
                self.styles.push(PreviewStyle {
                    horizontal: match alignment.and_then(|a| a.attribute("horizontal")) {
                        Some("left") => Some(TextAlign::Left),
                        Some("center") => Some(TextAlign::Center),
                        Some("right") => Some(TextAlign::Right),
                        Some("justify") => Some(TextAlign::Justify),
                        _ => None,
                    },
                    vertical: match alignment.and_then(|a| a.attribute("vertical")) {
                        Some("top") => Some(VerticalAlign::Top),
                        Some("center") => Some(VerticalAlign::Center),
                        Some("bottom") => Some(VerticalAlign::Bottom),
                        _ => None,
                    },
                    font: id("fontId", "applyFont"),
                    edges: borders.get(id("borderId", "applyBorder")).copied(),
                    fill: fills.get(id("fillId", "applyFill")).copied().flatten(),
                });
            }
        }
    }

    pub(super) fn grid(&mut self, root: Node, range: CellRange, columns: &[Option<usize>]) {
        let defaults = child(root, "sheetFormatPr");
        self.widths =
            vec![defaults.and_then(|n| dimension(n, "defaultColWidth", 256.0)); range.width()];
        self.heights_pt =
            vec![defaults.and_then(|n| dimension(n, "defaultRowHeight", 410.0)); range.height()];
        self.indices = vec![columns.iter().map(|s| s.unwrap_or(0)).collect(); range.height()];
        for col in root
            .children()
            .filter(|n| n.has_tag_name("cols"))
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name("col"))
        {
            let index = |attr: &str| col.attribute(attr).and_then(|s| s.parse::<usize>().ok());
            if let (Some(lo), Some(hi), Some(w)) =
                (index("min"), index("max"), dimension(col, "width", 256.0))
            {
                if let Some(cols) = self.widths.get_mut(
                    lo.saturating_sub(1).saturating_sub(range.left)
                        ..hi.saturating_sub(range.left).min(range.width()),
                ) {
                    cols.fill(Some(w));
                }
            }
        }
        let mut taken = vec![false; range.width() * range.height()];
        for item in root
            .children()
            .filter(|n| n.has_tag_name("mergeCells"))
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name("mergeCell"))
        {
            let Some((a, b)) = item.attribute("ref").and_then(|r| r.split_once(':')) else {
                continue;
            };
            let (Some((y, x)), Some((bottom, right))) = (cell_address(a), cell_address(b)) else {
                continue;
            };
            let (end, last) = (bottom.min(range.bottom), right.min(range.right));
            if y > end || x > last || (x == last && y == end) {
                continue;
            }
            if y < range.top || x < range.left {
                continue;
            }
            let (y, x, end, last) = (
                y - range.top,
                x - range.left,
                end - range.top,
                last - range.left,
            );
            let slots = || (y..=end).flat_map(|r| (x..=last).map(move |c| r * range.width() + c));
            if slots().any(|i| taken.get(i).copied().unwrap_or(true)) {
                continue;
            }
            for i in slots() {
                if let Some(flag) = taken.get_mut(i) {
                    *flag = true;
                }
            }
            self.merges.push([y, x, end, last]);
        }
    }

    pub(super) fn row(&mut self, index: usize, row: Node, style: Option<usize>) {
        if let (Some(h), Some(slot)) = (dimension(row, "ht", 410.0), self.heights_pt.get_mut(index))
        {
            *slot = Some(h);
        }
        if let (Some(s), Some(cells)) = (style, self.indices.get_mut(index)) {
            cells.fill(s);
        }
    }

    pub(super) fn cell(&mut self, row: usize, col: usize, style: usize) {
        self.explicit.insert((row, col));
        if let Some(slot) = self.indices.get_mut(row).and_then(|r| r.get_mut(col)) {
            *slot = style;
        }
    }

    pub(super) fn finish(&mut self, mut rows: Vec<Vec<String>>) -> Result<(), String> {
        let mut height = 0;
        let mut width = 0;
        for (y, row) in rows.iter().enumerate() {
            for (x, text) in row.iter().enumerate() {
                let filled = self
                    .indices
                    .get(y)
                    .and_then(|r| r.get(x))
                    .and_then(|i| self.styles.get(*i))
                    .is_some_and(|s| s.fill.is_some() || s.edges.is_some_and(|e| e.iter().any(Option::is_some)));
                if !text.is_empty() || (filled && self.explicit.contains(&(y, x))) {
                    height = height.max(y + 1);
                    width = width.max(x + 1);
                }
            }
        }
        for d in &self.drawings {
            let (y, x) = d.last_cell();
            height = height.max(y + 1);
            width = width.max(x + 1);
        }
        self.merges.retain(|&[y, x, _, _]| y < height && x < width);
        for &[_, _, end, last] in &self.merges {
            height = height.max(end + 1);
            width = width.max(last + 1);
        }
        if height == 0 {
            return Err("empty preview".into());
        }
        rows.truncate(height);
        for row in &mut rows {
            row.truncate(width);
        }
        self.rows = rows;
        self.widths.truncate(width);
        self.heights_pt.truncate(height);
        Ok(())
    }
}

// Find the occupied rectangle before allocating a dense table. A worksheet
// dimension may include formatted but unused rows at the end of the file.
pub(super) fn used(data: Node, view: &mut Preview) -> Result<CellRange, String> {
    let mut top = usize::MAX;
    let mut left = usize::MAX;
    let mut bottom = 0;
    let mut right = 0;
    let mut next = 0;
    for row in data.children().filter(|n| n.has_tag_name("row")) {
        let y = super::sheet_row(row, next)?;
        next = y + 1;
        let mut next_col = 0;
        for cell in row.children().filter(|n| n.has_tag_name("c")) {
            let x = match cell.attribute("r") {
                Some(addr) => cell_address(addr).ok_or("invalid cell address")?.1,
                None => next_col,
            };
            next_col = x + 1;
            let filled = cell
                .attribute("s")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|i| view.styles.get(i))
                .is_some_and(|s| s.fill.is_some() || s.edges.is_some_and(|e| e.iter().any(Option::is_some)));
            if !filled
                && !cell.descendants().any(|n| {
                    (n.has_tag_name("v") || n.has_tag_name("t") || n.has_tag_name("f"))
                        && n.text().is_some_and(|s| !s.is_empty())
                })
            {
                continue;
            }
            top = top.min(y);
            left = left.min(x);
            bottom = bottom.max(y);
            right = right.max(x);
        }
    }
    for d in &view.drawings {
        top = top.min(d.row);
        left = left.min(d.col);
        let (y, x) = d.last_cell();
        bottom = bottom.max(y);
        right = right.max(x);
    }
    if top == usize::MAX {
        return Err("empty preview".into());
    }
    // Include the blank tail of a merged heading anchored inside the used area.
    if let Some(root) = data.parent() {
        for item in root
            .children()
            .filter(|n| n.has_tag_name("mergeCells"))
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name("mergeCell"))
        {
            let Some((a, b)) = item.attribute("ref").and_then(|s| s.split_once(':')) else {
                continue;
            };
            let (Some((y, x)), Some((end, last))) = (cell_address(a), cell_address(b)) else {
                continue;
            };
            if (top..=bottom).contains(&y) && (left..=right).contains(&x) {
                bottom = bottom.max(end);
                right = right.max(last);
            }
        }
    }
    let width = (right - left + 1).min(super::MAX_RANGE_COLUMNS);
    let height = (bottom - top + 1)
        .min(super::MAX_RANGE_ROWS)
        .min(super::MAX_RANGE_CELLS / width);
    view.clipped = width < right - left + 1 || height < bottom - top + 1;
    Ok(CellRange {
        top,
        left,
        bottom: top + height - 1,
        right: left + width - 1,
    })
}

#[test]
fn xlsx_alignment_respects_the_base_style_and_apply_flag() {
    let xml = r#"<styleSheet><borders><border><right style="medium"><color rgb="FF112233"/></right></border></borders><cellStyleXfs><xf><alignment horizontal="right"/></xf></cellStyleXfs>
        <cellXfs><xf xfId="0" applyAlignment="0"><alignment horizontal="left"/></xf>
        <xf><alignment horizontal="center" vertical="bottom"/></xf></cellXfs></styleSheet>"#;
    let doc = roxmltree::Document::parse(xml).expect("styles");
    let mut preview = Preview::default();
    preview.read_styles(doc.root_element(), None);
    assert_eq!(preview.styles[0].edges.expect("edges")[1], Some((1.5, [17, 34, 51])));
    assert_eq!(preview.styles[0].horizontal, Some(tracedraw_core::TextAlign::Right));
    assert_eq!(preview.styles[1].horizontal, Some(tracedraw_core::TextAlign::Center));
    assert_eq!(preview.styles[1].vertical, Some(tracedraw_core::VerticalAlign::Bottom));
}

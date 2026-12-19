//! Convert spreadsheet preview measurements to the document's millimetres.
use tracedraw_core::{Color, Fill, Point, Rect, Stroke, Table, TextAlign, TextSpan};
use tracedraw_io::xlsx::{Preview, PreviewFont};

fn solid([r, g, b]: [u8; 3]) -> Fill {
    Fill::Solid(Color::rgb8(r, g, b))
}

fn span(text: &str, font: Option<&PreviewFont>) -> TextSpan {
    let family = font.and_then(|f| f.family.as_deref()).unwrap_or("Arial");
    let size = font.and_then(|f| f.size_pt).unwrap_or(10.0);
    let mut s = TextSpan::new(text, family, size);
    if let Some(f) = font {
        s.bold = f.bold;
        s.italic = f.italic;
        s.underline = f.underline;
        if f.strike {
            s.strikethrough = tracedraw_core::LineStyle::SingleThin;
        }
        s.fill = f.color.map(solid);
    }
    s
}

const MM_PER_PIXEL: f64 = 25.4 / 96.0;

// Spreadsheet column widths are expressed in maximum digit advances
// of the Normal font. Round at 96 dpi, independently of the canvas zoom.
fn digit_width(font: Option<&PreviewFont>) -> f64 {
    let para = tracedraw_core::ParagraphStyle::default();
    let mut width = 0.0f64;
    for digit in '0'..='9' {
        let text = span(&digit.to_string(), font);
        let layout =
            tracedraw_text::fonts().layout(&tracedraw_core::document::text_outline::TextRequest {
                spans: &[text],
                frame: None,
                align: TextAlign::Left,
                para: &para,
                on_path: None,
            });
        width = width.max(layout.bounds.width());
    }
    let px = (width / MM_PER_PIXEL).round();
    if px.is_finite() && px >= 1.0 {
        px
    } else {
        7.0
    }
}

fn column_mm(width: Option<f64>, digit: f64) -> f64 {
    let px = match width {
        Some(w) => ((256.0 * w + (128.0 / digit).floor()) * digit / 256.0).floor(),
        None => 8.0 * digit + 5.0,
    };
    px.max(1.0) * MM_PER_PIXEL
}

pub(crate) fn table(view: Preview, center: Point) -> Table {
    let (height, width) = (view.heights_pt.len(), view.widths.len());
    let digit = digit_width(
        view.fonts
            .get(view.normal_font)
            .or_else(|| view.fonts.first()),
    );
    let mut table = Table::new(
        Rect::new(0.0, 0.0, 1.0, 1.0),
        height as u32,
        width as u32,
        Some(Stroke::hairline(Color::BLACK)),
    );
    table.padding = 0.0;
    table.col_widths = view.widths.iter().map(|w| column_mm(*w, digit)).collect();
    table.row_heights = view
        .heights_pt
        .iter()
        .map(|h| h.unwrap_or(15.0) * 25.4 / 72.0)
        .collect();
    table.refit();
    table.rect = table.rect + (center - table.rect.center());

    // Table::new starts with one cell per grid slot in row-major order.
    // Keep only the top-left cell of each non-overlapping merged region.
    let mut covered = vec![false; table.cells.len()];
    for [y, x, end, last] in view.merges {
        if end >= height || last >= width || y > end || x > last {
            continue;
        }
        if let Some(anchor) = table.cells.get_mut(y * width + x) {
            anchor.row_span = (end - y + 1) as u32;
            anchor.col_span = (last - x + 1) as u32;
        }
        for row in y..=end {
            let first = row * width + x + usize::from(row == y);
            if let Some(slots) = covered.get_mut(first..row * width + last + 1) {
                slots.fill(true);
            }
        }
    }
    table.cells.retain_mut(|cell| {
        let (r, c) = (cell.row as usize, cell.col as usize);
        if covered.get(r * width + c) == Some(&true) {
            return false;
        }
        let style = view
            .indices
            .get(r)
            .and_then(|row| row.get(c))
            .and_then(|i| view.styles.get(*i))
            .copied()
            .unwrap_or_default();
        // A merged cell may store its bottom and right strokes on the
        // outer grid slots, which are removed from the editable cell list.
        if let Some(edges) = style.edges {
            use tracedraw_core::{CellBorders, EdgeBorder};
            let end = r + cell.row_span.saturating_sub(1) as usize;
            let last = c + cell.col_span.saturating_sub(1) as usize;
            let edge = |side: usize, row: usize, col: usize| {
                let value = view.indices.get(row).and_then(|v| v.get(col))
                    .and_then(|i| view.styles.get(*i))
                    .and_then(|s| s.edges)
                    .and_then(|e| e.get(side).copied().flatten())
                    .or_else(|| edges.get(side).copied().flatten());
                match value {
                    Some((pt, [red, green, blue])) => EdgeBorder::Stroke(Box::new(
                        Stroke::new(Color::rgb8(red, green, blue), pt * 25.4 / 72.0))),
                    None => EdgeBorder::None,
                }
            };
            cell.borders = CellBorders {
                top: edge(0, r, c), right: edge(1, r, last),
                bottom: edge(2, end, c), left: edge(3, r, c),
            };
        }
        cell.fill = style.fill.map(solid);
        if let Some(text) = view
            .rows
            .get(r)
            .and_then(|row| row.get(c))
            .filter(|s| !s.is_empty())
        {
            cell.text = vec![span(
                text,
                view.fonts.get(style.font).or_else(|| view.fonts.first()),
            )];
            cell.align = style.horizontal.unwrap_or_else(|| {
                if view.numeric.contains(&(r, c)) { TextAlign::Right } else { TextAlign::Left }
            });
            cell.valign = style.vertical.unwrap_or(tracedraw_core::VerticalAlign::Bottom);
        }
        true
    });
    table
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_merged_heading_uses_the_anchor_font_and_original_grid() {
        let mut view = Preview::default();
        view.rows = vec![
            vec!["Heading".into(), String::new()],
            vec![String::new(), String::new()],
        ];
        view.widths = vec![Some(10.0), Some(20.0)];
        view.heights_pt = vec![Some(24.0), Some(12.0)];
        view.fonts.push(PreviewFont {
            family: Some("Arial".into()),
            size_pt: Some(13.0),
            bold: true,
            italic: true,
            color: Some([10, 20, 30]),
            ..Default::default()
        });
        view.styles.push(tracedraw_io::xlsx::PreviewStyle {
            font: 0,
            fill: Some([40, 50, 60]),
            edges: Some([None; 4]),
            horizontal: Some(TextAlign::Center),
            vertical: Some(tracedraw_core::VerticalAlign::Center),
        });
        view.styles.push(tracedraw_io::xlsx::PreviewStyle {
            edges: Some([None, Some((1.5, [40, 50, 60])), None, None]),
            ..Default::default()
        });
        view.indices = vec![vec![0, 1], vec![0, 0]];
        view.merges.push([0, 0, 0, 1]);
        let t = table(view, Point::new(50.0, 40.0));
        assert_eq!(t.cells.len(), 3);
        assert_eq!(t.cells[0].col_span, 2);
        assert!(matches!(t.cells[0].borders.right, tracedraw_core::EdgeBorder::Stroke(_)));
        assert_eq!(t.cells[0].borders.left, tracedraw_core::EdgeBorder::None);
        assert_eq!(t.cells[0].align, TextAlign::Center);
        assert_eq!(t.cells[0].valign, tracedraw_core::VerticalAlign::Center);
        assert_eq!(t.cells[0].fill, Some(solid([40, 50, 60])));
        let s = &t.cells[0].text[0];
        assert_eq!(s.font_family, "Arial");
        assert_eq!(s.size_pt, 13.0);
        assert!(s.bold && s.italic);
        assert_eq!(s.fill, Some(solid([10, 20, 30])));
        assert!((t.rect.height() - 12.7).abs() < 1e-8);
        assert!((t.col_widths[1] - 2.0 * t.col_widths[0]).abs() < 1e-8);
        assert!((column_mm(Some(9.140625), 7.0) - 64.0 * MM_PER_PIXEL).abs() < 1e-8);
    }
}

//! Bounded, internal worksheet pictures and cached chart previews.
use super::{parse_range_xml, part, Archive, CellRange, LAST_COLUMN, LAST_ROW};
use roxmltree::Node;
use std::{
    collections::HashMap,
    io::{Cursor, Read},
};

pub struct Drawing {
    pub row: usize,
    pub col: usize,
    pub offset: (f64, f64),
    pub end: Option<(usize, usize, f64, f64)>,
    pub size: Option<(f64, f64)>,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

impl Drawing {
    pub(super) fn last_cell(&self) -> (usize, usize) {
        self.end.map_or((self.row, self.col), |(y, x, dx, dy)| {
            (
                y.saturating_sub(usize::from(dy == 0.)).max(self.row),
                x.saturating_sub(usize::from(dx == 0.)).max(self.col),
            )
        })
    }
    pub(super) fn relative_to(&mut self, r: CellRange) -> bool {
        if !(r.top..=r.bottom).contains(&self.row) || !(r.left..=r.right).contains(&self.col) {
            return false;
        }
        self.row -= r.top;
        self.col -= r.left;
        if let Some((y, x, dx, dy)) = &mut self.end {
            if *y > r.bottom {
                *dy = 0.;
            }
            if *x > r.right {
                *dx = 0.;
            }
            *y = (*y).min(r.bottom + 1) - r.top;
            *x = (*x).min(r.right + 1) - r.left;
        }
        true
    }
}

fn target(base: &str, path: &str) -> Option<String> {
    if path.contains([':', '\\', '?', '#']) || path.starts_with("//") {
        return None;
    }
    let mut parts: Vec<_> = if path.starts_with('/') {
        Vec::new()
    } else {
        base.split('/').collect()
    };
    for segment in path.split('/') {
        match segment {
            "" | "." => (),
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    Some(parts.join("/"))
}

fn rels(zip: &mut Archive<'_>, path: &str) -> Option<HashMap<String, String>> {
    let (dir, name) = path.rsplit_once('/')?;
    let xml = part(zip, &format!("{dir}/_rels/{name}.rels")).ok()?;
    let doc = parse_range_xml(&xml, "drawing relationships").ok()?;
    Some(
        doc.root_element()
            .children()
            .filter(|n| {
                n.has_tag_name("Relationship")
                    && n.attribute("TargetMode").is_none_or(|m| m == "Internal")
            })
            .take(4096)
            .filter_map(|n| {
                Some((
                    n.attribute("Id")?.to_owned(),
                    target(dir, n.attribute("Target")?)?,
                ))
            })
            .collect(),
    )
}

fn attr<'a>(n: Node<'a, '_>, key: &str) -> Option<&'a str> {
    n.attributes().find(|a| a.name() == key).map(|a| a.value())
}

fn mm(s: &str) -> Option<f64> {
    let v = s.parse::<u64>().ok()? as f64 / 36000.;
    (v <= 5000.).then_some(v)
}
fn marker(n: Node) -> Option<(usize, usize, f64, f64)> {
    let field = |tag: &str| {
        n.children()
            .find(|c| c.has_tag_name(tag))
            .and_then(|c| c.text())
    };
    let y = field("row")?.parse::<usize>().ok()?;
    let x = field("col")?.parse::<usize>().ok()?;
    if y >= LAST_ROW || x >= LAST_COLUMN {
        return None;
    }
    Some((
        y,
        x,
        mm(field("colOff").unwrap_or("0"))?,
        mm(field("rowOff").unwrap_or("0"))?,
    ))
}

pub(super) fn load(
    zip: &mut Archive<'_>,
    sheet: &str,
    xml: &str,
    range: Option<CellRange>,
    theme: Option<&str>,
    mac_epoch: bool,
) -> Option<Vec<Drawing>> {
    if !xml.contains("drawing") {
        return None;
    }
    let doc = parse_range_xml(xml, "worksheet").ok()?;
    let id = attr(
        doc.root_element()
            .children()
            .find(|n| n.has_tag_name("drawing"))?,
        "id",
    )?;
    let path = rels(zip, sheet)?.remove(id)?;
    let refs = rels(zip, &path)?;
    let xml = part(zip, &path).ok()?;
    let drawing = parse_range_xml(&xml, "drawing").ok()?;
    let theme = super::chart::Theme::new(theme);
    let mut budget = 24 * 1024 * 1024usize;
    let mut pixels = 16_000_000u64;
    Some(
        drawing
            .root_element()
            .children()
            .filter(|n| n.has_tag_name("twoCellAnchor") || n.has_tag_name("oneCellAnchor"))
            .take(48)
            .filter_map(|a| {
                let (row, col, x, y) = marker(a.children().find(|n| n.has_tag_name("from"))?)?;
                if range.is_some_and(|r| {
                    !(r.top..=r.bottom).contains(&row) || !(r.left..=r.right).contains(&col)
                }) {
                    return None;
                }
                let end = a.children().find(|n| n.has_tag_name("to")).and_then(marker);
                if end.is_some_and(|(r, c, _, _)| r < row || c < col) {
                    return None;
                }
                let size = if end.is_none() {
                    let ext = a.children().find(|n| n.has_tag_name("ext"))?;
                    Some((mm(ext.attribute("cx")?)?, mm(ext.attribute("cy")?)?))
                } else {
                    None
                };
                // Prefer a supplied raster fallback for exact appearance, including maps.
                let candidates = a
                    .descendants()
                    .filter(|n| n.has_tag_name("blip") || n.has_tag_name("chart"));
                candidates
                    .clone()
                    .filter(|n| {
                        n.has_tag_name("blip") && n.ancestors().any(|a| a.has_tag_name("Fallback"))
                    })
                    .chain(candidates.filter(|n| {
                        n.has_tag_name("chart")
                            || !n.ancestors().any(|a| a.has_tag_name("Fallback"))
                    }))
                    .take(4)
                    .find_map(|node| {
                        let is_chart = node.has_tag_name("chart");
                        let path = refs.get(attr(node, if is_chart { "id" } else { "embed" })?)?;
                        let entry = zip.by_name(path).ok()?;
                        let len = usize::try_from(entry.size()).ok()?;
                        budget = budget.checked_sub(len)?;
                        let mut bytes = Vec::new();
                        entry.take(len as u64 + 1).read_to_end(&mut bytes).ok()?;
                        if bytes.len() != len {
                            return None;
                        }
                        let (width, height, png) = if is_chart {
                            pixels = pixels.checked_sub(640 * 360)?;
                            let palette = rels(zip, path).and_then(|refs| {
                                let name = refs.values().find(|p| {
                                    p.rsplit('/').next().is_some_and(|f| {
                                        f.starts_with("colors") && f.ends_with(".xml")
                                    })
                                })?;
                                let mut raw = String::new();
                                zip.by_name(name)
                                    .ok()?
                                    .take(131072)
                                    .read_to_string(&mut raw)
                                    .ok()?;
                                theme.with_palette(&raw)
                            });
                            (
                                640,
                                360,
                                super::chart::render(
                                    &super::decode_xml_bytes(&bytes),
                                    palette.as_ref().unwrap_or(&theme),
                                    mac_epoch,
                                )?,
                            )
                        } else {
                            let fmt = image::guess_format(&bytes).ok()?;
                            if !matches!(fmt, image::ImageFormat::Png | image::ImageFormat::Jpeg) {
                                return None;
                            }
                            let (w, h) = image::ImageReader::with_format(Cursor::new(&bytes), fmt)
                                .into_dimensions()
                                .ok()?;
                            pixels = pixels.checked_sub(u64::from(w) * u64::from(h))?;
                            if w > 8192 || h > 8192 {
                                return None;
                            }
                            let img = image::load_from_memory_with_format(&bytes, fmt).ok()?;
                            if fmt == image::ImageFormat::Png {
                                return Some(Drawing {
                                    row,
                                    col,
                                    offset: (x, y),
                                    end,
                                    size,
                                    width: w,
                                    height: h,
                                    png: bytes,
                                });
                            }
                            let mut png = Cursor::new(Vec::new());
                            img.write_to(&mut png, image::ImageFormat::Png).ok()?;
                            (w, h, png.into_inner())
                        };
                        Some(Drawing {
                            row,
                            col,
                            offset: (x, y),
                            end,
                            size,
                            width,
                            height,
                            png,
                        })
                    })
            })
            .collect(),
    )
}

#[cfg(test)]
fn chart(xml: &str) -> Option<Vec<u8>> {
    super::chart::render(xml, &super::chart::Theme::new(None), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[test]
    fn worksheet_assets_follow_the_selected_range() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let mut add = |name: &str, data: &[u8]| {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(data).unwrap();
        };
        add("xl/workbook.xml",br#"<workbook xmlns:r="urn:r"><sheets><sheet name="Test" r:id="s"/></sheets></workbook>"#);
        add("xl/_rels/workbook.xml.rels",br#"<Relationships><Relationship Id="s" Type="worksheet" Target="worksheets/s.xml"/></Relationships>"#);
        add(
            "xl/worksheets/s.xml",
            br#"<worksheet xmlns:r="urn:r"><sheetData/><drawing r:id="d"/></worksheet>"#,
        );
        add(
            "xl/worksheets/_rels/s.xml.rels",
            br#"<Relationships><Relationship Id="d" Target="../drawings/d.xml"/></Relationships>"#,
        );
        add("xl/drawings/_rels/d.xml.rels",br#"<Relationships><Relationship Id="p" Target="../media/p.png"/><Relationship Id="c" Target="../charts/c.xml"/><Relationship Id="bad" TargetMode="External" Target="../media/p.png"/></Relationships>"#);
        add("xl/drawings/d.xml",br#"<wsDr xmlns:r="urn:r">
        <oneCellAnchor><from><col>1</col><row>2</row></from><ext cx="72000" cy="36000"/><pic><blip r:embed="p"/></pic></oneCellAnchor>
        <oneCellAnchor><from><col>1</col><row>2</row></from><ext cx="72000" cy="36000"/><blip r:embed="bad"/></oneCellAnchor>
        <twoCellAnchor><from><col>2</col><row>2</row></from><to><col>4</col><row>5</row></to><chart r:id="c"/></twoCellAnchor></wsDr>"#);
        add(
            "xl/media/p.png",
            &tiny_skia::Pixmap::new(2, 1).unwrap().encode_png().unwrap(),
        );
        add("xl/charts/c.xml",br#"<barChart><ser><val><numRef><numCache><pt idx="0"><v>-3</v></pt><pt idx="1"><v>2</v></pt></numCache></numRef></val></ser></barChart>"#);
        let bytes = zip.finish().unwrap().into_inner();
        let view = crate::xlsx::preview(&bytes).unwrap();
        assert_eq!(view.drawings.len(), 2);
        assert_eq!(view.drawings[0].size, Some((2., 1.)));
        assert_eq!(view.drawings[1].last_cell(), (2, 2));
        assert_eq!(view.rows.len(), 3);
        assert_eq!(
            crate::xlsx::preview_selection(&bytes, None, "B3:B3")
                .unwrap()
                .drawings
                .len(),
            1
        );
    }

    #[test]
    fn chart_with_picture_fallback_uses_the_saved_appearance() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let png = tiny_skia::Pixmap::new(4, 3).unwrap().encode_png().unwrap();
        let mut add = |name: &str, bytes: &[u8]| {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(bytes).unwrap();
        };
        add(
            "xl/worksheets/_rels/s.xml.rels",
            br#"<Relationships><Relationship Id="d" Target="../drawings/d.xml"/></Relationships>"#,
        );
        add("xl/drawings/_rels/d.xml.rels",br#"<Relationships><Relationship Id="c" Target="../charts/chart.xml"/><Relationship Id="pic" Target="../media/pic.png"/></Relationships>"#);
        add("xl/drawings/d.xml",br#"<wsDr xmlns:r="urn:r"><oneCellAnchor><from><col>0</col><row>0</row></from><ext cx="360000" cy="270000"/><AlternateContent><Choice><chart r:id="c"/></Choice><Fallback><pic><blip r:embed="pic"/></pic></Fallback></AlternateContent></oneCellAnchor></wsDr>"#);
        add("xl/media/pic.png", &png);
        add(
            "xl/charts/chart.xml",
            br#"<pieChart><ser><val><pt idx="0"><v>12</v></pt></val></ser></pieChart>"#,
        );
        let bytes = writer.finish().unwrap().into_inner();
        let mut zip = crate::xlsx::open_archive(&bytes).unwrap();
        let items = load(
            &mut zip,
            "xl/worksheets/s.xml",
            r#"<worksheet xmlns:r="urn:r"><drawing r:id="d"/></worksheet>"#,
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].png, png);
    }

    #[test]
    fn malformed_drawing_data_is_skipped() {
        assert!(target("xl/drawings", "../../../media.png").is_none());
        assert!(target("xl", "https://example.invalid").is_none());
        assert!(chart("<lineChart>").is_none());
        assert!(chart(
            r#"<lineChart><ser><val><pt idx="0"><v>NaN</v></pt></val></ser></lineChart>"#
        )
        .is_none());
        assert!(chart(r#"<lineChart><ser><val><pt idx="0"><v>1</v></pt><pt idx="1"><v>2</v></pt></val></ser></lineChart>"#).is_some());
    }
}

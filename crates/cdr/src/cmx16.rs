//! Exchange files with 16-bit coordinates, as early Windows versions
//! wrote them under the `.cdr` name (#7025): a RIFF form `CDRX` whose
//! `cont` chunk names a "Corel Binary Meta File" with coordinate size `2`.
//!
//! The drawing sits in a `pack` chunk: the unpacked size (u32), `CPng`,
//! two u16 (1 and 4) and a zlib stream holding the chunks of the form
//! (`page`, the tables, the `LIST` index). Unlike the 32-bit form read by
//! [`crate::cmx`], tables and instructions carry no field tags: the
//! values follow one another. An instruction is a u16 size (its whole
//! length, even), a negative i16 code, then its values. Coordinates are
//! i16 in the unit of `cont` (the f64 at byte 64 in inches when the u16
//! at byte 62 is 64: 0.001 inch in every file seen), with the origin at
//! the page's centre and y up. `docs/cmx-format.md` lists each fact and
//! the sample files that show it.

use crate::parse::{build_path, ParseReport};
use crate::{Error, Result};
use std::io::Read;
use tracedraw_core::{
    document::{Layer, Page, Shape, ShapeKind},
    geometry::{Affine, Point, Size},
    Color, Document, Fill, LineCap, LineJoin, Stroke,
};

const BEGIN_PAGE: i16 = -9;
const END_PAGE: i16 = -10;
const BEGIN_LAYER: i16 = -11;
const END_LAYER: i16 = -12;
const BEGIN_GROUP: i16 = -13;
const END_GROUP: i16 = -14;
const POLY_CURVE: i16 = -67;

/// Unpacked drawings larger than this are refused.
const MAX_UNPACKED: usize = 256 << 20;

/// Whether `bytes` is such a file: RIFF form `CDRX` with a `cont` chunk
/// first that names a Corel Binary Meta File of 16-bit coordinates.
pub fn is_cmx16(bytes: &[u8]) -> bool {
    bytes.get(0..4) == Some(b"RIFF".as_slice())
        && bytes.get(8..12) == Some(b"CDRX".as_slice())
        && bytes.get(12..16) == Some(b"cont".as_slice())
        && bytes
            .get(20..44)
            .is_some_and(|h| h == b"{Corel Binary Meta File}")
        && bytes.get(20 + 52) == Some(&b'2')
}

struct Cur<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Cur<'a> {
    fn at(b: &'a [u8], pos: usize) -> Self {
        Cur { b, pos }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|s| s[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|s| u16::from_le_bytes([s[0], s[1]]))
    }
    fn i16(&mut self) -> Option<i16> {
        self.take(2).map(|s| i16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
}

/// The chunks of a RIFF chunk list from `pos` to `end`, those of `LIST`
/// chunks in place.
fn chunks<'a>(b: &'a [u8], mut pos: usize, end: usize, out: &mut Vec<([u8; 4], &'a [u8])>) {
    let end = end.min(b.len());
    while pos.saturating_add(8) <= end {
        let Some(tag) = b.get(pos..pos + 4).and_then(|t| <[u8; 4]>::try_from(t).ok()) else {
            break;
        };
        let Some(size) = Cur::at(b, pos + 4).u32().map(|s| s as usize) else {
            break;
        };
        let data_end = (pos + 8).saturating_add(size).min(end);
        if &tag == b"LIST" {
            chunks(b, pos + 12, data_end, out);
        } else if let Some(data) = b.get(pos + 8..data_end) {
            out.push((tag, data));
        }
        pos = data_end.saturating_add(size & 1);
    }
}

/// A `pack` chunk's drawing chunks, unpacked.
fn unpack(pack: &[u8]) -> Result<Vec<u8>> {
    let mut c = Cur::at(pack, 0);
    let size = c.u32().ok_or(Error::NotCmx)? as usize;
    if c.take(4) != Some(b"CPng".as_slice()) {
        return Err(Error::UnsupportedContainer(
            "the drawing is packed in a way not read yet".into(),
        ));
    }
    c.take(4).ok_or(Error::NotCmx)?;
    if size > MAX_UNPACKED {
        return Err(Error::UnsupportedContainer(format!(
            "the packed drawing declares {size} bytes, more than is read"
        )));
    }
    let mut out = Vec::with_capacity(size);
    flate2::read::ZlibDecoder::new(&pack[c.pos..])
        .take(size as u64)
        .read_to_end(&mut out)
        .map_err(|e| Error::UnsupportedContainer(format!("the packed drawing: {e}")))?;
    Ok(out)
}

/// An outline table entry: line type, screen, colour, arrowheads, pen
/// and dash pattern (1-based, u16 each).
type Outline = [u16; 6];

struct Ctx {
    unit_mm: f64,
    colors: Vec<Option<Color>>,
    /// Width in millimetres and aspect in percent.
    pens: Vec<(f64, u16)>,
    /// Flags (1 no outline, 2 solid, 4 dashed, 8 behind the fill, 16
    /// scaled with the object) and caps (low 4 bits) and join.
    line_types: Vec<(u8, u8)>,
    dashes: Vec<Vec<f64>>,
    outlines: Vec<Outline>,
    report: ParseReport,
    noted: std::collections::BTreeSet<String>,
}

/// Read such a file into a document. The report lists what was skipped.
pub fn open_bytes(bytes: &[u8], title: &str) -> Result<(Document, ParseReport)> {
    if !is_cmx16(bytes) {
        return Err(Error::NotCmx);
    }
    let end = Cur::at(bytes, 4)
        .u32()
        .map_or(bytes.len(), |n| (n as usize).saturating_add(8));
    let mut top = Vec::new();
    chunks(bytes, 12, end, &mut top);
    let cont = top
        .iter()
        .find(|(t, _)| t == b"cont")
        .map(|(_, d)| *d)
        .ok_or(Error::NotCmx)?;
    let pack = top
        .iter()
        .find(|(t, _)| t == b"pack")
        .map(|(_, d)| *d)
        .ok_or_else(|| Error::UnsupportedContainer("no packed drawing found".into()))?;
    let unpacked = unpack(pack)?;
    let mut inner = Vec::new();
    chunks(&unpacked, 0, unpacked.len(), &mut inner);

    // The unit: u16 64 at byte 62 names inches, 35 metres; the f64 at 64
    // is the size of one coordinate step in that unit.
    let factor = f64::from_le_bytes(
        cont.get(64..72)
            .and_then(|s| s.try_into().ok())
            .unwrap_or([0; 8]),
    );
    let unit_mm = match Cur::at(cont, 62).u16() {
        Some(64) => factor * 25.4,
        _ => factor * 1000.0,
    };
    let unit_mm = if unit_mm.is_finite() && unit_mm > 1e-9 && unit_mm < 1e3 {
        unit_mm
    } else {
        0.0254
    };
    let mut ctx = Ctx {
        unit_mm,
        colors: Vec::new(),
        pens: Vec::new(),
        line_types: Vec::new(),
        dashes: Vec::new(),
        outlines: Vec::new(),
        report: ParseReport::default(),
        noted: Default::default(),
    };
    for (tag, d) in &inner {
        match tag {
            b"rclr" => ctx.colors = colors(d),
            b"rpen" => ctx.pens = pens(d, unit_mm),
            b"rott" => ctx.line_types = line_types(d),
            b"rdot" => ctx.dashes = dashes(d),
            b"rotl" => ctx.outlines = outlines(d),
            _ => {}
        }
    }
    let mut doc = Document::new(title, Size::new(210.0, 297.0));
    doc.pages.clear();
    for (_, d) in inner.iter().filter(|(t, _)| t == b"page") {
        ctx.read_page(d, &mut doc);
    }
    if doc.pages.is_empty() {
        ctx.report.warn("no pages found");
        let page_id = doc.ids_mut().page();
        let layer_id = doc.ids_mut().layer();
        doc.pages.push(Page {
            id: page_id,
            name: "Page 1".into(),
            size: Size::new(210.0, 297.0),
            layers: vec![Layer::new(layer_id, "Layer 1")],
            guides: Vec::new(),
            background: None,
        });
    }
    ctx.report.pages = doc.pages.len();
    ctx.report.layers = doc.pages.iter().map(|p| p.layers.len()).sum();
    ctx.report.shapes = doc
        .pages
        .iter()
        .flat_map(|p| &p.layers)
        .map(|l| l.shapes.len())
        .sum();
    Ok((doc, ctx.report))
}

/// `rclr`: a u16 count, then each colour as a u8 model, a u8 palette and
/// the values: model 2 CMYK in percent (4 bytes), 3 CMYK 0..255 (4), 5
/// red, green and blue (3), 4 grey (1).
fn colors(d: &[u8]) -> Vec<Option<Color>> {
    let mut c = Cur::at(d, 0);
    let n = c.u16().unwrap_or(0);
    let mut out = Vec::new();
    for _ in 0..n {
        let (Some(model), Some(_palette)) = (c.u8(), c.u8()) else {
            break;
        };
        let color = match model {
            2 => c
                .take(4)
                .map(|v| Color::cmyk_pct(v[0] as f32, v[1] as f32, v[2] as f32, v[3] as f32)),
            3 => c.take(4).map(|v| Color::cmyk8(v[0], v[1], v[2], v[3])),
            5 => c.take(3).map(|v| Color::rgb8(v[0], v[1], v[2])),
            4 => c.u8().map(|g| Color::rgb8(g, g, g)),
            // The size of an unknown model's values is not known: the
            // rest of the table cannot be read.
            _ => break,
        };
        match color {
            Some(color) => out.push(Some(color)),
            None => break,
        }
    }
    out
}

/// `rpen`: a u16 count, then each pen as width (u16), aspect in percent
/// (u16), angle (i16) and 4 bytes.
fn pens(d: &[u8], unit_mm: f64) -> Vec<(f64, u16)> {
    let mut c = Cur::at(d, 0);
    let n = c.u16().unwrap_or(0);
    let mut out = Vec::new();
    for _ in 0..n {
        let (Some(w), Some(aspect), Some(_angle), Some(_)) = (c.u16(), c.u16(), c.i16(), c.take(4))
        else {
            break;
        };
        out.push((f64::from(w) * unit_mm, aspect));
    }
    out
}

/// `rott`: a u16 count, then each line type as flags (u8) and caps and
/// join (u8).
fn line_types(d: &[u8]) -> Vec<(u8, u8)> {
    let mut c = Cur::at(d, 0);
    let n = c.u16().unwrap_or(0);
    (0..n).map_while(|_| Some((c.u8()?, c.u8()?))).collect()
}

/// `rdot`: a u16 count, then each pattern as a u16 count and the lengths
/// (u16, in outline widths).
fn dashes(d: &[u8]) -> Vec<Vec<f64>> {
    let mut c = Cur::at(d, 0);
    let n = c.u16().unwrap_or(0);
    (0..n)
        .map_while(|_| {
            let k = c.u16()?;
            (0..k).map(|_| c.u16().map(f64::from)).collect()
        })
        .collect()
}

/// `rotl`: a u16 count, then six u16 per outline.
fn outlines(d: &[u8]) -> Vec<Outline> {
    let mut c = Cur::at(d, 0);
    let n = c.u16().unwrap_or(0);
    (0..n)
        .map_while(|_| {
            Some([
                c.u16()?,
                c.u16()?,
                c.u16()?,
                c.u16()?,
                c.u16()?,
                c.u16()?,
            ])
        })
        .collect()
}

fn nth<T: Clone>(v: &[T], index: u16) -> Option<T> {
    v.get(usize::from(index).checked_sub(1)?).cloned()
}

/// The page being read: its layers, then the open layer's name with its
/// shapes and one list per open group.
struct PageBuild {
    layers: Vec<Layer>,
    open: Option<(String, Vec<Vec<Shape>>)>,
}

impl PageBuild {
    fn lists(&mut self) -> &mut Vec<Vec<Shape>> {
        let n = self.layers.len();
        let open = self
            .open
            .get_or_insert_with(|| (format!("Layer {}", n + 1), vec![Vec::new()]));
        if open.1.is_empty() {
            open.1.push(Vec::new());
        }
        &mut open.1
    }

    fn push(&mut self, shape: Shape) {
        if let Some(top) = self.lists().last_mut() {
            top.push(shape);
        }
    }

    fn end_layer(&mut self, doc: &mut Document) {
        let Some((name, mut lists)) = self.open.take() else {
            return;
        };
        while lists.len() > 1 {
            let children = lists.pop().unwrap_or_default();
            if let Some(group) = group_of(children, doc) {
                if let Some(top) = lists.last_mut() {
                    top.push(group);
                }
            }
        }
        let mut layer = Layer::new(doc.ids_mut().layer(), name);
        layer.shapes = lists.pop().unwrap_or_default().into();
        self.layers.push(layer);
    }
}

fn group_of(mut children: Vec<Shape>, doc: &mut Document) -> Option<Shape> {
    match children.len() {
        0 => None,
        1 => children.pop(),
        _ => {
            let mut g = Shape::new(doc.ids_mut().shape(), ShapeKind::Group { children });
            g.fill = Fill::None;
            g.stroke = None;
            Some(g)
        }
    }
}

impl Ctx {
    fn note(&mut self, msg: String) {
        if self.noted.insert(msg.clone()) {
            self.report.warn(msg);
        }
    }

    fn read_page(&mut self, d: &[u8], doc: &mut Document) {
        // The page's size is not in the file (as other readers of these
        // files do, A4 is assumed); the drawing is centred on it.
        let size = Size::new(210.0, 297.0);
        let mut page = PageBuild {
            layers: Vec::new(),
            open: None,
        };
        let mut pos = 0usize;
        while pos.saturating_add(4) <= d.len() {
            let mut c = Cur::at(d, pos);
            let (Some(len), Some(code)) = (c.u16(), c.i16()) else {
                break;
            };
            let len = usize::from(len);
            if len < 4 {
                self.report.warn(format!(
                    "instruction of {len} bytes at {pos}; rest of the page skipped"
                ));
                break;
            }
            let body = d.get(pos + 4..(pos + len).min(d.len())).unwrap_or(&[]);
            match code {
                BEGIN_PAGE | END_PAGE => {}
                BEGIN_LAYER => {
                    page.end_layer(doc);
                    let name = layer_name(body)
                        .unwrap_or_else(|| format!("Layer {}", page.layers.len() + 1));
                    page.open = Some((name, vec![Vec::new()]));
                }
                END_LAYER => page.end_layer(doc),
                BEGIN_GROUP => page.lists().push(Vec::new()),
                END_GROUP => {
                    let lists = page.lists();
                    if lists.len() > 1 {
                        let children = lists.pop().unwrap_or_default();
                        if let Some(group) = group_of(children, doc) {
                            page.push(group);
                        }
                    }
                }
                POLY_CURVE => match self.curve(body, size, doc) {
                    Some(shape) => page.push(shape),
                    None => self.report.skipped_objects += 1,
                },
                other => {
                    self.report.skipped_objects += 1;
                    self.note(format!("instruction {other} is not read yet"));
                }
            }
            pos += len;
        }
        page.end_layer(doc);
        if page.layers.is_empty() {
            page.layers.push(Layer::new(doc.ids_mut().layer(), "Layer 1"));
        }
        let id = doc.ids_mut().page();
        let name = format!("Page {}", doc.pages.len() + 1);
        doc.pages.push(Page {
            id,
            name,
            size,
            layers: page.layers,
            guides: Vec::new(),
            background: None,
        });
    }

    /// A curve: the rendering attributes (a u8 mask: 1 a fill follows as
    /// its type, u16, and for type 1 the colour and screen, u16 each; 2 an
    /// outline, u16), a u16 count, the points (i16 x, y), one node byte
    /// each and the bounding box (four i16).
    fn curve(&mut self, body: &[u8], page: Size, doc: &mut Document) -> Option<Shape> {
        let mut c = Cur::at(body, 0);
        let mask = c.u8()?;
        let mut fill = Fill::None;
        if mask & 1 != 0 {
            match c.u16()? {
                0 => {}
                1 => {
                    let color = c.u16()?;
                    let _screen = c.u16()?;
                    fill = nth(&self.colors, color)
                        .flatten()
                        .map_or(Fill::None, Fill::Solid);
                }
                other => {
                    // How long the other fills' values are is not known.
                    self.note(format!("fill type {other} is not read yet"));
                    return None;
                }
            }
        }
        let stroke = if mask & 2 != 0 {
            let i = c.u16()?;
            self.stroke(i)
        } else {
            None
        };
        if mask & !3 != 0 {
            self.note("lenses and other effects are not read yet".into());
            return None;
        }
        let n = usize::from(c.u16()?);
        if n == 0 || n.saturating_mul(5) > body.len().saturating_sub(c.pos) {
            return None;
        }
        let u = self.unit_mm;
        let mut pts = Vec::with_capacity(n);
        for _ in 0..n {
            pts.push(Point::new(
                f64::from(c.i16()?) * u,
                f64::from(c.i16()?) * u,
            ));
        }
        let types = c.take(n)?;
        let (path, closed) = build_path(&pts, types);
        let mut shape = Shape::new(doc.ids_mut().shape(), ShapeKind::Path { path, closed });
        shape.transform = Affine::translate((page.width / 2.0, page.height / 2.0));
        shape.fill = fill;
        shape.stroke = stroke;
        Some(shape)
    }

    fn stroke(&mut self, index: u16) -> Option<Stroke> {
        let [line, _screen, color, _arrows, pen, dash] = nth(&self.outlines, index)?;
        let (flags, caps_join) = nth(&self.line_types, line).unwrap_or((2, 0));
        if flags & 1 != 0 {
            return None;
        }
        let (width, aspect) = nth(&self.pens, pen).unwrap_or((0.0, 100));
        let width = if width > 0.0 && width.is_finite() {
            width.min(1000.0)
        } else {
            Stroke::HAIRLINE
        };
        let dash = if flags & 4 != 0 {
            nth(&self.dashes, dash).unwrap_or_default()
        } else {
            Vec::new()
        };
        Some(Stroke {
            color: nth(&self.colors, color).flatten().unwrap_or(Color::BLACK),
            width,
            cap: match caps_join & 0x0f {
                1 => LineCap::Round,
                2 => LineCap::Square,
                _ => LineCap::Butt,
            },
            join: match caps_join >> 4 {
                1 => LineJoin::Round,
                2 => LineJoin::Bevel,
                _ => LineJoin::Miter,
            },
            dash,
            scale_with_object: flags & 16 != 0,
            behind_fill: flags & 8 != 0,
            stretch: (f64::from(aspect) / 100.0).clamp(0.01, 1.0),
            ..Stroke::default()
        })
    }
}

/// A layer's name: after the page number and layer number (u16 each),
/// flags and object count (u32 each), a u16 length and 8-bit letters.
fn layer_name(body: &[u8]) -> Option<String> {
    let mut c = Cur::at(body, 12);
    let n = usize::from(c.u16()?);
    let raw = c.take(n.min(255))?;
    let raw = raw.split(|b| *b == 0).next().unwrap_or(raw);
    let name: String = raw.iter().map(|&b| char::from(b)).collect();
    let name = name.trim().to_string();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn u16s(v: &[u16]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    fn chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = tag.to_vec();
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
        if data.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn instruction(code: i16, body: &[u8]) -> Vec<u8> {
        let mut len = 4 + body.len();
        len += len & 1;
        let mut out = (len as u16).to_le_bytes().to_vec();
        out.extend(code.to_le_bytes());
        out.extend(body);
        out.resize(len, 0);
        out
    }

    /// A file laid out as the samples are: a red square, 1 inch a side,
    /// with a black outline 0.003 inch wide, centred on the page, and a
    /// blue triangle in a group with it.
    fn sample() -> Vec<u8> {
        let mut page = instruction(BEGIN_PAGE, &[0; 28]);
        let mut layer = u16s(&[1, 1]);
        layer.extend([0; 8]);
        layer.extend(u16s(&[7]));
        layer.extend(b"Layer 1");
        page.extend(instruction(BEGIN_LAYER, &layer));
        page.extend(instruction(BEGIN_GROUP, &[0; 18]));
        let mut square = vec![3u8];
        square.extend(u16s(&[1, 1, 1, 1, 5]));
        for (x, y) in [(-500i16, 500i16), (500, 500), (500, -500), (-500, -500), (-500, 500)] {
            square.extend(x.to_le_bytes());
            square.extend(y.to_le_bytes());
        }
        square.extend([0x0c, 0x44, 0x44, 0x44, 0x48]);
        square.extend([0; 8]);
        page.extend(instruction(POLY_CURVE, &square));
        let mut tri = vec![1u8];
        tri.extend(u16s(&[1, 2, 1, 4]));
        for (x, y) in [(0i16, 0i16), (100, 0), (0, 100), (0, 0)] {
            tri.extend(x.to_le_bytes());
            tri.extend(y.to_le_bytes());
        }
        tri.extend([0x0c, 0x44, 0x44, 0x48]);
        tri.extend([0; 8]);
        page.extend(instruction(POLY_CURVE, &tri));
        page.extend(instruction(END_GROUP, &[]));
        page.extend(instruction(END_LAYER, &[]));
        page.extend(instruction(END_PAGE, &[]));

        let mut inner = chunk(b"page", &page);
        // Red, then blue (RGB), then black as CMYK in percent.
        inner.extend(chunk(
            b"rclr",
            &[3, 0, 5, 5, 255, 0, 0, 5, 5, 0, 0, 255, 2, 5, 0, 0, 0, 100],
        ));
        inner.extend(chunk(b"rotl", &u16s(&[1, 1, 1, 3, 1, 1, 1])));
        inner.extend(chunk(b"rott", &[1, 0, 2, 0]));
        inner.extend(chunk(b"rpen", &[1, 0, 3, 0, 100, 0, 0, 0, 0, 0, 1, 0]));
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&inner).unwrap();
        let mut pack = (inner.len() as u32).to_le_bytes().to_vec();
        pack.extend(b"CPng");
        pack.extend(u16s(&[1, 4]));
        pack.extend(z.finish().unwrap());

        let mut cont = b"{Corel Binary Meta File}".to_vec();
        cont.resize(32, 0);
        cont.extend(b"Windows 3.1");
        cont.resize(48, 0);
        cont.extend(b"2\0\0\0");
        cont.extend(b"2\01\0\0\00\0\0\0");
        cont.extend(u16s(&[64]));
        cont.extend(0.001f64.to_le_bytes());
        cont.resize(180, 0);
        let mut form = b"CDRX".to_vec();
        form.extend(chunk(b"cont", &cont));
        form.extend(chunk(b"pack", &pack));
        let mut file = b"RIFF".to_vec();
        file.extend((form.len() as u32).to_le_bytes());
        file.extend(form);
        file
    }

    #[test]
    fn a_packed_file_of_16_bit_coordinates_opens_with_its_curves() {
        let bytes = sample();
        assert!(is_cmx16(&bytes));
        let (doc, report) = crate::open_bytes(&bytes, "t").unwrap();
        assert_eq!(report.shapes, 1, "{report:?}");
        let layer = &doc.pages[0].layers[0];
        assert_eq!(layer.name, "Layer 1");
        let ShapeKind::Group { children } = &layer.shapes[0].kind else {
            panic!("{:?}", layer.shapes[0].kind)
        };
        assert_eq!(children.len(), 2);
        let square = &children[0];
        assert_eq!(square.fill, Fill::Solid(Color::rgb8(255, 0, 0)));
        let stroke = square.stroke.as_ref().unwrap();
        assert!((stroke.width - 0.0762).abs() < 1e-9, "{}", stroke.width);
        assert_eq!(stroke.color, Color::cmyk_pct(0.0, 0.0, 0.0, 100.0));
        // One inch a side, centred on the A4 page.
        let b = square.bounds();
        assert!((b.width() - 25.4).abs() < 0.1, "{b:?}");
        assert!((b.center().x - 105.0).abs() < 1e-6 && (b.center().y - 148.5).abs() < 1e-6);
        assert_eq!(children[1].fill, Fill::Solid(Color::rgb8(0, 0, 255)));
        assert!(children[1].stroke.is_none());
    }

    #[test]
    fn a_damaged_pack_is_refused_not_read_as_an_empty_page() {
        let mut bytes = sample();
        let at = bytes.windows(4).position(|w| w == b"CPng").unwrap();
        bytes[at + 8] ^= 0xff;
        assert!(crate::open_bytes(&bytes, "t").is_err());
    }
}

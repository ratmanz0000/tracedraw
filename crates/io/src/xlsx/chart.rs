//! Static worksheet chart previews. Only cached data is read.
mod geo;
mod volume;
use super::{
    display::DisplayCodes,
    parse_range_xml,
    preview::{rgb, tint},
};
use roxmltree::Node;
use std::{collections::BTreeMap, f32::consts::TAU};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};
use tracedraw_core::{
    geometry::{PathEl, Point},
    TextSpan,
};

type Color = [u8; 3];
type Pos = (f32, f32);
const INK: Color = [64, 64, 64];
const GRID: Color = [217, 217, 217];

fn child<'a, 'b>(n: Node<'a, 'b>, tag: &str) -> Option<Node<'a, 'b>> {
    n.children().find(|c| c.has_tag_name(tag))
}
fn val<'a>(n: Node<'a, '_>, tag: &str) -> Option<&'a str> {
    child(n, tag)?.attribute("val")
}
fn yes(n: Node, key: &str) -> bool {
    matches!(val(n, key), Some("1" | "true"))
}
fn number(s: &str) -> Option<f64> {
    s.parse::<f64>()
        .ok()
        .filter(|x| x.is_finite() && x.abs() <= 1e100)
}
fn text(n: Node) -> String {
    n.descendants()
        .filter(|e| e.has_tag_name("t") || e.has_tag_name("v"))
        .filter_map(|e| e.text())
        .flat_map(str::chars)
        .take(100)
        .collect()
}

#[derive(Clone)]
pub(super) struct Theme {
    palette: Vec<Color>,
    colors: BTreeMap<String, Color>,
    family: String,
}
impl Theme {
    pub(super) fn new(xml: Option<&str>) -> Self {
        let mut colors = BTreeMap::new();
        let mut family = "Calibri".to_owned();
        if let Some(doc) = xml.and_then(|x| parse_range_xml(x, "chart theme").ok()) {
            if let Some(s) = doc.descendants().find(|e| e.has_tag_name("clrScheme")) {
                for n in s.children().filter(Node::is_element).take(16) {
                    if let Some(c) = n
                        .first_element_child()
                        .and_then(|c| c.attribute("lastClr").or_else(|| c.attribute("val")))
                        .and_then(rgb)
                    {
                        colors.insert(n.tag_name().name().into(), c);
                    }
                }
            }
            if let Some(f) = doc
                .descendants()
                .find(|e| e.has_tag_name("minorFont"))
                .and_then(|n| child(n, "latin"))
                .and_then(|n| n.attribute("typeface"))
                .filter(|f| !f.is_empty() && f.len() < 128)
            {
                family = f.into();
            }
        }
        Self {
            colors,
            family,
            palette: Vec::new(),
        }
    }
    pub(super) fn with_palette(&self, xml: &str) -> Option<Self> {
        let doc = parse_range_xml(xml, "chart colours").ok()?;
        let mut next = self.clone();
        next.palette = doc
            .root_element()
            .children()
            .filter(|n| n.has_tag_name("schemeClr") || n.has_tag_name("srgbClr"))
            .take(32)
            .filter_map(|n| self.resolve(n))
            .collect();
        (!next.palette.is_empty()).then_some(next)
    }
    fn accent(&self, i: usize) -> Color {
        if let Some(c) = self.palette.get(i % self.palette.len().max(1)) {
            return *c;
        }
        self.base_accent(i)
    }
    fn base_accent(&self, i: usize) -> Color {
        let fallback = match i % 6 {
            0 => [68, 114, 196],
            1 => [237, 125, 49],
            2 => [165, 165, 165],
            3 => [255, 192, 0],
            4 => [91, 155, 213],
            _ => [112, 173, 71],
        };
        self.colors
            .get(&format!("accent{}", i % 6 + 1))
            .copied()
            .unwrap_or(fallback)
    }
    fn color(&self, n: Node) -> Option<Color> {
        let node = if n.has_tag_name("gs") {
            n
        } else {
            child(n, "solidFill")?
        }
        .first_element_child()?;
        self.resolve(node)
    }
    fn resolve(&self, node: Node) -> Option<Color> {
        let v = node.attribute("val")?;
        let mut c = if node.has_tag_name("schemeClr") {
            let key = match v {
                "tx1" => "dk1",
                "tx2" => "dk2",
                "bg1" => "lt1",
                "bg2" => "lt2",
                _ => v,
            };
            self.colors.get(key).copied().or_else(|| match key {
                "lt1" => Some([255; 3]),
                "dk1" => Some([0; 3]),
                _ => key
                    .strip_prefix("accent")?
                    .parse::<usize>()
                    .ok()?
                    .checked_sub(1)
                    .map(|i| self.base_accent(i)),
            })?
        } else {
            rgb(node.attribute("lastClr").unwrap_or(v))?
        };
        let amount = |tag: &str| {
            val(node, tag)
                .and_then(number)
                .map(|v| (v / 100000.).clamp(0., 1.))
        };
        if let Some(v) = amount("tint") {
            c = tint(c, 1. - v);
        }
        if let Some(v) = amount("shade") {
            c = c.map(|k| (f64::from(k) * v).round() as u8);
        }
        if let Some(v) = amount("lumMod") {
            c = tint(
                c,
                if amount("lumOff").is_some() {
                    1. - v
                } else {
                    v - 1.
                },
            );
        }
        Some(c)
    }
    fn fill(&self, n: Node) -> Option<Color> {
        self.color(child(n, "spPr")?)
    }
    fn line(&self, n: Node, default: Color, w: f32) -> (Color, f32) {
        let Some(l) = child(n, "spPr").and_then(|s| child(s, "ln")) else {
            return (default, w);
        };
        let width = if child(l, "noFill").is_some() {
            0.
        } else {
            l.attribute("w")
                .and_then(number)
                .map(|v| (v / 9525.).clamp(0.4, 12.) as f32)
                .unwrap_or(w)
        };
        (self.color(l).unwrap_or(default), width)
    }
}

fn paint(c: Color) -> Paint<'static> {
    let mut p = Paint::default();
    let [r, g, b] = c;
    p.set_color_rgba8(r, g, b, 255);
    p
}
struct Canvas<'a> {
    pix: Pixmap,
    lettering: Pixmap,
    theme: &'a Theme,
    labels: usize,
    mac: bool,
}
impl Canvas<'_> {
    fn poly(&mut self, pts: &[Pos], c: Color, width: f32) {
        if width < 0. || pts.len() < 2 {
            return;
        }
        let mut path = PathBuilder::new();
        for (i, &(x, y)) in pts.iter().enumerate() {
            if i == 0 {
                path.move_to(x, y)
            } else {
                path.line_to(x, y)
            }
        }
        if width == 0. {
            path.close();
        }
        if let Some(path) = path.finish() {
            if width == 0. {
                self.pix.fill_path(
                    &path,
                    &paint(c),
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            } else {
                self.pix.stroke_path(
                    &path,
                    &paint(c),
                    &Stroke {
                        width,
                        ..Default::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
        }
    }
    fn stroke(&mut self, pts: &[Pos], style: (Color, f32)) {
        if style.1 > 0. {
            self.poly(pts, style.0, style.1)
        }
    }
    fn rect(&mut self, a: Pos, b: Pos, c: Color) {
        if let Some(rect) =
            tiny_skia::Rect::from_ltrb(a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))
        {
            self.pix
                .fill_rect(rect, &paint(c), Transform::identity(), None);
        }
    }
    fn styled_rect(&mut self, node: Node, a: Pos, b: Pos, fallback: Color) {
        use tiny_skia::{GradientStop, LinearGradient, Point as Pixel, SpreadMode};
        let Some(rect) =
            tiny_skia::Rect::from_ltrb(a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1))
        else {
            return;
        };
        let Some(props) = child(node, "spPr") else {
            self.rect(a, b, fallback);
            return;
        };
        if child(props, "noFill").is_some() {
            return;
        }
        let mut brush = paint(fallback);
        if let Some(grad) = child(props, "gradFill") {
            let stops: Vec<_> = grad
                .descendants()
                .filter(|n| n.has_tag_name("gs"))
                .take(32)
                .filter_map(|n| {
                    let t = number(n.attribute("pos")?)?.clamp(0., 100000.) as f32 / 100000.;
                    let [r, g, b] = self.theme.color(n)?;
                    Some(GradientStop::new(
                        t,
                        tiny_skia::Color::from_rgba8(r, g, b, 255),
                    ))
                })
                .collect();
            let angle = child(grad, "lin")
                .and_then(|n| n.attribute("ang"))
                .and_then(number)
                .unwrap_or(0.)
                .rem_euclid(21600000.) as f32
                * TAU
                / 21600000.;
            let (sin, cos) = angle.sin_cos();
            let cx = (a.0 + b.0) * 0.5;
            let cy = (a.1 + b.1) * 0.5;
            let length = (rect.width() * cos.abs() + rect.height() * sin.abs()) * 0.5;
            let endpoint = |d: f32| Pixel::from_xy(cx + d * cos, cy + d * sin);
            if let Some(shader) = LinearGradient::new(
                endpoint(-length),
                endpoint(length),
                stops,
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                brush.shader = shader;
            }
        } else if let Some(alpha) = child(props, "solidFill")
            .and_then(|n| n.first_element_child())
            .and_then(|n| val(n, "alpha"))
            .and_then(number)
        {
            let [r, g, b] = fallback;
            brush.set_color_rgba8(
                r,
                g,
                b,
                (alpha.clamp(0., 100000.) * 255. / 100000.).round() as u8,
            );
        }
        self.pix
            .fill_rect(rect, &brush, Transform::identity(), None);
    }
    fn disk(&mut self, (x, y): Pos, r: f32, c: Color) {
        if let Some(path) = PathBuilder::from_circle(x, y, r) {
            self.pix.fill_path(
                &path,
                &paint(c),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
    fn label(&mut self, n: Node, s: &str, at: Pos, max: f32, size: f32) {
        if self.labels >= 160 || s.trim().is_empty() || max < 4. {
            return;
        }
        self.labels += 1;
        let style = child(n, "txPr")
            .or_else(|| child(n, "tx"))
            .or_else(|| n.ancestors().find_map(|a| child(a, "txPr")))
            .and_then(|p| {
                p.descendants()
                    .find(|e| e.has_tag_name("rPr") || e.has_tag_name("defRPr"))
            })
            .unwrap_or(n);
        let family = child(style, "latin")
            .and_then(|f| f.attribute("typeface"))
            .filter(|s| !s.starts_with('+') && s.len() < 128)
            .unwrap_or(&self.theme.family);
        let size = style
            .attribute("sz")
            .and_then(number)
            .map(|v| (v / 75.).clamp(7., 25.) as f32)
            .unwrap_or(size);
        let mut span = TextSpan::new(s.chars().take(80).collect::<String>(), family, 12.);
        span.bold = matches!(style.attribute("b"), Some("1" | "true"));
        span.italic = matches!(style.attribute("i"), Some("1" | "true"));
        let layout = tracedraw_text::fonts().outline(&[span]);
        let center = layout.bounds.center();
        let scale = (size / 4.23333).min(max / layout.bounds.width().max(0.001) as f32);
        let pos = |p: Point| {
            (
                at.0 + (p.x - center.x) as f32 * scale,
                at.1 - (p.y - center.y) as f32 * scale,
            )
        };
        let mut path = PathBuilder::new();
        for e in layout.path.iter() {
            match e {
                PathEl::MoveTo(p) => {
                    let (x, y) = pos(p);
                    path.move_to(x, y)
                }
                PathEl::LineTo(p) => {
                    let (x, y) = pos(p);
                    path.line_to(x, y)
                }
                PathEl::QuadTo(a, p) => {
                    let (a, b) = pos(a);
                    let (x, y) = pos(p);
                    path.quad_to(a, b, x, y)
                }
                PathEl::CurveTo(a, b, p) => {
                    let (a, d) = pos(a);
                    let (b, e) = pos(b);
                    let (x, y) = pos(p);
                    path.cubic_to(a, d, b, e, x, y)
                }
                PathEl::ClosePath => path.close(),
            }
        }
        if let Some(path) = path.finish() {
            self.lettering.fill_path(
                &path,
                &paint(self.theme.color(style).unwrap_or(INK)),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }
    fn formatted(&self, v: f64, code: Option<&str>) -> String {
        if let Some(code) = code.filter(|s| s.len() < 128 && *s != "General") {
            let mut codes = DisplayCodes {
                mac_epoch: self.mac,
                ..Default::default()
            };
            codes.custom.insert(200, code.into());
            if let Some(s) = codes.render(200, v) {
                return s;
            }
        }
        if v.abs() > 1e8 || (v != 0. && v.abs() < 0.001) {
            format!("{v:.2e}")
        } else {
            format!("{v:.3}")
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_owned()
        }
    }
}

type Cache<'a> = BTreeMap<usize, &'a str>;
fn cache<'a>(n: Node<'a, '_>) -> Cache<'a> {
    n.descendants()
        .filter(|p| p.has_tag_name("pt"))
        .take(512)
        .enumerate()
        .filter_map(|(i, p)| {
            let idx = p.attribute("idx").map_or(Some(i), |s| s.parse().ok())?;
            let v = child(p, "v").unwrap_or(p).text()?;
            (idx < 512 && v.len() <= 512).then_some((idx, v))
        })
        .collect()
}
struct Series<'a, 'b> {
    node: Node<'a, 'b>,
    plot: Node<'a, 'b>,
    kind: &'a str,
    name: String,
    values: BTreeMap<usize, f64>,
    cat: Cache<'a>,
    levels: Vec<Cache<'a>>,
    x: Cache<'a>,
    bubble: Cache<'a>,
    code: Option<&'a str>,
    color: Color,
    points: BTreeMap<usize, Color>,
    labels: Option<Node<'a, 'b>>,
}
impl Series<'_, '_> {
    fn circular(&self) -> bool {
        matches!(
            self.kind,
            "pieChart" | "pie3DChart" | "doughnutChart" | "ofPieChart" | "sunburst"
        )
    }
    fn stacked(&self) -> bool {
        matches!(
            val(self.plot, "grouping"),
            Some("stacked" | "percentStacked")
        )
    }
    fn horizontal(&self) -> bool {
        val(self.plot, "barDir") == Some("bar")
    }
    fn category(&self, i: usize) -> String {
        self.cat
            .get(&i)
            .map_or_else(|| (i + 1).to_string(), |s| s.to_string())
    }
    fn color_at(&self, i: usize, t: &Theme) -> Color {
        self.points.get(&i).copied().unwrap_or_else(|| {
            if self.circular() || yes(self.plot, "varyColors") || self.kind == "treemap" {
                t.accent(i)
            } else {
                self.color
            }
        })
    }
    fn label(&self, cv: &mut Canvas, i: usize, v: f64, at: Pos, percent: f64) {
        let Some(base) = self.labels else { return };
        if cv.labels >= 160 {
            return;
        }
        let n = base
            .children()
            .filter(|n| n.has_tag_name("dLbl"))
            .take(512)
            .find(|n| val(*n, "idx").and_then(|s| s.parse::<usize>().ok()) == Some(i))
            .unwrap_or(base);
        if yes(n, "delete") {
            return;
        }
        let show = |key: &str| {
            let ext = match key {
                "showVal" => "value",
                "showCatName" => "categoryName",
                "showSerName" => "seriesName",
                "showPercent" => "percentage",
                _ => key,
            };
            yes(if child(n, key).is_some() { n } else { base }, key)
                || child(base, "visibility")
                    .is_some_and(|v| matches!(v.attribute(ext), Some("1" | "true")))
        };
        let mut parts = Vec::new();
        if let Some(tx) = child(n, "tx") {
            parts.push(text(tx));
        } else {
            if show("showSerName") {
                parts.push(self.name.clone());
            }
            if show("showCatName") {
                parts.push(self.category(i));
            }
            if show("showVal") {
                parts.push(
                    cv.formatted(
                        v,
                        child(n, "numFmt")
                            .or_else(|| child(base, "numFmt"))
                            .and_then(|x| x.attribute("formatCode"))
                            .or(self.code),
                    ),
                );
            }
            if show("showPercent") {
                parts.push(format!("{:.1}%", 100. * percent));
            }
            if show("showBubbleSize") {
                if let Some(b) = self.bubble.get(&i) {
                    parts.push(b.to_string())
                }
            }
        }
        let sep = child(base, "separator")
            .and_then(|s| s.text())
            .filter(|s| s.len() < 12)
            .unwrap_or(", ");
        cv.label(n, &parts.join(sep), at, 96., 11.);
    }
}

fn collect<'a, 'b>(root: Node<'a, 'b>, theme: &Theme) -> Vec<Series<'a, 'b>> {
    let mut out = Vec::new();
    for ser in root
        .descendants()
        .filter(|n| n.has_tag_name("ser") || n.has_tag_name("series"))
        .take(12)
    {
        let Some(plot) = ser.parent_element() else {
            continue;
        };
        let kind = ser.attribute("layoutId").unwrap_or(plot.tag_name().name());
        let ext = child(ser, "dataId")
            .and_then(|id| id.attribute("val"))
            .and_then(|id| {
                root.descendants()
                    .find(|n| n.has_tag_name("data") && n.attribute("id") == Some(id))
            });
        let dim = |key: &str| {
            ext?.children()
                .find(|n| n.attribute("type") == Some(key))
                .and_then(|n| child(n, "lvl").or(Some(n)))
        };
        let Some(data) = child(ser, "val")
            .or_else(|| child(ser, "yVal"))
            .or_else(|| dim("val"))
        else {
            continue;
        };
        let values: BTreeMap<_, _> = cache(data)
            .into_iter()
            .filter_map(|(i, v)| Some((i, number(v)?)))
            .collect();
        if values.is_empty() {
            continue;
        }
        let name = child(ser, "tx")
            .map(text)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| (out.len() + 1).to_string());
        let cat = child(ser, "cat")
            .or_else(|| dim("cat"))
            .map(cache)
            .unwrap_or_default();
        let x = child(ser, "xVal").map(cache).unwrap_or_default();
        let bubble = child(ser, "bubbleSize").map(cache).unwrap_or_default();
        let code = data
            .descendants()
            .find(|n| n.has_tag_name("formatCode"))
            .and_then(|n| n.text());
        let points = ser
            .children()
            .filter(|n| n.has_tag_name("dPt") || n.has_tag_name("dataPt"))
            .take(512)
            .filter_map(|n| {
                Some((
                    val(n, "idx")
                        .or_else(|| n.attribute("idx"))?
                        .parse::<usize>()
                        .ok()?,
                    theme.fill(n)?,
                ))
            })
            .collect();
        let labels = child(ser, "dLbls")
            .or_else(|| child(plot, "dLbls"))
            .or_else(|| child(ser, "dataLabels"));
        let color = theme.fill(ser).unwrap_or_else(|| theme.accent(out.len()));
        out.push(Series {
            node: ser,
            plot,
            kind,
            name,
            cat,
            levels: ext
                .and_then(|n| n.children().find(|c| c.attribute("type") == Some("cat")))
                .map(|n| {
                    n.children()
                        .filter(|l| l.has_tag_name("lvl"))
                        .take(8)
                        .map(cache)
                        .collect()
                })
                .unwrap_or_default(),
            x,
            bubble,
            code,
            values,
            color,
            points,
            labels,
        });
    }
    out
}

fn arc(center: Pos, r: f32, a: f32) -> Pos {
    (center.0 + r * a.cos(), center.1 + r * a.sin())
}
fn sector(cv: &mut Canvas, center: Pos, inner: f32, outer: f32, a: f32, b: f32, color: Color) {
    let count = (((b - a).abs() * 30.).ceil() as usize).clamp(2, 200);
    let angle = |i: usize| a + (b - a) * i as f32 / count as f32;
    let pts: Vec<_> = (0..=count)
        .map(|i| arc(center, outer, angle(i)))
        .chain((0..=count).rev().map(|i| arc(center, inner, angle(i))))
        .collect();
    cv.poly(&pts, color, 0.);
}
fn hierarchy(cv: &mut Canvas, s: &Series, center: Pos, r: f32) {
    let sum = s.values.values().map(|v| v.abs()).sum::<f64>();
    if sum <= 0. {
        return;
    }
    let step = r / s.levels.len().max(1) as f32;
    let theme = cv.theme;
    for (j, level) in s.levels.iter().rev().enumerate() {
        let mut a = -TAU / 4.;
        let mut groups: Vec<(&str, f64, usize)> = Vec::new();
        for (&i, &v) in &s.values {
            let name = level.range(..=i).next_back().map(|(_, s)| *s).unwrap_or("");
            if let Some(last) = groups.last_mut().filter(|g| g.0 == name) {
                last.1 += v.abs();
            } else {
                groups.push((name, v.abs(), i));
            }
        }
        for (name, value, i) in groups {
            let b = a + TAU * (value / sum) as f32;
            let inner = j as f32 * step;
            sector(cv, center, inner, inner + step, a, b, s.color_at(i, theme));
            let mid = inner + step * 0.6;
            if (b - a) * mid > 25. {
                cv.label(
                    s.node,
                    name,
                    arc(center, mid, (a + b) * 0.5),
                    step.min(70.),
                    10.,
                );
            }
            a = b;
        }
    }
}

fn rings(cv: &mut Canvas, series: &[Series], center: Pos, r: f32) {
    for (j, s) in series.iter().enumerate() {
        let sum = s.values.values().map(|v| v.abs()).sum::<f64>();
        if sum == 0. {
            continue;
        }
        let hole = if s.kind == "doughnutChart" {
            val(s.plot, "holeSize")
                .and_then(number)
                .unwrap_or(50.)
                .clamp(10., 90.) as f32
                / 100.
        } else {
            0.
        };
        let step = (1. - hole) * r / series.len() as f32;
        let inner = r * hole + step * j as f32;
        let mut a = -TAU / 4.
            + val(s.plot, "firstSliceAng")
                .and_then(number)
                .unwrap_or(0.)
                .clamp(0., 360.) as f32
                * TAU
                / 360.;
        for (&i, &v) in &s.values {
            let portion = v.abs() / sum;
            let b = a + TAU * portion as f32;
            let color = s.color_at(i, cv.theme);
            sector(cv, center, inner, inner + step, a, b, color);
            let radius = if s.labels.and_then(|n| val(n, "dLblPos")) == Some("outEnd") {
                inner + step + 11.
            } else {
                inner + step * 0.72
            };
            s.label(cv, i, v, arc(center, radius, (a + b) * 0.5), portion);
            a = b;
        }
    }
}
fn fraction(v: f64, lo: f64, hi: f64) -> f32 {
    ((v - lo) / (hi - lo).max(f64::MIN_POSITIVE)).clamp(0., 1.) as f32
}
fn radar(cv: &mut Canvas, series: &[Series], center: Pos, r: f32, count: usize) {
    let hi = series
        .iter()
        .flat_map(|s| s.values.values())
        .fold(0f64, |a, b| a.max(b.abs()));
    let angle = |i: usize| TAU * (i as f32 / count as f32 - 0.25);
    for k in 1..=4 {
        cv.poly(
            &(0..=count)
                .map(|i| arc(center, r * k as f32 / 4., angle(i)))
                .collect::<Vec<_>>(),
            GRID,
            1.,
        );
    }
    if let Some(first) = series.first() {
        for i in (0..count).step_by(count.div_ceil(16)) {
            cv.stroke(&[center, arc(center, r, angle(i))], (GRID, 1.));
            cv.label(
                first.plot,
                &first.category(i),
                arc(center, r + 17., angle(i)),
                62.,
                11.,
            );
        }
    }
    for s in series {
        let mut pts = Vec::new();
        for (&i, &v) in &s.values {
            let p = arc(center, r * fraction(v, 0., hi), angle(i));
            pts.push(p);
            s.label(cv, i, v, p, 0.);
        }
        if let Some(&p) = pts.first() {
            pts.push(p)
        }
        if val(s.plot, "radarStyle") == Some("filled") {
            cv.poly(&pts, s.color, 0.);
        }
        cv.stroke(&pts, cv.theme.line(s.node, s.color, 2.));
    }
}

#[derive(Clone, Copy)]
struct Frame {
    l: f32,
    t: f32,
    r: f32,
    b: f32,
}
impl Frame {
    fn w(self) -> f32 {
        self.r - self.l
    }
    fn h(self) -> f32 {
        self.b - self.t
    }
    fn center(self) -> Pos {
        ((self.l + self.r) / 2., (self.t + self.b) / 2.)
    }
    fn map(self, x: f32, y: f32, horizontal: bool) -> Pos {
        if horizontal {
            (self.l + y * self.w(), self.b - x * self.h())
        } else {
            (self.l + x * self.w(), self.b - y * self.h())
        }
    }
}
fn axis_range(series: &[Series], axis: Option<Node>) -> (f64, f64) {
    let mut lo = 0f64;
    let mut hi = 0f64;
    let mut sums = BTreeMap::new();
    for s in series {
        let mut total = 0.;
        for (&i, &v) in &s.values {
            let y = if s.kind == "waterfall" {
                total += v;
                total
            } else if val(s.plot, "grouping") == Some("percentStacked") {
                v.signum()
            } else if s.stacked() {
                let sum = sums.entry((i, v < 0.)).or_insert(0.);
                *sum += v;
                *sum
            } else {
                v
            };
            lo = lo.min(y);
            hi = hi.max(y);
        }
    }
    if let Some(scale) = axis.and_then(|n| child(n, "scaling")) {
        lo = val(scale, "min").and_then(number).unwrap_or(lo);
        hi = val(scale, "max").and_then(number).unwrap_or(hi);
    }
    if hi <= lo {
        (0., hi.max(1.))
    } else {
        (lo, hi)
    }
}
fn cartesian(cv: &mut Canvas, series: &[Series], root: Node, frame: Frame, count: usize) {
    let Some(first) = series.first() else { return };
    let theme = cv.theme;
    let horizontal = first.horizontal();
    let xy = matches!(first.kind, "scatterChart" | "bubbleChart");
    let mut axes = root.descendants().filter(|n| n.has_tag_name("valAx"));
    let cat = if xy {
        axes.next()
    } else {
        root.descendants()
            .find(|n| n.has_tag_name("catAx") || n.has_tag_name("dateAx"))
    };
    let axis = axes.next();
    let (lo, hi) = axis_range(series, axis);
    let (xmin, xmax) = series
        .iter()
        .flat_map(|s| s.x.values())
        .filter_map(|v| number(v))
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| {
            (a.min(v), b.max(v))
        });
    let f = Frame {
        l: frame.l + if horizontal { 96. } else { 65. },
        b: frame.b - 36.,
        t: frame.t + 12.,
        r: frame.r - 12.,
    };
    let pos = |x: f32, v: f64| f.map(x, fraction(v, lo, hi), horizontal);
    let grid = axis
        .and_then(|a| child(a, "majorGridlines"))
        .map(|n| theme.line(n, GRID, 1.))
        .unwrap_or((GRID, 1.));
    let code = axis
        .and_then(|n| child(n, "numFmt"))
        .and_then(|n| n.attribute("formatCode"))
        .or_else(|| (val(first.plot, "grouping") == Some("percentStacked")).then_some("0%"));
    for k in 0..=4 {
        let v = lo + (hi - lo) * k as f64 / 4.;
        let p = pos(0., v);
        cv.stroke(&[p, pos(1., v)], grid);
        if !axis.is_some_and(|a| yes(a, "delete") || val(a, "tickLblPos") == Some("none")) {
            let at = if horizontal {
                (p.0, p.1 + 12.)
            } else {
                (p.0 - 31., p.1)
            };
            cv.label(axis.unwrap_or(root), &cv.formatted(v, code), at, 54., 11.);
        }
    }
    cv.stroke(
        &[pos(0., 0.), pos(1., 0.)],
        cat.map(|n| theme.line(n, INK, 1.)).unwrap_or((INK, 1.)),
    );
    if !cat.is_some_and(|a| yes(a, "delete") || val(a, "tickLblPos") == Some("none")) {
        let ticks = if xy && xmin < xmax { 5 } else { count };
        let stride = ticks.div_ceil(if horizontal { 12 } else { 9 });
        for i in (0..ticks).step_by(stride) {
            let (x, label) = if xy && xmin < xmax {
                (
                    i as f32 / 4.,
                    cv.formatted(xmin + (xmax - xmin) * i as f64 / 4., None),
                )
            } else {
                ((i as f32 + 0.5) / count as f32, first.category(i))
            };
            let p = f.map(x, 0., horizontal);
            cv.label(
                cat.unwrap_or(root),
                &label,
                if horizontal {
                    (p.0 - 45., p.1)
                } else {
                    (p.0, p.1 + 12.)
                },
                if horizontal {
                    84.
                } else {
                    (f.w() / ticks.div_ceil(stride) as f32 - 3.).min(110.)
                },
                11.,
            );
        }
    }
    for (ax, at) in [
        (cat, (f.center().0, f.b + 29.)),
        (axis, (f.l + 30., frame.t + 3.)),
    ] {
        if let Some(n) = ax.and_then(|n| child(n, "title")) {
            cv.label(n, &text(n), at, 180., 11.);
        }
    }
    if first.kind == "stockChart" && series.len() >= 3 {
        let mut rev = series.iter().rev();
        if let (Some(close), Some(low), Some(high)) = (rev.next(), rev.next(), rev.next()) {
            let open = rev.next();
            for (&i, &v) in &close.values {
                let (Some(&a), Some(&b)) = (low.values.get(&i), high.values.get(&i)) else {
                    continue;
                };
                let x = (i as f32 + 0.5) / count as f32;
                cv.stroke(&[pos(x, a), pos(x, b)], (INK, 1.));
                let dx = 0.26 / count as f32;
                if let Some(&o) = open.and_then(|s| s.values.get(&i)) {
                    cv.rect(
                        pos(x - dx, o),
                        pos(x + dx, v),
                        if v >= o { close.color } else { high.color },
                    );
                } else {
                    cv.stroke(&[pos(x, v), pos(x + dx, v)], (close.color, 2.));
                }
            }
        }
        return;
    }
    let mut stacks = BTreeMap::new();
    let mut totals = BTreeMap::new();
    for s in series {
        for (&i, &v) in &s.values {
            *totals.entry((i, v < 0.)).or_insert(0f64) += v.abs();
        }
    }
    let is_bar = |s: &Series| {
        matches!(
            s.kind,
            "barChart" | "bar3DChart" | "clusteredColumn" | "paretoLine" | "waterfall" | "funnel"
        )
    };
    let bars = series.iter().filter(|s| is_bar(s)).count().max(1);
    let mut bar = 0;
    for s in series {
        let line = theme.line(s.node, s.color, 2.);
        let mut pts = Vec::new();
        let mut base = Vec::new();
        let mut running = 0.;
        let max_bubble = s
            .bubble
            .values()
            .filter_map(|v| number(v))
            .fold(0f64, f64::max);
        let marker = child(s.node, "marker");
        let mut marks = Vec::new();
        for (&i, &raw) in &s.values {
            let percent = raw.abs()
                / totals
                    .get(&(i, raw < 0.))
                    .copied()
                    .unwrap_or(1.)
                    .max(f64::MIN_POSITIVE);
            let v = if val(s.plot, "grouping") == Some("percentStacked") {
                raw.signum() * percent
            } else {
                raw
            };
            let start = if s.kind == "waterfall" {
                let old = running;
                running += v;
                old
            } else if s.stacked() {
                let total = stacks.entry((i, v < 0.)).or_insert(0.);
                let old = *total;
                *total += v;
                old
            } else {
                0.
            };
            let mut x = (i as f32 + 0.5) / count as f32;
            if xy && xmin < xmax {
                if let Some(real) = s.x.get(&i).and_then(|v| number(v)) {
                    x = fraction(real, xmin, xmax);
                }
            }
            let mut p = pos(x, start + v);
            let color = s.color_at(i, theme);
            if is_bar(s) {
                let gap = val(s.plot, "gapWidth")
                    .and_then(number)
                    .unwrap_or(45.)
                    .clamp(0., 500.) as f32;
                let slot = 1. / (1. + gap / 100.) / count as f32;
                let width = if s.stacked() {
                    slot
                } else {
                    slot / bars as f32
                };
                let left = x - slot / 2. + if s.stacked() { 0. } else { bar as f32 * width };
                let a = pos(left, start);
                let b = pos(left + width, start + v);
                if s.points.contains_key(&i) {
                    cv.rect(a, b, color);
                } else {
                    cv.styled_rect(s.node, a, b, color);
                }
                cv.stroke(
                    &[a, (a.0, b.1), b, (b.0, a.1), a],
                    theme.line(s.node, color, 0.),
                );
                p = pos(left + width / 2., start + v);
            } else if s.kind == "bubbleChart" {
                let r = s
                    .bubble
                    .get(&i)
                    .and_then(|v| number(v))
                    .map(|v| fraction(v, 0., max_bubble).sqrt() * 20.)
                    .unwrap_or(5.);
                cv.disk(p, r, color);
            } else {
                pts.push(p);
                base.push(pos(x, start));
                if (xy || marker.is_some() || s.values.len() == 1)
                    && marker.and_then(|n| val(n, "symbol")) != Some("none")
                {
                    let radius = marker
                        .and_then(|n| val(n, "size"))
                        .and_then(number)
                        .unwrap_or(6.)
                        .clamp(2., 32.) as f32
                        / 2.;
                    marks.push((
                        p,
                        radius,
                        marker.and_then(|n| theme.fill(n)).unwrap_or(color),
                    ));
                }
            }
            let at = if matches!(
                s.labels.and_then(|n| val(n, "dLblPos")),
                Some("ctr" | "inBase")
            ) {
                pos(x, start + v / 2.)
            } else if horizontal {
                (p.0 + 12., p.1)
            } else {
                (p.0, p.1 - if v >= 0. { 9. } else { -9. })
            };
            s.label(cv, i, raw, at, percent);
        }
        if is_bar(s) {
            bar += 1;
        }
        if matches!(s.kind, "areaChart" | "area3DChart") {
            let mut area = pts.clone();
            area.extend(base.into_iter().rev());
            cv.poly(&area, s.color, 0.);
        }
        if !xy
            || matches!(
                val(s.plot, "scatterStyle"),
                Some("line" | "lineMarker" | "smooth" | "smoothMarker")
            )
        {
            cv.stroke(&pts, line);
        }
        for (p, r, c) in marks {
            let (x, y) = p;
            match marker.and_then(|m| val(m, "symbol")) {
                Some("square") => cv.rect((x - r, y - r), (x + r, y + r), c),
                Some("diamond") => {
                    cv.poly(&[(x - r, y), (x, y - r), (x + r, y), (x, y + r)], c, 0.)
                }
                Some("triangle") => cv.poly(&[(x - r, y + r), (x, y - r), (x + r, y + r)], c, 0.),
                Some("plus") => {
                    cv.stroke(&[(x - r, y), (x + r, y)], (c, 1.5));
                    cv.stroke(&[(x, y - r), (x, y + r)], (c, 1.5));
                }
                _ => cv.disk(p, r, c),
            }
        }
    }
}

fn histogram(cv: &mut Canvas, s: &Series, frame: Frame, binning: Node, pareto: bool) {
    let lo = s.values.values().copied().fold(f64::INFINITY, f64::min);
    let hi = s.values.values().copied().fold(f64::NEG_INFINITY, f64::max);
    let setting = |k: &str| {
        child(binning, k)
            .and_then(|n| n.attribute("val").or_else(|| n.text()))
            .and_then(number)
    };
    let requested = setting("binSize").filter(|v| *v > 0.);
    let bins = requested
        .map(|size| ((hi - lo) / size).ceil())
        .or_else(|| setting("binCount"))
        .unwrap_or_else(|| (s.values.len() as f64).sqrt().ceil())
        .clamp(1., 64.) as usize;
    let width = requested
        .filter(|v| *v * bins as f64 >= hi - lo)
        .unwrap_or((hi - lo) / bins as f64)
        .max(f64::MIN_POSITIVE);
    let mut counts: Vec<_> = (0..bins).map(|i| (i, 0usize)).collect();
    for &v in s.values.values() {
        let bin = (((v - lo) / width).ceil() as usize)
            .saturating_sub(1)
            .min(bins - 1);
        if let Some((_, n)) = counts.get_mut(bin) {
            *n += 1;
        }
    }
    if pareto {
        counts.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    }
    let peak = counts.iter().map(|(_, n)| *n).max().unwrap_or(1).max(1);
    let f = Frame {
        t: frame.t + 14.,
        b: frame.b - 22.,
        ..frame
    };
    let mut cumulative = 0usize;
    let mut path = Vec::new();
    for (j, (index, n)) in counts.into_iter().enumerate() {
        let x = j as f32 / bins as f32;
        let dx = 1. / bins as f32;
        let h = n as f32 / peak as f32;
        cv.rect(f.map(x, 0., false), f.map(x + dx * 0.98, h, false), s.color);
        let mid = x + dx / 2.;
        let (cx, y) = f.map(mid, h, false);
        if n > 0 {
            cv.label(s.node, &n.to_string(), (cx, y - 7.), dx * f.w(), 10.);
        }
        if j % bins.div_ceil(9) == 0 {
            let start = lo + index as f64 * width;
            cv.label(
                s.node,
                &format!(
                    "{}..{}",
                    cv.formatted(start, None),
                    cv.formatted(start + width, None)
                ),
                (cx, f.b + 10.),
                65.,
                10.,
            );
        }
        cumulative += n;
        path.push(f.map(mid, cumulative as f32 / s.values.len() as f32, false));
    }
    if pareto {
        cv.stroke(&path, (cv.theme.accent(1), 2.));
    }
}

fn extras(cv: &mut Canvas, series: &[Series], f: Frame, count: usize) {
    let Some(first) = series.first() else { return };
    let theme = cv.theme;
    match first.kind {
        "treemap" => {
            let mut rest = f;
            let mut sum = first.values.values().map(|x| x.abs()).sum::<f64>();
            for (&i, &v) in &first.values {
                if sum <= 0. {
                    break;
                }
                let ratio = fraction(v.abs(), 0., sum);
                let mut tile = rest;
                if rest.w() > rest.h() {
                    tile.r = rest.l + ratio * rest.w();
                    rest.l = tile.r;
                } else {
                    tile.b = rest.t + ratio * rest.h();
                    rest.t = tile.b;
                }
                sum -= v.abs();
                if tile.w() < 2. || tile.h() < 2. {
                    continue;
                }
                cv.rect(
                    (tile.l + 1., tile.t + 1.),
                    (tile.r, tile.b),
                    first.color_at(i, theme),
                );
                if tile.h() > 14. {
                    cv.label(
                        first.node,
                        &first.category(i),
                        tile.center(),
                        tile.w() - 3.,
                        12.,
                    );
                }
            }
        }
        "funnel" => {
            let max = first.values.values().fold(0f64, |a, b| a.max(b.abs()));
            for (&i, &v) in &first.values {
                let w = fraction(v.abs(), 0., max) * f.w() * 0.42;
                let h = f.h() / count as f32;
                let y = f.t + i as f32 * h;
                cv.rect(
                    (f.center().0 - w, y),
                    (f.center().0 + w, y + h * 0.96),
                    first.color_at(i, theme),
                );
                cv.label(
                    first.node,
                    &format!("{}  {}", first.category(i), cv.formatted(v, None)),
                    (f.center().0, y + h / 2.),
                    140.,
                    12.,
                );
            }
        }
        "boxWhisker" => {
            let (lo, hi) = axis_range(series, None);
            for (j, s) in series.iter().enumerate() {
                let mut v: Vec<_> = s.values.values().copied().collect();
                v.sort_by(f64::total_cmp);
                let y = |k: usize| {
                    f.b - fraction(v.get((v.len() - 1) * k / 4).copied().unwrap_or(0.), lo, hi)
                        * (f.h() - 24.)
                        - 19.
                };
                let w = f.w() / series.len() as f32;
                let x = f.l + w * (j as f32 + 0.5);
                let dx = w.min(100.) * 0.28;
                cv.stroke(&[(x, y(0)), (x, y(4))], (INK, 1.5));
                cv.rect((x - dx, y(1)), (x + dx, y(3)), s.color);
                for k in [0, 2, 4] {
                    cv.stroke(&[(x - dx, y(k)), (x + dx, y(k))], (INK, 2.));
                }
                cv.label(s.node, &s.name, (x, f.b - 8.), w, 11.);
            }
        }
        _ => {
            let (lo, hi) = axis_range(series, None);
            for (j, s) in series.iter().enumerate() {
                let w = f.w() / count as f32;
                let h = f.h() / series.len() as f32;
                for (&i, &v) in &s.values {
                    let x = f.l + i as f32 * w;
                    let y = f.t + j as f32 * h;
                    let t = fraction(v, lo, hi);
                    cv.rect(
                        (x, y),
                        (x + w, y + h),
                        [
                            (255. * t) as u8,
                            (180. * (1. - (2. * t - 1.).abs())) as u8,
                            (255. * (1. - t)) as u8,
                        ],
                    );
                    s.label(cv, i, v, (x + w / 2., y + h / 2.), 0.);
                }
            }
        }
    }
}

pub(super) fn render(xml: &str, theme: &Theme, mac: bool) -> Option<Vec<u8>> {
    let doc = parse_range_xml(xml, "chart").ok()?;
    let root = doc.root_element();
    let chart = child(root, "chart").unwrap_or(root);
    let area = child(chart, "plotArea").unwrap_or(chart);
    let series = collect(root, theme);
    let first = series.first()?;
    let count = series
        .iter()
        .filter_map(|s| s.values.keys().next_back().copied())
        .max()?
        + 1;
    let mut cv = Canvas {
        pix: Pixmap::new(640, 360)?,
        lettering: Pixmap::new(640, 360)?,
        theme,
        labels: 0,
        mac,
    };
    let mut frame = Frame {
        l: 10.,
        r: 630.,
        t: 12.,
        b: 346.,
    };
    if !child(root, "spPr").is_some_and(|n| child(n, "noFill").is_some()) {
        cv.styled_rect(
            root,
            (0., 0.),
            (640., 360.),
            theme.fill(root).unwrap_or([255; 3]),
        );
    }
    if let Some(title) = child(chart, "title") {
        cv.label(title, &text(title), (320., 19.), 590., 19.);
        frame.t += 30.;
    }
    if let Some(legend) = child(chart, "legend") {
        let entries: Vec<_> = if first.circular() || first.kind == "treemap" {
            first
                .values
                .keys()
                .take(12)
                .map(|&i| (first.category(i), first.color_at(i, theme)))
                .collect()
        } else {
            series
                .iter()
                .map(|s| (s.name.clone(), theme.line(s.node, s.color, 1.).0))
                .collect()
        };
        let side = val(legend, "legendPos").unwrap_or("r");
        let vertical = matches!(side, "l" | "r" | "tr");
        let slots = entries.len().min(5);
        let x = if side == "l" {
            frame.l += 120.;
            12.
        } else if vertical {
            frame.r -= 120.;
            518.
        } else {
            10.
        };
        let height = entries.len().div_ceil(slots) as f32 * 18. + 5.;
        let y = if vertical {
            180. - entries.len() as f32 * 9.
        } else if side == "t" {
            frame.t += height;
            frame.t - height
        } else {
            frame.b -= height;
            frame.b + 4.
        };
        for (i, (name, c)) in entries.iter().enumerate() {
            let w = if vertical { 115. } else { 620. / slots as f32 };
            let x = x + if vertical { 0. } else { (i % slots) as f32 * w };
            let y = y + if vertical { i } else { i / slots } as f32 * 18.;
            let key = x + (w * 0.5 - 37.).max(0.);
            cv.rect((key, y + 4.), (key + 10., y + 14.), *c);
            cv.label(
                legend,
                name,
                (x + 6. + w / 2., y + 9.),
                (w - 18.).min(63.),
                11.,
            );
        }
    }
    if area != root
        && child(area, "spPr")
            .is_some_and(|n| child(n, "solidFill").is_some() || child(n, "gradFill").is_some())
    {
        cv.styled_rect(
            area,
            (frame.l, frame.t),
            (frame.r, frame.b),
            theme.fill(area).unwrap_or([255; 3]),
        );
    }
    let radius = frame.w().min(frame.h()) / 2. - 24.;
    let binning = first.node.descendants().find(|n| n.has_tag_name("binning"));
    if let Some(bins) = binning {
        histogram(
            &mut cv,
            first,
            frame,
            bins,
            area.descendants()
                .any(|n| n.attribute("layoutId") == Some("paretoLine")),
        );
    } else {
        match first.kind {
            "regionMap" | "geoMap" => geo::map(&mut cv, first, frame)?,
            "pie3DChart" | "bar3DChart" | "line3DChart" | "area3DChart" | "surface3DChart" => {
                volume::draw(&mut cv, chart, &series, frame, count)
            }
            "sunburst" if !first.levels.is_empty() => {
                hierarchy(&mut cv, first, frame.center(), radius)
            }
            _ if first.circular() => rings(&mut cv, &series, frame.center(), radius),
            "radarChart" => radar(&mut cv, &series, frame.center(), radius, count),
            "treemap" | "funnel" | "boxWhisker" | "surfaceChart" => {
                extras(&mut cv, &series, frame, count)
            }
            "barChart" | "lineChart" | "areaChart" | "scatterChart" | "bubbleChart"
            | "stockChart" | "clusteredColumn" | "waterfall" | "paretoLine" => {
                cartesian(&mut cv, &series, area, frame, count)
            }
            _ => return None,
        }
    }
    cv.stroke(
        &[(1., 1.), (639., 1.), (639., 359.), (1., 359.), (1., 1.)],
        theme.line(root, INK, 0.),
    );
    cv.pix.draw_pixmap(
        0,
        0,
        cv.lettering.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    cv.pix.encode_png().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CACHE: &str =
        r#"<pt idx="0"><v>2</v></pt><pt idx="1"><v>4</v></pt><pt idx="2"><v>7</v></pt>"#;

    fn pixels(xml: &str, theme: &Theme) -> Pixmap {
        let bytes = render(xml, theme, false).unwrap();
        Pixmap::decode_png(&bytes).unwrap()
    }

    #[test]
    fn theme_point_override_and_rich_text_are_drawn() {
        let theme = Theme::new(Some(
            r#"<theme><clrScheme><accent1><srgbClr val="037A19"/></accent1></clrScheme></theme>"#,
        ));
        let xml = format!(
            r#"<chartSpace><chart><title><tx><rich><p><r><rPr sz="1600" b="1"><solidFill><srgbClr val="9600AB"/></solidFill></rPr><t>Продажи</t></r></p></rich></tx></title>
    <plotArea><barChart><ser><tx><v>Revenue</v></tx>
    <spPr><solidFill><schemeClr val="accent1"/></solidFill></spPr>
    <dPt><idx val="1"/><spPr><solidFill><srgbClr val="FA6801"/></solidFill></spPr></dPt>
    <cat><strRef><strCache><pt idx="0"><v>Москва</v></pt></strCache></strRef></cat>
    <val><numRef><numCache>{CACHE}</numCache></numRef></val></ser>
    <dLbls><showVal val="1"/></dLbls></barChart></plotArea><legend><legendPos val="b"/></legend></chart></chartSpace>"#
        );
        let pix = pixels(&xml, &theme);
        for expected in [[3, 122, 25], [250, 104, 1], [150, 0, 171]] {
            assert!(pix
                .pixels()
                .iter()
                .any(|p| [p.red(), p.green(), p.blue()] == expected));
        }
        assert_ne!(
            pix.data(),
            pixels(
                &xml.replace("showVal val=\"1\"", "showVal val=\"0\""),
                &theme
            )
            .data()
        );
        assert_ne!(
            pix.data(),
            pixels(&xml.replace("Москва", "Paris"), &theme).data()
        );
    }

    #[test]
    fn cached_plot_families_and_combined_series() {
        let theme = Theme::new(None);
        let ser = format!("<ser><val>{CACHE}</val></ser>");
        for kind in [
            "pieChart",
            "pie3DChart",
            "ofPieChart",
            "doughnutChart",
            "areaChart",
            "area3DChart",
            "radarChart",
            "surfaceChart",
            "surface3DChart",
            "bar3DChart",
            "line3DChart",
            "stockChart",
        ] {
            let data = if kind == "stockChart" {
                ser.repeat(4)
            } else {
                ser.clone()
            };
            let xml = format!("<{kind}>{data}</{kind}>");
            assert!(
                pixels(&xml, &theme).pixels().iter().any(|p| p.red() < 250),
                "{kind}"
            );
        }
        for kind in ["scatterChart", "bubbleChart"] {
            let xml=format!("<{kind}><ser><xVal>{CACHE}</xVal><yVal>{CACHE}</yVal><bubbleSize>{CACHE}</bubbleSize></ser></{kind}>");
            assert!(render(&xml, &theme, false).is_some());
        }
        let combo =
            format!("<plotArea><barChart>{ser}</barChart><lineChart>{ser}</lineChart></plotArea>");
        assert_ne!(
            pixels(&combo, &theme).data(),
            pixels(&format!("<barChart>{ser}</barChart>"), &theme).data()
        );
    }

    #[test]
    fn extended_charts_resolve_their_data_id() {
        let theme = Theme::new(None);
        for kind in [
            "treemap",
            "sunburst",
            "boxWhisker",
            "funnel",
            "waterfall",
            "clusteredColumn",
        ] {
            let bins = if kind == "clusteredColumn" {
                "<binning><binCount>3</binCount></binning>"
            } else {
                ""
            };
            let xml = format!(
                r#"<chartSpace><chartData><data id="7">
        <numDim type="val"><lvl>{CACHE}</lvl></numDim>
        <strDim type="cat"><lvl><pt idx="0">A</pt><pt idx="1">B</pt></lvl><lvl><pt idx="0">Group</pt></lvl></strDim>
        </data></chartData><chart><plotArea><plotAreaRegion><series layoutId="{kind}"><dataId val="7"/>{bins}</series></plotAreaRegion></plotArea></chart></chartSpace>"#
            );
            assert!(
                pixels(&xml, &theme).pixels().iter().any(|p| p.red() < 250),
                "{kind}"
            );
            assert!(render(&xml.replace("id=\"7\"", "id=\"8\""), &theme, false).is_none());
        }
    }

    #[test]
    fn chart_palette_keeps_explicit_theme_references() {
        let base = Theme::new(None);
        let custom = base
            .with_palette(
                r#"<colorStyle><srgbClr val="010203"/><schemeClr val="accent1"/></colorStyle>"#,
            )
            .unwrap();
        assert_eq!(custom.accent(0), [1, 2, 3]);
        assert_eq!(custom.accent(1), base.accent(0));
    }
    #[test]
    fn camera_and_map_change_the_rendered_pixels() {
        let theme = Theme::new(None);
        let xml = format!(
            r#"<chart><view3D><rotY val="20"/></view3D><plotArea><bar3DChart><ser><val>{CACHE}</val></ser></bar3DChart></plotArea></chart>"#
        );
        assert_ne!(
            pixels(&xml, &theme).data(),
            pixels(&xml.replace("20", "65"), &theme).data()
        );
        let map = r#"<chartSpace><chartData><data id="1"><strDim type="cat"><lvl><pt idx="0">Россия</pt><pt idx="1">CN</pt></lvl></strDim><numDim type="val"><lvl><pt idx="0">3</pt><pt idx="1">9</pt></lvl></numDim></data></chartData><chart><plotArea><series layoutId="regionMap"><dataId val="1"/></series></plotArea></chart></chartSpace>"#;
        assert_ne!(
            pixels(map, &theme).data(),
            pixels(&map.replace("Россия", "Italy"), &theme).data()
        );
        assert!(render(
            &map.replace("Россия", "?").replace("CN", "?"),
            &theme,
            false
        )
        .is_none());
    }

    #[test]
    fn invalid_points_and_empty_data_do_not_create_a_plot() {
        let theme = Theme::new(None);
        for data in [
            r#"<pt idx="999999"><v>1</v></pt>"#,
            r#"<pt idx="0"><v>inf</v></pt>"#,
            "<f>Sheet!B2</f>",
        ] {
            assert!(render(
                &format!("<barChart><ser><val>{data}</val></ser></barChart>"),
                &theme,
                false
            )
            .is_none());
        }
    }
}

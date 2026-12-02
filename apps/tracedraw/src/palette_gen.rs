//! The Palette Generator panel's work (#4564): a palette of 3 to 10
//! colours worked out from a base colour by a harmony rule, colours
//! locked to keep them while the rest are generated again (Space or
//! Generate picks a new harmonious palette at random), the whole
//! palette's hue, saturation and lightness moved together (which keeps
//! the harmony) or one colour changed alone, and a gallery of saved
//! palettes with names, tags and collections, kept between sessions.
//!
//! A palette goes to the drawing in several ways: onto the selected
//! objects (the lightest colour on the largest object, the darkest on
//! text, the others in between), into the document palette, as a palette
//! of the Palettes list, as a harmony of colour styles (objects then
//! follow a later change), or to a palette file (.gpl, .ase, .tdpal) or
//! a list of hex values on the clipboard. See
//! `docs/behavior/palette-generator.md`.

use crate::app::App;
use crate::i18n::tr;
use serde::{Deserialize, Serialize};
use tracedraw_core::{Color, Command, ShapeKind};

/// The fewest and most colours of a palette.
pub const MIN_COLORS: usize = 3;
pub const MAX_COLORS: usize = 10;

/// The rules a palette is worked out by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    Monochromatic,
    #[default]
    Analogous,
    Complementary,
    SplitComplementary,
    Triadic,
    /// Two complementary pairs 60° apart (a rectangle on the wheel).
    TetradicRectangle,
    /// Four hues 90° apart.
    TetradicSquare,
    /// Two neighbouring hues and their complements.
    DoubleComplementary,
}

impl Rule {
    pub const ALL: [Rule; 8] = [
        Rule::Monochromatic,
        Rule::Analogous,
        Rule::Complementary,
        Rule::SplitComplementary,
        Rule::Triadic,
        Rule::TetradicRectangle,
        Rule::TetradicSquare,
        Rule::DoubleComplementary,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Rule::Monochromatic => "harmony.monochromatic",
            Rule::Analogous => "harmony.analogous",
            Rule::Complementary => "harmony.complementary",
            Rule::SplitComplementary => "harmony.split_complementary",
            Rule::Triadic => "harmony.triadic",
            Rule::TetradicRectangle => "palgen.rule_rectangle",
            Rule::TetradicSquare => "palgen.rule_square",
            Rule::DoubleComplementary => "palgen.rule_double",
        }
    }

    /// The hue turns of the rule's main colours from the base, degrees.
    fn hues(self) -> &'static [f64] {
        match self {
            Rule::Monochromatic => &[0.0],
            Rule::Analogous => &[0.0, -30.0, 30.0, -60.0, 60.0],
            Rule::Complementary => &[0.0, 180.0],
            Rule::SplitComplementary => &[0.0, 150.0, 210.0],
            Rule::Triadic => &[0.0, 120.0, 240.0],
            Rule::TetradicRectangle => &[0.0, 60.0, 180.0, 240.0],
            Rule::TetradicSquare => &[0.0, 90.0, 180.0, 270.0],
            Rule::DoubleComplementary => &[0.0, 30.0, 180.0, 210.0],
        }
    }
}

/// HSL of a colour: hue 0..360, saturation and lightness 0..1.
pub fn to_hsl(c: Color) -> (f64, f64, f64) {
    let [r, g, b] = c.to_rgb_f32();
    let (r, g, b) = (f64::from(r), f64::from(g), f64::from(b));
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) / 2.0;
    let d = max - min;
    if d < 1e-9 {
        return (0.0, 0.0, l);
    }
    let s = d / (1.0 - (2.0 * l - 1.0).abs()).max(1e-9);
    let h = if max == r {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h.rem_euclid(360.0), s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

/// The RGB colour of an HSL triple.
pub fn from_hsl(h: f64, s: f64, l: f64) -> Color {
    let h = h.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let l = l.clamp(0.0, 1.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    Color::Rgb {
        r: (r + m) as f32,
        g: (g + m) as f32,
        b: (b + m) as f32,
    }
}

/// The palette of `n` colours (3 to 10) rule `rule` makes from `base`.
/// The rule's hues come first (the base first of all); more colours are
/// lighter and darker steps of them, so every colour keeps to the
/// rule's hues.
pub fn generate(base: Color, rule: Rule, n: usize) -> Vec<Color> {
    let n = n.clamp(MIN_COLORS, MAX_COLORS);
    let (h, s, l) = to_hsl(base);
    if rule == Rule::Monochromatic {
        // Lightness steps round the base's, from dark to light, with the
        // base itself among them.
        let lo = (l - 0.35).max(0.08);
        let hi = (l + 0.35).min(0.95);
        let mut out: Vec<Color> = (0..n)
            .map(|i| {
                let t = i as f64 / (n - 1) as f64;
                let li = lo + (hi - lo) * t;
                // Lighter steps a little less saturated, as tints are.
                from_hsl(h, (s * (1.0 - 0.3 * t)).clamp(0.0, 1.0), li)
            })
            .collect();
        let nearest = (0..n)
            .min_by(|a, b| {
                let la = to_hsl(out[*a]).2;
                let lb = to_hsl(out[*b]).2;
                (la - l).abs().total_cmp(&(lb - l).abs())
            })
            .unwrap_or(0);
        out[nearest] = base;
        return out;
    }
    let hues = rule.hues();
    let mut out = Vec::with_capacity(n);
    // Steps of lightness for the second, third ... round of hues.
    let steps = [0.0, 0.22, -0.22, 0.38, -0.38];
    'outer: for (round, dl) in steps.iter().enumerate() {
        for (k, dh) in hues.iter().enumerate() {
            if out.len() >= n {
                break 'outer;
            }
            if round == 0 && k == 0 {
                out.push(base);
                continue;
            }
            let li = (l + dl).clamp(0.08, 0.95);
            // The later rounds soften the saturation a little.
            let si = (s * (1.0 - 0.15 * round as f64)).clamp(0.0, 1.0);
            out.push(from_hsl(h + dh, si, li));
        }
    }
    out
}

/// A random number source for Generate (splitmix64).
fn next(seed: &mut u64) -> f64 {
    *seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 11) as f64 / (1u64 << 53) as f64
}

/// A saved palette of the gallery.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SavedPalette {
    pub name: String,
    pub tags: Vec<String>,
    /// The collection (project) it is filed under; empty for none.
    pub collection: String,
    pub colors: Vec<Color>,
}

/// The generator's state while TraceDraw runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Generator {
    pub base: Color,
    pub rule: Rule,
    pub count: usize,
    /// The palette shown, `count` colours.
    pub colors: Vec<Color>,
    /// Colours kept as they are when the palette is generated again.
    pub locked: Vec<bool>,
    /// The colour chosen for its own sliders.
    pub current: usize,
    /// The colour model the palette is handed to the drawing in: "RGB",
    /// "CMYK", "HSL", "Lab".
    pub model: &'static str,
    pub seed: u64,
    /// The name and tags typed for Save, and the gallery's filter.
    pub name: String,
    pub tags: String,
    pub collection: String,
    pub filter: String,
    /// The hex list typed or pasted for Import.
    pub hex_text: String,
}

impl Default for Generator {
    fn default() -> Self {
        let base = Color::rgb8(0x2A, 0x9D, 0x8F);
        let rule = Rule::Analogous;
        let count = 5;
        Generator {
            base,
            rule,
            count,
            colors: generate(base, rule, count),
            locked: vec![false; count],
            current: 0,
            model: "RGB",
            seed: 0x5EED,
            name: String::new(),
            tags: String::new(),
            collection: String::new(),
            filter: String::new(),
            hex_text: String::new(),
        }
    }
}

impl Generator {
    /// The palette worked out again from the base and rule; locked
    /// colours stay.
    pub fn regenerate(&mut self) {
        self.count = self.count.clamp(MIN_COLORS, MAX_COLORS);
        let fresh = generate(self.base, self.rule, self.count);
        self.locked.resize(self.count, false);
        let out = fresh
            .iter()
            .enumerate()
            .map(|(i, f)| match (self.locked[i], self.colors.get(i)) {
                (true, Some(c)) => *c,
                _ => *f,
            })
            .collect();
        self.colors = out;
        self.current = self.current.min(self.count - 1);
    }

    /// Generate (Space): a new base colour and rule picked at random (a
    /// locked colour, if any, gives the base), the unlocked colours made
    /// again.
    pub fn shuffle(&mut self) {
        let locked_base = (0..self.colors.len()).find(|i| self.locked.get(*i) == Some(&true));
        self.rule = Rule::ALL[(next(&mut self.seed) * Rule::ALL.len() as f64) as usize % Rule::ALL.len()];
        self.base = match locked_base {
            Some(i) => self.colors[i],
            None => {
                let h = next(&mut self.seed) * 360.0;
                let s = 0.45 + 0.4 * next(&mut self.seed);
                let l = 0.38 + 0.27 * next(&mut self.seed);
                from_hsl(h, s, l)
            }
        };
        // The locked base keeps its place; the rest follow the rule.
        let fresh = generate(self.base, self.rule, self.count);
        let mut pool = fresh.into_iter();
        if locked_base.is_some() {
            pool.next();
        }
        let mut out = Vec::with_capacity(self.count);
        for i in 0..self.count {
            if self.locked.get(i) == Some(&true) {
                out.push(self.colors[i]);
            } else {
                out.push(pool.next().unwrap_or(self.base));
            }
        }
        self.colors = out;
    }

    /// The palette's hue turned by `dh` degrees and its saturation and
    /// lightness moved by `ds` and `dl` (-1 to 1), every colour alike, so
    /// the harmony stays; locked colours too, as they belong to it.
    pub fn adjust_all(&mut self, dh: f64, ds: f64, dl: f64) {
        for c in &mut self.colors {
            let (h, s, l) = to_hsl(*c);
            *c = from_hsl(h + dh, s + ds, l + dl);
        }
        let (h, s, l) = to_hsl(self.base);
        self.base = from_hsl(h + dh, s + ds, l + dl);
    }

    /// The colours in the chosen model.
    pub fn output(&self) -> Vec<Color> {
        self.colors.iter().map(|c| c.convert_to(self.model)).collect()
    }

    /// The colours as hex values, one per line.
    pub fn hex_list(&self) -> String {
        self.colors.iter().map(|c| c.to_hex()).collect::<Vec<_>>().join("\n")
    }

    /// Load colours from a list of hex values (any separators); false
    /// when it holds none.
    pub fn load_hex(&mut self, text: &str) -> bool {
        let colors: Vec<Color> = text
            .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .filter_map(|w| Color::from_hex(w.trim().trim_start_matches('#')).or_else(|| Color::from_hex(w.trim())))
            .take(MAX_COLORS)
            .collect();
        if colors.is_empty() {
            return false;
        }
        self.load(&colors);
        true
    }

    /// Show `colors` (a saved palette) in the generator.
    pub fn load(&mut self, colors: &[Color]) {
        let colors: Vec<Color> = colors.iter().take(MAX_COLORS).copied().collect();
        if colors.is_empty() {
            return;
        }
        self.base = colors[0];
        self.count = colors.len().max(MIN_COLORS);
        let mut c = colors;
        while c.len() < self.count {
            let last = *c.last().unwrap_or(&self.base);
            let (h, s, l) = to_hsl(last);
            c.push(from_hsl(h, s, (l + 0.2).min(0.95)));
        }
        self.colors = c;
        self.locked = vec![false; self.count];
        self.current = 0;
    }
}

/// The gallery's palettes `filter` (a word of the name, a tag or the
/// collection, any case) lets through, with their places.
pub fn filtered<'a>(saved: &'a [SavedPalette], filter: &str) -> Vec<(usize, &'a SavedPalette)> {
    let f = filter.trim().to_lowercase();
    saved
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            f.is_empty()
                || p.name.to_lowercase().contains(&f)
                || p.collection.to_lowercase().contains(&f)
                || p.tags.iter().any(|t| t.to_lowercase().contains(&f))
        })
        .collect()
}

/// Which colour of `colors` each object gets (#4564): the objects, text
/// apart, largest first, take the colours lightest first; text takes the
/// darkest. Returns the colour's place for each object, in order.
pub fn assign(colors: &[Color], objects: &[(f64, bool)]) -> Vec<usize> {
    if colors.is_empty() {
        return Vec::new();
    }
    let mut by_light: Vec<usize> = (0..colors.len()).collect();
    by_light.sort_by(|a, b| to_hsl(colors[*b]).2.total_cmp(&to_hsl(colors[*a]).2));
    let darkest = *by_light.last().unwrap_or(&0);
    let mut order: Vec<usize> = (0..objects.len()).filter(|i| !objects[*i].1).collect();
    order.sort_by(|a, b| objects[*b].0.total_cmp(&objects[*a].0));
    let mut out = vec![darkest; objects.len()];
    // The darkest is for text when there is any: the shapes cycle through
    // the others.
    let any_text = objects.iter().any(|o| o.1);
    let pool: Vec<usize> = if any_text && by_light.len() > 1 {
        by_light[..by_light.len() - 1].to_vec()
    } else {
        by_light.clone()
    };
    for (k, i) in order.into_iter().enumerate() {
        out[i] = pool[k % pool.len()];
    }
    out
}

impl App {
    /// Apply to Selection: the palette's colours as fills of the selected
    /// objects (see [`assign`]), one undo step. False with nothing
    /// selected.
    pub fn apply_palette_to_selection(&mut self, colors: &[Color]) -> bool {
        let shapes = self.selected_shapes();
        if shapes.is_empty() || colors.is_empty() {
            return false;
        }
        let objects: Vec<(f64, bool)> = shapes
            .iter()
            .map(|s| {
                let b = tracedraw_core::geometry::Shape::bounding_box(&s.page_path());
                (b.area().abs(), matches!(s.kind, ShapeKind::Text { .. }))
            })
            .collect();
        let pick = assign(colors, &objects);
        let cmds: Vec<Command> = shapes
            .iter()
            .zip(pick)
            .map(|(s, k)| Command::SetFill {
                shapes: vec![s.id],
                fill: tracedraw_core::Fill::Solid(colors[k]),
            })
            .collect();
        if let Err(e) = self.engine.run_batch("Apply Palette", &cmds) {
            self.status = e.to_string();
            return false;
        }
        true
    }

    /// The palette's colours added to the document palette, one step.
    pub fn palette_to_document(&mut self, colors: &[Color]) {
        let mut all = self.doc().palette.clone();
        for c in colors {
            if !all.contains(c) {
                all.push(*c);
            }
        }
        if all != self.doc().palette {
            self.run(Command::SetDocumentPalette { colors: all });
        }
    }

    /// The palette as a palette of the Palettes list (My Palettes), named
    /// `name`; its index.
    pub fn palette_as_user_palette(&mut self, name: &str, colors: &[Color]) -> Option<usize> {
        let i = self.new_palette(name)?;
        let named: Vec<(String, Color)> = colors.iter().map(|c| (c.to_hex(), *c)).collect();
        self.set_palette_colors(i, named);
        Some(i)
    }

    /// The palette as a harmony of colour styles named `name`: objects
    /// filled with a style follow later changes to it. One step.
    pub fn palette_as_color_styles(&mut self, name: &str, colors: &[Color]) {
        let mut styles = self.doc().color_styles.clone();
        let taken: Vec<String> = crate::color_styles::harmonies(&styles);
        let wanted = if name.trim().is_empty() {
            tr("docker.palette_generator")
        } else {
            name.trim().to_string()
        };
        let harmony = if taken.contains(&wanted) {
            crate::color_styles::fresh_name(&wanted, &taken)
        } else {
            wanted
        };
        let mut names: Vec<String> = styles.iter().map(|s| s.name.clone()).collect();
        for (k, c) in colors.iter().enumerate() {
            let n = crate::color_styles::fresh_name(&format!("{harmony} {}", k + 1), &names);
            names.push(n.clone());
            styles.push(tracedraw_core::document::ColorStyle {
                name: n,
                color: *c,
                harmony: Some(harmony.clone()),
            });
        }
        self.run(Command::SetColorStyles { styles });
    }

    /// Save the generator's palette to the gallery (a palette of the same
    /// name is replaced), kept between sessions.
    pub fn save_generated_palette(&mut self, g: &Generator) {
        let name = if g.name.trim().is_empty() {
            let taken: Vec<String> = self.settings.saved_palettes.iter().map(|p| p.name.clone()).collect();
            crate::color_styles::fresh_name(&tr("palgen.default_name"), &taken)
        } else {
            g.name.trim().to_string()
        };
        let p = SavedPalette {
            name: name.clone(),
            tags: g
                .tags
                .split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect(),
            collection: g.collection.trim().to_string(),
            colors: g.colors.clone(),
        };
        match self.settings.saved_palettes.iter().position(|q| q.name == name) {
            Some(i) => self.settings.saved_palettes[i] = p,
            None => self.settings.saved_palettes.push(p),
        }
        self.status = crate::i18n::trf("status.palette_saved", &[("name", &name)]);
    }

    /// Write `colors` as a palette file (by its extension: .gpl, .ase,
    /// .tdpal, .xml).
    pub fn export_generated_palette(&mut self, name: &str, colors: &[Color]) {
        let pal = crate::palette::Palette {
            name: if name.trim().is_empty() { tr("palgen.default_name") } else { name.trim().to_string() },
            key: "",
            colors: colors.iter().map(|c| (c.to_hex(), *c)).collect(),
            builtin: false,
            path: None,
        };
        let label = |ext: &str| crate::palette::filter_label(&tr("file.palettes"), &[ext]);
        crate::files::Dialog::new()
            .add_filter(label("gpl"), &["gpl"])
            .add_filter(label("ase"), &["ase"])
            .add_filter(label("tdpal"), &["tdpal"])
            .set_file_name(format!("{}.gpl", pal.name))
            .save_file(self, move |app, path| {
                if let Err(e) = crate::palette::save_palette(&pal, &path) {
                    app.status = e;
                }
            });
    }

    /// Open a palette file into the generator (its first ten colours).
    pub fn import_palette_file(&mut self) {
        crate::files::Dialog::new()
            .add_filter(
                crate::palette::filter_label(&tr("file.palettes"), crate::palette::PALETTE_EXTENSIONS),
                crate::palette::PALETTE_EXTENSIONS,
            )
            .pick_file(self, |app, path| match crate::palette::load_palette(&path) {
                Ok(p) => {
                    let colors: Vec<Color> = p.colors.iter().map(|(_, c)| *c).collect();
                    app.palette_gen.load(&colors);
                    app.palette_gen.name = p.name;
                }
                Err(e) => app.status = e,
            });
    }

    /// The ids of the selected objects, for tests.
    #[cfg(test)]
    fn sel_ids(&self) -> Vec<tracedraw_core::ShapeId> {
        self.selection.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hue_of(c: Color) -> f64 {
        to_hsl(c).0
    }

    fn near(a: f64, b: f64) -> bool {
        let d = (a - b).rem_euclid(360.0);
        d.min(360.0 - d) < 1.0
    }

    #[test]
    fn hsl_round_trips() {
        for c in [
            Color::rgb8(255, 0, 0),
            Color::rgb8(42, 157, 143),
            Color::rgb8(233, 196, 106),
            Color::rgb8(10, 10, 10),
        ] {
            let (h, s, l) = to_hsl(c);
            let back = from_hsl(h, s, l).to_rgb8();
            let want = c.to_rgb8();
            for k in 0..3 {
                assert!((i32::from(back[k]) - i32::from(want[k])).abs() <= 1, "{c:?}");
            }
        }
    }

    /// Each rule keeps to its hues: the base first, then the rule's
    /// turns; more colours are lighter and darker steps of them.
    #[test]
    fn rules_keep_to_their_hues() {
        let base = from_hsl(200.0, 0.7, 0.5);
        let tri = generate(base, Rule::Triadic, 6);
        assert_eq!(tri.len(), 6);
        assert_eq!(tri[0], base);
        assert!(near(hue_of(tri[1]), 320.0) && near(hue_of(tri[2]), 80.0));
        // The second round: the same hues, lighter.
        assert!(near(hue_of(tri[3]), 200.0));
        assert!(to_hsl(tri[3]).2 > to_hsl(tri[0]).2);
        let sq = generate(base, Rule::TetradicSquare, 4);
        let hues: Vec<f64> = sq.iter().map(|c| hue_of(*c)).collect();
        for (h, want) in hues.iter().zip([200.0, 290.0, 20.0, 110.0]) {
            assert!(near(*h, want), "{hues:?}");
        }
        let mono = generate(base, Rule::Monochromatic, 5);
        assert!(mono.contains(&base));
        assert!(mono.iter().all(|c| to_hsl(*c).1 < 0.05 || near(hue_of(*c), 200.0)));
        let l: Vec<f64> = mono.iter().map(|c| to_hsl(*c).2).collect();
        assert!(l.first() < l.last(), "dark to light: {l:?}");
        for rule in Rule::ALL {
            for n in [3, 5, 10] {
                assert_eq!(generate(base, rule, n).len(), n);
            }
        }
    }

    /// Locked colours stay through Generate; the rest change, and the
    /// same seed gives the same palettes.
    #[test]
    fn locked_colours_stay_when_generated_again() {
        let mut g = Generator::default();
        g.locked[2] = true;
        let kept = g.colors[2];
        let before = g.colors.clone();
        g.shuffle();
        assert_eq!(g.colors[2], kept);
        assert_ne!(g.colors, before);
        let mut a = Generator::default();
        let mut b = Generator::default();
        a.shuffle();
        b.shuffle();
        assert_eq!(a.colors, b.colors);
        // Moving the whole palette keeps the hue differences.
        let mut g = Generator::default();
        g.rule = Rule::Triadic;
        g.regenerate();
        let d0 = (hue_of(g.colors[1]) - hue_of(g.colors[0])).rem_euclid(360.0);
        g.adjust_all(40.0, 0.0, 0.0);
        let d1 = (hue_of(g.colors[1]) - hue_of(g.colors[0])).rem_euclid(360.0);
        assert!((d0 - d1).abs() < 1.0, "{d0} {d1}");
    }

    #[test]
    fn hex_lists_and_the_gallery_filter() {
        let mut g = Generator::default();
        assert!(g.load_hex("#264653, 2a9d8f; E9C46A\nf4a261 #e76f51 nonsense"));
        assert_eq!(g.count, 5);
        assert_eq!(g.colors[0].to_rgb8(), [0x26, 0x46, 0x53]);
        assert!(!g.load_hex("no colours here"));
        let text = g.hex_list();
        let mut h = Generator::default();
        assert!(h.load_hex(&text));
        assert_eq!(h.colors, g.colors);
        let saved = vec![
            SavedPalette {
                name: "Beach".into(),
                tags: vec!["summer".into()],
                collection: "Brand A".into(),
                colors: g.colors.clone(),
            },
            SavedPalette {
                name: "Forest".into(),
                ..Default::default()
            },
        ];
        assert_eq!(filtered(&saved, "").len(), 2);
        assert_eq!(filtered(&saved, "SUMMER")[0].0, 0);
        assert_eq!(filtered(&saved, "brand")[0].0, 0);
        assert_eq!(filtered(&saved, "for")[0].0, 1);
    }

    /// Apply to Selection: the largest object gets the lightest colour,
    /// text the darkest; one undo step. The gallery keeps saved palettes
    /// in the settings; the document palette and colour styles take
    /// them.
    #[test]
    fn a_palette_goes_onto_the_selection_and_the_document() {
        let colors = vec![
            Color::rgb8(20, 20, 20),
            Color::rgb8(240, 240, 240),
            Color::rgb8(120, 60, 60),
        ];
        assert_eq!(assign(&colors, &[(1.0, false), (100.0, false), (5.0, true)]), vec![2, 1, 0]);
        let mut app = App::headless();
        let layer = app.active_layer().expect("layer");
        let mut ids = Vec::new();
        for (w, h) in [(100.0, 100.0), (10.0, 10.0)] {
            let id = app.engine.new_shape_id();
            let shape = tracedraw_core::Shape::new(
                id,
                ShapeKind::Rect {
                    rect: tracedraw_core::geometry::Rect::new(0.0, 0.0, w, h),
                    radius: 0.0,
                    corners: None,
                },
            );
            app.run(Command::AddShape { layer, shape });
            ids.push(id);
        }
        app.select(ids.clone());
        assert_eq!(app.sel_ids().len(), 2);
        let before = app.engine.history_labels().0.len();
        assert!(app.apply_palette_to_selection(&colors));
        assert_eq!(app.engine.history_labels().0.len(), before + 1);
        let fill = |app: &App, id| app.doc().find_shape(id).expect("s").fill.clone();
        assert_eq!(fill(&app, ids[0]), tracedraw_core::Fill::Solid(colors[1]));
        assert_eq!(fill(&app, ids[1]), tracedraw_core::Fill::Solid(colors[2]));
        app.palette_to_document(&colors);
        assert!(colors.iter().all(|c| app.doc().palette.contains(c)));
        app.palette_as_color_styles("Sea", &colors);
        let st = &app.doc().color_styles;
        assert_eq!(st.iter().filter(|s| s.harmony.as_deref() == Some("Sea")).count(), 3);
        let mut g = Generator::default();
        g.name = "Mine".into();
        g.tags = "a, b".into();
        app.save_generated_palette(&g);
        app.save_generated_palette(&g);
        assert_eq!(app.settings.saved_palettes.len(), 1, "the same name is replaced");
        assert_eq!(app.settings.saved_palettes[0].tags, vec!["a".to_string(), "b".to_string()]);
        let i = app.palette_as_user_palette("Gen", &colors).expect("palette");
        assert_eq!(app.palettes[i].colors.len(), 3);
    }
}

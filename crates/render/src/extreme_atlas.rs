//! Optional GPU text for translated, single-face labels.
use std::{collections::HashMap, sync::Arc};
use tracedraw_core::document::text_outline::GlyphLayout;
use vello_extreme::{
    Resources, Scene,
    kurbo::Affine,
    peniko::{Blob, FontData},
};

pub(super) struct Run {
    font: FontData,
    size: f32,
    positions: Vec<glifo::Glyph>,
}

type Fonts = HashMap<usize, Blob<u8>>;

fn run(layout: GlyphLayout, fonts: &mut Fonts) -> Option<Run> {
    let first = layout.glyphs.first()?;
    let [size, ..] = first.transform.as_coeffs();
    if !layout.rest.elements().is_empty() || !(0.01..=1000.).contains(&size) {
        return None;
    }
    let mut positions = Vec::with_capacity(layout.glyphs.len());
    for g in &layout.glyphs {
        let [a, b, c, d, x, y] = g.transform.as_coeffs();
        if !g.exact
            || g.glyph_id == 0
            || !g.font.coords.is_empty()
            || g.font.index != first.font.index
            || !Arc::ptr_eq(&g.font.data, &first.font.data)
            || [a, b, c, d] != [size, 0., 0., size]
            || !(x.abs() < 100000. && y.abs() < 100000.)
        {
            return None;
        }
        positions.push(glifo::Glyph {
            id: g.glyph_id.into(),
            x: x as f32,
            y: -y as f32,
        });
    }
    let data = &first.font.data;
    let blob = fonts
        .entry(Arc::as_ptr(data) as usize)
        .or_insert_with(|| Blob::new(data.clone()));
    Some(Run {
        font: FontData::new(blob.clone(), first.font.index),
        size: size as f32,
        positions,
    })
}

#[derive(Default)]
pub(super) struct Labels {
    fonts: Fonts,
    runs: HashMap<usize, Option<Arc<Run>>>,
    eligible: usize,
}

impl Labels {
    // The command index owns the same immutable Arc paths for this scene's lifetime.
    pub(super) fn insert(&mut self, cmd: &vello_extreme::Cmd, layout: GlyphLayout) -> Option<Arc<Run>> {
        let key = std::ptr::from_ref(cmd.path()) as usize;
        self.runs.entry(key).or_insert_with(|| {
            let result = run(layout, &mut self.fonts);
            self.eligible += usize::from(result.is_some());
            result.map(Arc::new)
        }).clone()
    }

    pub(super) fn reuse(&mut self, cmd: &vello_extreme::Cmd, run: Arc<Run>) {
        let key = std::ptr::from_ref(cmd.path()) as usize;
        if self.runs.insert(key, Some(run)).is_none() {
            self.eligible += 1;
        }
    }

    pub(super) fn active(&self) -> bool {
        self.eligible != 0
    }

    pub(super) fn get(&self, cmd: &vello_extreme::Cmd) -> Option<&Run> {
        self.runs
            .get(&(std::ptr::from_ref(cmd.path()) as usize))?
            .as_deref()
    }
}

impl Run {
    pub(super) fn draw(&self, scene: &mut Scene, resources: &mut Resources, at: Affine) -> bool {
        scene.set_transform(at * Affine::scale_non_uniform(1., -1.));
        scene
            .glyph_run(resources, &self.font)
            .font_size(self.size)
            .hint(false)
            .atlas_cache(true)
            .fill_glyphs(self.positions.iter().copied())
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracedraw_core::document::text_outline::{GlyphFont, PlacedGlyph};
    #[test]
    fn layout_preserves_baselines_and_rejects_synthetic_or_transformed_letters() {
        let mut layout = GlyphLayout::default();
        layout.glyphs.push(PlacedGlyph {
            font: GlyphFont {
                data: Arc::new(vec![]),
                index: 0,
                coords: vec![],
            },
            glyph_id: 17,
            transform: tracedraw_core::geometry::Affine::new([4., 0., 0., 4., 2., -3.]),
            text: String::new(),
            span: 0,
            char_idx: 0,
            path: Default::default(),
            exact: true,
        });
        let mut fonts = Fonts::default();
        let a = run(layout.clone(), &mut fonts).unwrap();
        let b = run(layout.clone(), &mut fonts).unwrap();
        assert_eq!(a.font.data.id(), b.font.data.id());
        assert_eq!(
            a.positions,
            [glifo::Glyph {
                id: 17,
                x: 2.,
                y: 3.
            }]
        );
        layout.glyphs[0].exact = false;
        assert!(run(layout.clone(), &mut fonts).is_none());
        layout.glyphs[0].exact = true;
        layout.glyphs[0].transform = tracedraw_core::geometry::Affine::rotate(0.5);
        assert!(run(layout, &mut fonts).is_none());
    }
}

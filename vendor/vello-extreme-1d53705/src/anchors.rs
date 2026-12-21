use crate::wgpu::{
    CommandEncoder, Device, Extent3d, Origin3d, Texture, TextureDescriptor, TextureDimension,
    TextureUsages,
};
use crate::{Camera, kurbo::Rect};
// A translation normally changes two distant footprints. Keep those separate
// through tile planning and the copy back into the saved zoom texture.
#[derive(Clone, Copy)]
pub(crate) struct Damage(Rect, Option<Rect>);
impl From<Rect> for Damage {
    fn from(r: Rect) -> Self {
        Self(r, None)
    }
}
impl Damage {
    pub(crate) fn parts(self) -> impl Iterator<Item = Rect> {
        std::iter::once(self.0).chain(self.1)
    }
    pub(crate) fn add(self, r: Rect) -> Self {
        // Keep integer copy regions disjoint. Further edits can accumulate
        // before restore. Merge conservatively instead of losing old damage.
        if let Some(b) = self.1 {
            if self.0.contains_rect(r) || b.contains_rect(r) {
                return self;
            }
            let a = self.0.union(r);
            let c = b.union(r);
            let (x, y) = if a.area() - self.0.area() <= c.area() - b.area() {
                (a, b)
            } else {
                (self.0, c)
            };
            return Damage::from(x).add(y);
        }
        if self.0.intersect(r).area() > 0. {
            Self(self.0.union(r), None)
        } else {
            Self(self.0, Some(r))
        }
    }
    fn shifted(self, v: crate::kurbo::Vec2) -> Self {
        Self(self.0 + v, self.1.map(|r| r + v))
    }
}
#[test]
fn distant_damage_preserves_the_gap_and_accumulates_later_edits() {
    let a = Rect::new(0., 0., 100., 100.);
    let b = Rect::new(3000., 0., 3100., 100.);
    let d = Damage::from(a).add(b);
    assert_eq!(score(a.union(b), Some(d)), 290000);
    let c = Rect::new(3010., 10., 3110., 110.);
    let next = d.add(c);
    for r in [a, b, c] {
        assert!(next.parts().any(|p| p.contains_rect(r)));
    }
}

struct Entry {
    camera: Camera,
    tex: Texture,
    dirty: Option<Damage>,
}
pub struct Anchors {
    list: Vec<Entry>,
    cap: usize,
}
#[derive(Clone, Copy)]
pub struct Region {
    pub area: Rect,
    pub(crate) damage: Option<Damage>,
}

fn overlap(a: Camera, b: Camera, w: f64, h: f64) -> Option<Rect> {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    if a.zoom != b.zoom || dx.fract() != 0. || dy.fract() != 0. || dx.abs() >= w || dy.abs() >= h {
        return None;
    }
    Some(Rect::new(
        dx.max(0.),
        dy.max(0.),
        (w + dx).min(w),
        (h + dy).min(h),
    ))
}
fn score(area: Rect, damage: Option<Damage>) -> u64 {
    let lost = damage
        .into_iter()
        .flat_map(Damage::parts)
        .map(|r| r.intersect(area).area())
        .sum::<f64>();
    (area.area() - lost) as u64
}
// Keep the wide overview through long zoom-in sequences while retaining
// two recent detail views. Never pin an arbitrary pan at the same zoom.
fn eviction(mut zooms: impl ExactSizeIterator<Item = f64>, incoming: f64) -> usize {
    let Some(first) = zooms.next() else { return 0 };
    usize::from(zooms.len() >= 2 && first < incoming && zooms.all(|z| first < z))
}
fn patch_bounds(r: Rect, w: u32, h: u32) -> Rect {
    Rect::new(r.x0.floor(), r.y0.floor(), r.x1.ceil(), r.y1.ceil()).intersect(Rect::new(
        0.,
        0.,
        w.into(),
        h.into(),
    ))
}

impl Anchors {
    // After an exact restore the tile pass replaces only the dirty pixels.
    // Patch the selected anchor in the same command buffer, in queue order.
    pub(super) fn patch(&mut self, e: &mut CommandEncoder, t: &Texture, c: Camera) -> bool {
        let Some(a) = self.list.last_mut().filter(|a| a.camera == c) else {
            return false;
        };
        let Some(dirty) = a.dirty.take() else {
            return false;
        };
        for r in dirty.parts() {
            let r = patch_bounds(r, t.width(), t.height());
            if r.area() > 0. {
                let mut src = t.as_image_copy();
                let mut dst = a.tex.as_image_copy();
                src.origin = Origin3d {
                    x: r.x0 as u32,
                    y: r.y0 as u32,
                    z: 0,
                };
                dst.origin = src.origin;
                e.copy_texture_to_texture(
                    src,
                    dst,
                    Extent3d {
                        width: r.width() as u32,
                        height: r.height() as u32,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        true
    }
    #[cfg(feature = "wgpu30")]
    pub fn retain_current(&mut self) {
        let old = self.list.len().saturating_sub(1);
        self.list.drain(..old);
    }

    pub fn current(&self) -> Option<&Texture> {
        self.list.last().map(|a| &a.tex)
    }
    pub fn new(cap: usize) -> Self {
        Self {
            list: Vec::new(),
            cap,
        }
    }
    pub fn clear(&mut self) {
        self.list.clear()
    }
    pub fn damage(&mut self, world: Rect) {
        for a in &mut self.list {
            let r = a.camera.project(world).intersect(Rect::new(
                0.,
                0.,
                a.tex.width() as f64,
                a.tex.height() as f64,
            ));
            if r.area() > 0. {
                let r = patch_bounds(r, a.tex.width(), a.tex.height());
                a.dirty = Some(a.dirty.map_or(Damage::from(r), |old| old.add(r)));
            }
        }
    }
    // Called only after select failed. Report the furthest matching stage.
    pub(super) fn miss_reason(&self, b: Camera) -> &'static str {
        let mut reason = if self.list.is_empty() {
            "empty"
        } else {
            "zoom"
        };
        for a in &self.list {
            if a.camera.zoom == b.zoom {
                if (b.x - a.camera.x).fract() == 0. && (b.y - a.camera.y).fract() == 0. {
                    return "no_overlap";
                }
                reason = "phase";
            }
        }
        reason
    }

    pub fn select(&mut self, t: &Texture, b: Camera) -> Option<Region> {
        let (i, r) = self
            .list
            .iter()
            .enumerate()
            .filter_map(|(i, a)| {
                let area = overlap(a.camera, b, t.width().into(), t.height().into())?;
                let damage = a.dirty.map(|d| {
                    d.shifted(crate::kurbo::Vec2::new(b.x - a.camera.x, b.y - a.camera.y))
                });
                Some((i, Region { area, damage }))
            })
            .max_by_key(|(_, r)| score(r.area, r.damage))?;
        let v = self.list.remove(i);
        self.list.push(v);
        Some(r)
    }
    pub fn restore(&self, e: &mut CommandEncoder, t: &Texture, c: Camera, r: Region) {
        if let Some(a) = self.list.last() {
            let mut src = a.tex.as_image_copy();
            let mut dst = t.as_image_copy();
            src.origin = Origin3d {
                x: (a.camera.x - c.x).max(0.) as u32,
                y: (a.camera.y - c.y).max(0.) as u32,
                z: 0,
            };
            dst.origin = Origin3d {
                x: r.area.x0 as u32,
                y: r.area.y0 as u32,
                z: 0,
            };
            e.copy_texture_to_texture(
                src,
                dst,
                Extent3d {
                    width: r.area.width() as u32,
                    height: r.area.height() as u32,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
    pub fn store(&mut self, d: &Device, e: &mut CommandEncoder, t: &Texture, c: Camera) {
        if self.cap == 0 {
            return;
        }
        let tex = if let Some(i) = self.list.iter().position(|v| v.camera == c) {
            self.list.remove(i).tex
        } else if self.list.len() == self.cap {
            let i = eviction(self.list.iter().map(|a| a.camera.zoom), c.zoom);
            self.list.remove(i).tex
        } else {
            d.create_texture(&TextureDescriptor {
                label: Some("Camera anchor"),
                size: t.size(),
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: t.format(),
                usage: TextureUsages::COPY_SRC | TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        e.copy_texture_to_texture(t.as_image_copy(), tex.as_image_copy(), t.size());
        self.list.push(Entry {
            camera: c,
            dirty: None,
            tex,
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserve_overview_only_when_two_detail_slots_remain() {
        assert_eq!(eviction([0.43, 9., 44.].into_iter(), 188.), 1);
        assert_eq!(eviction([0.43, 44., 188.].into_iter(), 477.), 1);
        assert_eq!(eviction([9., 9., 9.].into_iter(), 44.), 0);
        assert_eq!(eviction([9., 44., 188.].into_iter(), 0.43), 0);
        assert_eq!(eviction([9., 44.].into_iter(), 188.), 0);
    }

    #[test]
    fn anchor_patch_rounds_out_and_clips_at_texture_edges() {
        assert_eq!(
            patch_bounds(Rect::new(-0.2, 1.7, 3.1, 9.2), 8, 8),
            Rect::new(0., 1., 4., 8.)
        );
    }

    #[test]
    fn exact_beats_near_and_far() {
        let view = Camera {
            zoom: 1.,
            x: 0.,
            y: 0.,
        };
        assert_eq!(Anchors::new(2).miss_reason(view), "empty");
        let s = |x| overlap(Camera { x, ..view }, view, 100., 80.).map(|r| score(r, None));
        assert_eq!(s(0.), Some(8000));
        assert_eq!(s(9.), Some(7280));
        assert_eq!(s(-200.), None);
        assert_eq!(s(0.25), None);
    }
}

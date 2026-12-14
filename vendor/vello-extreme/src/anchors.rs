use crate::wgpu::{
    CommandEncoder, Device, Extent3d, Origin3d, Texture, TextureDescriptor, TextureDimension,
    TextureUsages,
};
use crate::{Camera, kurbo::Rect};
struct Entry {
    camera: Camera,
    tex: Texture,
    dirty: Option<Rect>,
}
pub struct Anchors {
    list: Vec<Entry>,
    cap: usize,
}
#[derive(Clone, Copy)]
pub struct Region {
    pub area: Rect,
    pub damage: Option<Rect>,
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
fn score(area: Rect, damage: Option<Rect>) -> u64 {
    let lost = damage.map_or(0., |r| r.intersect(area).area());
    (area.area() - lost) as u64
}
impl Anchors {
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
                a.dirty = Some(a.dirty.map_or(r, |old| old.union(r)));
            }
        }
    }
    pub fn select(&mut self, t: &Texture, b: Camera) -> Option<Region> {
        let (i, r) = self
            .list
            .iter()
            .enumerate()
            .filter_map(|(i, a)| {
                let area = overlap(a.camera, b, t.width().into(), t.height().into())?;
                let damage = a
                    .dirty
                    .map(|d| d + crate::kurbo::Vec2::new(b.x - a.camera.x, b.y - a.camera.y));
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
            self.list.remove(0).tex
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
    fn exact_beats_near_and_far() {
        let view = Camera {
            zoom: 1.,
            x: 0.,
            y: 0.,
        };
        let s = |x| overlap(Camera { x, ..view }, view, 100., 80.).map(|r| score(r, None));
        assert_eq!(s(0.), Some(8000));
        assert_eq!(s(9.), Some(7280));
        assert_eq!(s(-200.), None);
        assert_eq!(s(0.25), None);
    }
}

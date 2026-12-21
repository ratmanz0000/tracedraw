use crate::backend::Raster;
use crate::wgpu::{
    CommandEncoder, Device, Extent3d, Origin3d, Queue, Texture, TextureDescriptor,
    TextureDimension, TextureUsages,
};
use crate::{Camera, Error, Scene, anchors::Region, kurbo::Rect};
use rayon::prelude::*;
const PAD: i64 = 2;
pub enum Mode<'a> {
    Draw(&'a mut CommandEncoder),
    Cached(&'a mut CommandEncoder),
    Prepare(Guard),
}
// Screen-space margins, ordered left/right and top/bottom. Translating the
// camera origin to the right uncovers the left edge of the map.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Guard {
    x: [u16; 2],
    y: [u16; 2],
}
impl Guard {
    pub fn new(radius: u16, (dx, dy): (f64, f64)) -> Self {
        let symmetric = !dx.is_finite() || !dy.is_finite() || (dx == 0. && dy == 0.);
        let axis = |v: f64| {
            if !symmetric && v == 0. {
                [radius.min(64); 2]
            } else {
                [
                    if symmetric || v > 0. { radius } else { 0 },
                    if symmetric || v < 0. { radius } else { 0 },
                ]
            }
        };
        Self {
            x: axis(dx),
            y: axis(dy),
        }
    }
    pub fn contains(self, other: Self) -> bool {
        self.x
            .into_iter()
            .chain(self.y)
            .zip(other.x.into_iter().chain(other.y))
            .all(|(a, b)| a >= b)
    }
    pub fn radius(self) -> u16 {
        self.x[0].max(self.x[1]).max(self.y[0]).max(self.y[1])
    }
}
fn guarded_span(
    origin: i64,
    length: u32,
    side: i64,
    guard: [u16; 2],
) -> std::ops::RangeInclusive<i64> {
    let [before, after] = guard.map(|n| i64::from(n).min(side));
    span(origin + before, length + (before + after) as u32, side)
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    zoom: u64,
    fx: u64,
    fy: u64,
    x: i64,
    y: i64,
}
impl Key {
    fn camera(self, s: i64) -> Camera {
        Camera {
            zoom: f64::from_bits(self.zoom),
            x: (PAD - self.x * s) as f64 + f64::from_bits(self.fx),
            y: (PAD - self.y * s) as f64 + f64::from_bits(self.fy),
        }
    }
}
struct Tile {
    key: Key,
    tex: Texture,
    age: u64,
}
pub struct Cache {
    side: i64,
    limit: usize,
    age: u64,
    tiles: Vec<Tile>,
    spare_tiles: Vec<Texture>,
    pub(super) renderer: Raster,
    pub(super) pool: Option<rayon::ThreadPool>,
}
// Both planning and recording must use identical tile phases and damage masks.
fn visit_tiles(
    c: Camera,
    (w, h): (u32, u32),
    s: i64,
    guard: Guard,
    skip: Option<Region>,
    mut visit: impl FnMut(Key, Rect),
) {
    let packing = guard.radius() > 0;
    let (ox, oy) = (c.x.floor() as i64, c.y.floor() as i64);
    let columns = guarded_span(ox, w, s, guard.x);
    for y in guarded_span(oy, h, s, guard.y) {
        for x in columns.clone() {
            let l = ox + x * s;
            let top = oy + y * s;
            // The packed texture includes entire grid cells, even on an
            // axis with zero requested margin. Clip only visible copies.
            let dest = if packing {
                Rect::new(l as f64, top as f64, (l + s) as f64, (top + s) as f64)
            } else {
                Rect::new(
                    l.max(0) as f64,
                    top.max(0) as f64,
                    (l + s).min(w as i64) as f64,
                    (top + s).min(h as i64) as f64,
                )
            };
            let Some(area) = copy_area(dest, skip) else {
                continue;
            };
            let key = Key {
                zoom: c.zoom.to_bits(),
                fx: (c.x - c.x.floor()).to_bits(),
                fy: (c.y - c.y.floor()).to_bits(),
                x,
                y,
            };
            visit(key, area);
        }
    }
}

fn coverage(
    c: Camera,
    size: (u32, u32),
    side: i64,
    region: Region,
    mut resident: impl FnMut(Key) -> bool,
) -> (usize, usize) {
    let (mut hits, mut misses) = (0, 0);
    visit_tiles(c, size, side, Guard::default(), Some(region), |key, _| {
        if resident(key) {
            hits += 1;
        } else {
            misses += 1;
        }
    });
    (hits, misses)
}

fn span(origin: i64, length: u32, side: i64) -> std::ops::RangeInclusive<i64> {
    (-origin).div_euclid(side)..=(i64::from(length) - 1 - origin).div_euclid(side)
}
// Coarse bounds for scheduling. Split partial corners only at submission.
fn copy_area(mut dest: Rect, skip: Option<Region>) -> Option<Rect> {
    let Some(r) = skip else { return Some(dest) };
    if r.damage
        .is_some_and(|d| d.parts().any(|a| a.intersect(dest).area() > 0.))
    {
        return Some(dest);
    }
    let a = r.area;
    if a.y0 <= dest.y0 && a.y1 >= dest.y1 {
        if a.x0 <= dest.x0 {
            dest.x0 = dest.x0.max(a.x1);
        } else if a.x1 >= dest.x1 {
            dest.x1 = dest.x1.min(a.x0);
        }
    } else if a.x0 <= dest.x0 && a.x1 >= dest.x1 {
        if a.y0 <= dest.y0 {
            dest.y0 = dest.y0.max(a.y1);
        } else if a.y1 >= dest.y1 {
            dest.y1 = dest.y1.min(a.y0);
        }
    }
    (dest.x0 < dest.x1 && dest.y0 < dest.y1).then_some(dest)
}
// Subtract the restored rectangle and add back only damaged pixels.
// Keep each piece disjoint, including the corner of a diagonal pan.
fn copy_pieces(dest: Rect, skip: Option<Region>, mut emit: impl FnMut(Rect)) {
    let Some(region) = skip else {
        return emit(dest);
    };
    let a = region.area.intersect(dest);
    if a.area() <= 0. {
        return emit(dest);
    }
    if dest.y0 < a.y0 {
        emit(Rect::new(dest.x0, dest.y0, dest.x1, a.y0));
    }
    if dest.y1 > a.y1 {
        emit(Rect::new(dest.x0, a.y1, dest.x1, dest.y1));
    }
    if dest.x0 < a.x0 {
        emit(Rect::new(dest.x0, a.y0, a.x0, a.y1));
    }
    if dest.x1 > a.x1 {
        emit(Rect::new(a.x1, a.y0, dest.x1, a.y1));
    }
    for d in region.damage.into_iter().flat_map(|d| d.parts()) {
        let dirty = Rect::new(d.x0.floor(), d.y0.floor(), d.x1.ceil(), d.y1.ceil()).intersect(a);
        if dirty.area() > 0. {
            emit(dirty);
        }
    }
}

// Keep GPU submission on the caller thread. A rendezvous channel lets each
// worker start its next tile as soon as the previous scene is handed off.
// At most one scene per worker plus the scene being submitted is live.
pub(super) fn pipeline<K: Copy + Send + Sync, S: Send>(
    pool: Option<&rayon::ThreadPool>,
    keys: &[K],
    build: impl Fn(&K) -> S + Sync,
    mut submit: impl FnMut(K, S) -> Result<(), Error>,
) -> Result<(), Error> {
    let Some(pool) = pool.filter(|_| keys.len() > 1) else {
        for key in keys {
            submit(*key, build(key))?;
        }
        return Ok(());
    };
    let build = &build;
    pool.in_place_scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        scope.spawn(move |_| {
            let _ = keys
                .par_iter()
                .try_for_each(|k| tx.send((*k, build(k))).map_err(|_| ()));
        });
        // Dropping rx on an error also releases workers waiting in send.
        for (key, scene) in rx {
            submit(key, scene)?;
        }
        Ok(())
    })
}
// A nearly complete exact-scale grid can outlive its full-frame anchor.
// Count each resident tile once, without encoding copies on a cold miss.
fn reusable(
    keys: impl Iterator<Item = Key>,
    c: Camera,
    side: i64,
    w: u32,
    h: u32,
    limit: usize,
) -> bool {
    let xs = span(c.x.floor() as i64, w, side);
    let ys = span(c.y.floor() as i64, h, side);
    let total = xs.clone().count() * ys.clone().count();
    if total == 0 || total > limit {
        return false;
    }
    let hits = keys
        .filter(|k| {
            k.zoom == c.zoom.to_bits()
                && k.fx == (c.x - c.x.floor()).to_bits()
                && k.fy == (c.y - c.y.floor()).to_bits()
                && xs.contains(&k.x)
                && ys.contains(&k.y)
        })
        .count();
    hits >= total - (total / 4).min(2)
}

// Spare textures count against the existing tile limit. Retain at most
// one quarter of the slots, capped by the actual padded RGBA8 footprint.
fn spare_limit(side: i64, limit: usize) -> usize {
    let bytes = (side as u64 + 4).pow(2) * 4;
    (limit / 4).min(((8u64 << 20) / bytes) as usize)
}

#[test]
fn spare_tiles_fit_both_limits() {
    assert_eq!(spare_limit(256, 8), 2);
    assert_eq!(spare_limit(512, 128), 7);
    assert_eq!(spare_limit(512, 3), 0);
}

impl Cache {
    pub(super) fn reusable(&self, c: Camera, w: u32, h: u32) -> bool {
        !self.tiles.is_empty()
            && reusable(
                self.tiles.iter().map(|t| t.key),
                c,
                self.side,
                w,
                h,
                self.limit,
            )
    }
    #[cfg(feature = "wgpu30")]
    pub fn compact(&mut self) {
        self.clear();
        self.renderer.compact();
    }

    // Only the most recent completed ring is pinned at the current age.
    pub fn pack(
        &mut self,
        d: &Device,
        q: &Queue,
        center: &Texture,
        c: Camera,
        guard: Guard,
        spare: u64,
    ) -> Option<(Camera, Texture)> {
        let s = self.side;
        let bounds = |origin: f64, length: u32, margins| {
            let o = origin.floor() as i64;
            let range = guarded_span(o, length, s, margins);
            let start = o + range.start() * s;
            (start, (o + (range.end() + 1) * s - start) as u32)
        };
        let (x, width) = bounds(c.x, center.width(), guard.x);
        let (y, height) = bounds(c.y, center.height(), guard.y);
        if width.max(height) > d.limits().max_texture_dimension_2d
            || 4 * u64::from(width) * u64::from(height) > spare
        {
            return None;
        }
        let tex = d.create_texture(&TextureDescriptor {
            label: Some("Pan neighborhood"),
            size: Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: center.format(),
            usage: TextureUsages::COPY_SRC | TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let mut e = d.create_command_encoder(&Default::default());
        let mut dst = tex.as_image_copy();
        for tile in self.tiles.iter().filter(|v| v.age == self.age) {
            let mut src = tile.tex.as_image_copy();
            src.origin = Origin3d {
                x: PAD as u32,
                y: PAD as u32,
                z: 0,
            };
            dst.origin = Origin3d {
                x: (c.x.floor() as i64 + tile.key.x * s - x) as u32,
                y: (c.y.floor() as i64 + tile.key.y * s - y) as u32,
                z: 0,
            };
            e.copy_texture_to_texture(
                src,
                dst,
                Extent3d {
                    width: s as u32,
                    height: s as u32,
                    depth_or_array_layers: 1,
                },
            );
        }
        dst.origin = Origin3d {
            x: (-x) as u32,
            y: (-y) as u32,
            z: 0,
        };
        e.copy_texture_to_texture(center.as_image_copy(), dst, center.size());
        q.submit([e.finish()]);
        self.tiles.retain(|v| v.age != self.age);
        Some((
            Camera {
                x: c.x - x as f64,
                y: c.y - y as f64,
                ..c
            },
            tex,
        ))
    }
    pub fn new(d: &Device, t: &Texture, side: u16, limit: usize, workers: usize) -> Self {
        let width = side as u32 + 4;
        let renderer = Raster::new(d, t.format(), width, width);
        let pool = if workers > 1 {
            rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .ok()
        } else {
            None
        };
        Self {
            side: side.into(),
            limit,
            age: 0,
            tiles: Vec::new(),
            spare_tiles: Vec::new(),
            renderer,
            pool,
        }
    }
    pub fn clear(&mut self) {
        self.spare_tiles.clear();
        self.tiles.clear()
    }
    pub fn damage(&mut self, r: Rect) {
        let side = self.side;
        let cap = spare_limit(side, self.limit);
        let surface = Rect::new(0., 0., (side + 4) as f64, (side + 4) as f64);
        for i in (0..self.tiles.len()).rev() {
            let Some(tile) = self.tiles.get(i) else {
                continue;
            };
            if tile.key.camera(side).project(r).intersect(surface).area() > 0. {
                let stale = self.tiles.swap_remove(i);
                if self.spare_tiles.len() < cap {
                    self.spare_tiles.push(stale.tex);
                }
            }
        }
    }
    pub(super) fn strip_coverage(
        &self,
        c: Camera,
        size: (u32, u32),
        region: Region,
    ) -> Result<(usize, usize), Error> {
        let counts = coverage(c, size, self.side, region, |key| {
            self.tiles.iter().any(|v| v.key == key)
        });
        if counts.0 + counts.1 > self.limit {
            return Err(Error::Budget);
        }
        Ok(counts)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        d: &Device,
        q: &Queue,
        t: &Texture,
        c: Camera,
        skip: Option<Region>,
        mode: Mode<'_>,
        draw: &impl crate::Draw,
    ) -> Result<(usize, usize), Error> {
        let s = self.side;
        // Prefetch never writes a viewport. Only allocate an encoder for
        // an actual missing tile, not for a throwaway output copy.
        let (mut output, guard, cached) = match mode {
            Mode::Prepare(r) => (None, r, false),
            Mode::Draw(enc) => (Some(enc), Guard::default(), false),
            Mode::Cached(enc) => (Some(enc), Guard::default(), true),
        };
        let prefetch = output.is_none();
        let (ox, oy) = (c.x.floor() as i64, c.y.floor() as i64);
        let (w, h) = (t.width(), t.height());
        self.age = self.age.wrapping_add(1);
        let mut hits = 0;
        let mut pending = Vec::new();
        let mut blit = |key: Key, tex: &Texture, area: Rect| {
            let Some(enc) = output.as_deref_mut() else {
                return;
            };
            let (l, top) = (ox + key.x * s, oy + key.y * s);
            let mut src = tex.as_image_copy();
            src.origin = Origin3d {
                x: (PAD + area.x0 as i64 - l) as u32,
                y: (PAD + area.y0 as i64 - top) as u32,
                z: 0,
            };
            let mut dst = t.as_image_copy();
            dst.origin = Origin3d {
                x: area.x0 as u32,
                y: area.y0 as u32,
                z: 0,
            };
            enc.copy_texture_to_texture(
                src,
                dst,
                Extent3d {
                    width: area.width() as u32,
                    height: area.height() as u32,
                    depth_or_array_layers: 1,
                },
            );
        };
        let mut copy = |key, tex: &Texture, area| {
            copy_pieces(area, skip, |piece| blit(key, tex, piece));
        };
        visit_tiles(c, (w, h), s, guard, skip, |key, area| {
            if let Some(tile) = self.tiles.iter_mut().find(|v| v.key == key) {
                tile.age = self.age;
                hits += 1;
                copy(key, &tile.tex, area);
            } else {
                pending.push((key, area))
            }
        });
        if hits + pending.len() > self.limit {
            return Err(Error::Budget);
        }
        if prefetch {
            if guard.radius() > 0 {
                pending.sort_by_key(|(_, a)| {
                    let dx = (-a.x1).max(a.x0 - f64::from(w)).max(0.);
                    let dy = (-a.y1).max(a.y0 - f64::from(h)).max(0.);
                    (dx + dy) as u64
                });
            }
            pending.truncate(2);
        }
        let misses = pending.len();
        if cached {
            return Ok((hits, misses));
        }
        if misses == 0 {
            return Ok((hits, 0));
        }
        let side = (s + 4) as u16;
        let build = |(k, _): &(Key, Rect)| {
            let mut scene = Scene::new(side, side);
            if !draw.atlas() {
                draw.record(&mut scene, side, side, k.camera(s), None)?;
            }
            Ok::<_, Error>(scene)
        };
        // One shared tile atlas. Upload and submit each tile before
        // requesting more slots, so eviction cannot race queued draws.
        let pool = if draw.atlas() {
            None
        } else {
            self.pool.as_ref()
        };
        pipeline(pool, &pending, build, |(key, area), scene| {
            let start = crate::full::clock();
            let mut scene = scene?;
            if draw.atlas() {
                draw.record(
                    &mut scene,
                    side,
                    side,
                    key.camera(s),
                    Some((&mut self.renderer, d, q)),
                )?;
            }
            let recorded = crate::full::us(start);
            // Same dimensions, format and queue. Render overwrites the full
            // tile before publishing its new key, as on ordinary LRU reuse.
            let tex = if let Some(tex) = self.spare_tiles.pop() {
                tex
            } else if self.tiles.len() < self.limit {
                d.create_texture(&TextureDescriptor {
                    label: Some("Retained map tile"),
                    size: Extent3d {
                        width: side.into(),
                        height: side.into(),
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: TextureDimension::D2,
                    format: t.format(),
                    usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
            } else {
                let i = self
                    .tiles
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.age != self.age)
                    .min_by_key(|(_, v)| v.age)
                    .ok_or(Error::Budget)?
                    .0;
                self.tiles.swap_remove(i).tex
            };
            // Vello stages writes to shared buffers. Submit each miss before reusing them.
            let allocated = crate::full::us(start);
            let mut cmd = d.create_command_encoder(&Default::default());
            self.renderer.render(&scene, d, q, &mut cmd, &tex)?;
            let encoded = crate::full::us(start);
            let commands = cmd.finish();
            let finished = crate::full::us(start);
            q.submit([commands]);
            if start.is_some() {
                eprintln!(
                    "extreme tile camera={c:?} record_us={recorded} alloc_us={} encode_us={} finish_us={} submit_us={}",
                    allocated - recorded,
                    encoded - allocated,
                    finished - encoded,
                    crate::full::us(start) - finished,
                );
            }
            copy(key, &tex, area);
            self.tiles.push(Tile {
                key,
                tex,
                age: self.age,
            });
            Ok(())
        })?;
        Ok((hits, misses))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn two_distant_patches_skip_the_middle_tile() {
        let a = Rect::new(2., 3., 8., 9.);
        let b = Rect::new(135., 5., 150., 15.);
        let region = Region {
            area: Rect::new(0., 0., 192., 64.),
            damage: Some(crate::anchors::Damage::from(a).add(b)),
        };
        assert!(copy_area(Rect::new(64., 0., 128., 64.), Some(region)).is_none());
        let mut copies = Vec::new();
        copy_pieces(region.area, Some(region), |r| copies.push(r));
        assert_eq!(copies, [a, b]);
    }

    #[test]
    fn strip_plan_counts_only_exposed_or_damaged_tiles() {
        let c = Camera {
            zoom: 1.,
            x: 0.,
            y: 0.,
        };
        let mut region = Region {
            area: Rect::new(0., 0., 64., 128.),
            damage: None,
        };
        let plan = |region| coverage(c, (128, 128), 64, region, |key| key.y == 0);
        assert_eq!(plan(region), (1, 1));
        region.damage = Some(Rect::new(4., 3., 11., 6.).into());
        assert_eq!(plan(region), (2, 1));
        region.area = Rect::new(0., 0., 128., 128.);
        assert_eq!(plan(region), (1, 0));
        region.damage = None;
        assert_eq!(plan(region), (0, 0));
    }

    #[test]
    fn reuse_requires_exact_phase_scale_and_coverage() {
        let c = Camera {
            zoom: 1.,
            x: 0.,
            y: 0.,
        };
        let keys = (0..3).map(|x| Key {
            zoom: 1f64.to_bits(),
            fx: 0,
            fy: 0,
            x,
            y: 0,
        });
        assert!(reusable(keys.clone(), c, 64, 256, 64, 4));
        assert!(!reusable(keys.clone().take(2), c, 64, 256, 64, 4));
        assert!(!reusable(
            keys.clone(),
            Camera { zoom: 2., ..c },
            64,
            256,
            64,
            4
        ));
        assert!(!reusable(
            keys.clone(),
            Camera { x: 0.25, ..c },
            64,
            256,
            64,
            8
        ));
        assert!(!reusable(keys, c, 64, 256, 64, 3));
    }

    #[test]
    fn directional_guard_covers_the_entire_packed_rectangle() {
        let all = Guard::new(320, (0., 0.));
        let diagonal = Guard::new(320, (53., 37.));
        let reverse = Guard::new(320, (-53., -37.));
        assert_eq!(Guard::new(320, (f64::NAN, 1.)), all);
        assert_eq!(Guard::new(320, (53., 0.)).y, [64; 2]);
        assert!(all.contains(diagonal));
        assert!(!diagonal.contains(reverse));
        assert!(!diagonal.contains(all));
        let center = Rect::new(0., 0., 1379., 658.);
        let count = |g: Guard| {
            let mut needed = 0;
            for j in guarded_span(1227, 658, 384, g.y) {
                for i in guarded_span(-206, 1379, 384, g.x) {
                    let x = (-206 + i * 384) as f64;
                    let y = (1227 + j * 384) as f64;
                    let tile = Rect::new(x, y, x + 384., y + 384.);
                    let region = Some(Region {
                        area: center,
                        damage: None,
                    });
                    let prepared = copy_area(tile, region).is_some();
                    assert_eq!(prepared, !center.contains_rect(tile));
                    needed += usize::from(prepared);
                }
            }
            needed
        };
        assert_eq!(count(all), 27);
        assert_eq!(count(diagonal), 21);
        assert_eq!(guarded_span(-206, 1379, 384, diagonal.x), -1..=4);
        assert_eq!(guarded_span(1227, 658, 384, diagonal.y), -5..=-2);
    }
    #[test]
    fn diagonal_copies_only_exposed_pixels_and_outward_rounded_damage() {
        let screen = Rect::new(0., 0., 1379., 658.);
        for x in [-53., 53.] {
            for y in [-37., 37.] {
                let area = screen.intersect(screen + crate::kurbo::Vec2::new(x, y));
                let mut pieces = Vec::new();
                copy_pieces(
                    screen,
                    Some(Region {
                        area,
                        damage: Some(Rect::new(60.2, 70., 61.1, 71.).into()),
                    }),
                    |r| pieces.push(r),
                );
                assert_eq!(pieces.len(), 3);
                assert_eq!(
                    pieces.iter().map(|r| r.area()).sum::<f64>(),
                    screen.area() - area.area() + 2.
                );
                for (i, r) in pieces.iter().enumerate() {
                    assert!(pieces.iter().take(i).all(|p| r.intersect(*p).area() == 0.));
                }
            }
        }
    }

    #[test]
    fn copied_edges_preserve_corners_and_damage() {
        let tile = Rect::new(0., 0., 384., 384.);
        let clip = |area| copy_area(tile, Some(Region { area, damage: None }));
        assert_eq!(clip(tile), None);
        assert_eq!(
            clip(Rect::new(53., 0., 768., 768.)),
            Some(Rect::new(0., 0., 53., 384.))
        );
        assert_eq!(
            clip(Rect::new(0., 0., 384., 347.)),
            Some(Rect::new(0., 347., 384., 384.))
        );
        assert_eq!(clip(Rect::new(53., 37., 768., 768.)), Some(tile));
        let dirty = Region {
            area: tile,
            damage: Some(Rect::new(5., 5., 6., 6.).into()),
        };
        assert_eq!(copy_area(tile, Some(dirty)), Some(tile));
    }
    #[test]
    fn pipeline_submits_each_key_once_and_recovers_from_errors() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let keys = [0, 1, 2, 3, 4, 5, 6];
        for pool in [None, Some(&pool)] {
            let fail = pipeline(pool, &keys, |k| *k, |_, _| Err(Error::Render));
            assert_eq!(fail, Err(Error::Render));
            let caller = std::thread::current().id();
            let mut done = Vec::new();
            pipeline(
                pool,
                &keys,
                |k| k * 2,
                |key, scene| {
                    assert_eq!(std::thread::current().id(), caller);
                    assert_eq!(scene, key * 2);
                    done.push(key);
                    Ok(())
                },
            )
            .unwrap();
            done.sort_unstable();
            assert_eq!(done, keys);
        }
    }

    #[test]
    fn exact_partition() {
        for origin in [-1227, -384, -383, -1, 0, 1, 383, 384, 1227] {
            for length in [1, 383, 384, 385, 658, 1379] {
                let mut next = 0;
                for i in span(origin, length, 384) {
                    let p = origin + 384 * i;
                    assert_eq!(p.max(0), next);
                    next = (p + 384).min(i64::from(length));
                }
                assert_eq!(next, i64::from(length));
            }
        }
    }
}

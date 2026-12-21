#![doc = include_str!("../README.md")]
//! See [MapRenderer] for the integrated rendering path.
#![forbid(unsafe_code)]
mod anchors;
mod backend;
#[cfg(feature = "wgpu30")]
mod color_matrix;
mod composite;
mod full;
#[cfg(feature = "wgpu30")]
pub mod viewport;
#[cfg(feature = "wgpu30")]
pub use color_matrix::{ColorMatrix, MatrixPass};
pub use composite::composite_over;
mod clip;
pub mod gpu_stroke;
mod index;
mod levels;
mod lod;
mod tiles;
pub use index::Index;
pub use levels::{Cache as SceneCache, Preview, ZoomPyramid};
pub use lod::Lod;
#[cfg(not(feature = "wgpu30"))]
pub use vello_common::{kurbo, peniko};
#[cfg(feature = "wgpu30")]
pub use vello_common30::{kurbo, peniko};
#[cfg(feature = "wgpu30")]
pub use vello_gpu::{Resources, Scene};
/// Push a Gaussian filter in the scene's current coordinate space.
/// A successful push must be paired with a single pop_layer.
#[cfg(feature = "wgpu30")]
pub fn push_gaussian(scene: &mut Scene, sigma: f32) -> bool {
    use vello_common30::filter_effects::{EdgeMode, Filter, FilterPrimitive};
    if !sigma.is_finite() || sigma <= 0.0 {
        return false;
    }
    scene.push_filter_layer(Filter::from_primitive(FilterPrimitive::gaussian_blur(
        sigma,
        EdgeMode::default(),
    )));
    true
}
#[cfg(not(feature = "wgpu30"))]
pub use vello_hybrid::Scene;
use wgpu::{Device, Queue, Texture, TextureFormat, TextureUsages};
#[cfg(not(feature = "wgpu30"))]
pub use wgpu29 as wgpu;
#[cfg(feature = "wgpu30")]
pub use wgpu30 as wgpu;

/// Immutable geometry for ordered spatial queries. Keep paint data in the same order.
pub struct Cmd {
    path: std::sync::Arc<kurbo::BezPath>,
    bbox: kurbo::Rect,
    stroke: f64,
}
impl Cmd {
    /// The index pads the control box by twice the stroke width.
    /// Reject non-finite controls and widths.
    pub fn new(path: kurbo::BezPath, stroke: f64) -> Option<Self> {
        Self::from_shared(std::sync::Arc::new(path), stroke)
    }

    /// Validate an existing immutable outline without copying its elements.
    pub fn from_shared(path: std::sync::Arc<kurbo::BezPath>, stroke: f64) -> Option<Self> {
        let bbox = path.control_box();
        if !path.is_finite()
            || !stroke.is_finite()
            || stroke < 0.
            || !bbox.inflate(2. * stroke, 2. * stroke).is_finite()
        {
            return None;
        }
        Some(Self { path, bbox, stroke })
    }
    /// Index an instance in page coordinates. The caller applies the same
    /// translation when filling the local path. Stroke blocks use page paths.
    pub fn translated_fill(&self, offset: kurbo::Vec2) -> Option<Self> {
        let bbox = self.bbox + offset;
        (self.stroke == 0. && bbox.is_finite()).then(|| Self {
            path: self.path.clone(),
            bbox,
            stroke: 0.,
        })
    }

    pub fn path(&self) -> &kurbo::BezPath {
        &self.path
    }
    pub fn bounds(&self) -> kurbo::Rect {
        self.bbox
    }
    pub fn stroke_width(&self) -> f64 {
        self.stroke
    }
}

/// Pixel coordinates of the world origin. Zoom is pixels per world unit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub zoom: f64,
    pub x: f64,
    pub y: f64,
}
/// Work submitted by one exact draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    Full,
    Restored,
    Tiles { hits: usize, misses: usize },
}
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A newer camera replaced this request before recording.
    Superseded,
    InvalidCamera,
    InvalidTarget,
    Render,
    Budget,
}

impl Camera {
    fn valid(self) -> bool {
        self.zoom.is_finite() && self.zoom > 0. && self.x.abs() <= 1e12 && self.y.abs() <= 1e12
    }
    fn project(self, r: kurbo::Rect) -> kurbo::Rect {
        kurbo::Rect::new(
            self.x + self.zoom * r.x0,
            self.y + self.zoom * r.y0,
            self.x + self.zoom * r.x1,
            self.y + self.zoom * r.y1,
        )
        .inflate(2., 2.)
    }
    /// One constant-velocity step, bounded to a quarter viewport per axis.
    pub fn predict(self, previous: Self, width: u32, height: u32) -> Option<Self> {
        if self.zoom != previous.zoom || !self.valid() || !previous.valid() {
            return None;
        }
        let step = |v: f64, w: u32| {
            v.round()
                .clamp(-(w as f64 / 4.).floor(), (w as f64 / 4.).floor())
        };
        Some(Self {
            x: self.x + step(self.x - previous.x, width),
            y: self.y + step(self.y - previous.y, height),
            ..self
        })
    }
}
/// Texture payload budget. Excludes device overhead and transient Vello buffers.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub cache_bytes: u64,
    pub anchors: usize,
    pub workers: usize,
    /// Estimated visible draw count. Zero uses the viewport size.
    pub visible_commands: usize,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            cache_bytes: 128 << 20,
            anchors: 3,
            workers: 2,
            visible_commands: 0,
        }
    }
}
fn layout(w: u32, h: u32, o: Options) -> Result<(u16, usize, usize), Error> {
    let pixels = u64::from(w) * u64::from(h);
    let density = (o.visible_commands as u64).saturating_mul(1_000_000) / pixels.max(1);
    let side = match density {
        // Keep two-pixel guards and the same pixel phase. Avoid recording
        // nearly a whole small viewport for each narrow exposed edge.
        0 if w.max(h) <= 512 => 192,
        0 => 384,
        1..=4096 => 512,
        4097..=65535 => 384,
        _ => 256,
    };
    let bytes = 4 * u64::from(side + 4).pow(2);
    let needed = u64::from(w.div_ceil(side) + 1) * u64::from(h.div_ceil(side) + 1);
    if o.cache_bytes < needed * bytes + 4 * pixels || o.anchors == 0 {
        return Err(Error::Budget);
    }
    let cap = ((o.cache_bytes - needed * bytes) / (4 * pixels)).min(o.anchors as u64) as usize;
    let tiles = ((o.cache_bytes - 4 * pixels * cap as u64) / bytes).min(needed.max(32)) as usize;
    Ok((side as u16, tiles, cap))
}
/// Retained map renderer for one device and viewport. Recreate on resize.
pub struct MapRenderer {
    neighborhood: Option<(Camera, tiles::Guard, Camera, Texture)>,
    // One fixed-size scratch slot shares the speculative texture budget.
    #[cfg(feature = "wgpu30")]
    band_scratch: Option<Texture>,
    spare: u64,
    full: backend::Raster,
    scene: Option<Scene>,
    tiles: tiles::Cache,
    anchors: anchors::Anchors,
    w: u16,
    h: u16,
}
impl MapRenderer {
    pub fn new(d: &Device, t: &Texture) -> Result<Self, Error> {
        Self::with_options(d, t, Options::default())
    }
    pub fn with_options(d: &Device, t: &Texture, o: Options) -> Result<Self, Error> {
        let (width, height) = (t.width(), t.height());
        if !valid(t) || width > 65535 || height > 65535 {
            return Err(Error::InvalidTarget);
        }
        let (side, limit, cap) = layout(width, height, o)?;
        let full = backend::Raster::new(d, t.format(), width, height);
        let (w, h) = (width as u16, height as u16);
        Ok(Self {
            neighborhood: None,
            #[cfg(feature = "wgpu30")]
            band_scratch: None,
            spare: o.cache_bytes
                - 4 * (limit as u64 * (u64::from(side) + 4).pow(2)
                    + cap as u64 * u64::from(width) * u64::from(height)),
            full,
            scene: None,
            tiles: tiles::Cache::new(d, t, side, limit, o.workers.min(2)),
            anchors: anchors::Anchors::new(cap),
            w,
            h,
        })
    }
    /// Release speculative textures and scratch allocations between frames.
    /// The last anchor is an independent image and remains usable.
    #[cfg(feature = "wgpu30")]
    pub fn compact_idle(&mut self) {
        self.neighborhood = None;
        self.band_scratch = None;
        self.anchors.retain_current();
        self.scene = None;
        self.tiles.compact();
        self.full.compact();
    }

    pub fn invalidate(&mut self) {
        self.neighborhood = None;
        self.tiles.clear();
        self.anchors.clear();
        if let Some(scene) = self.scene.as_mut() {
            scene.reset();
        }
    }
    /// Pass each old and new painted bound separately, including strokes and effects.
    /// World coordinates must follow screen axis directions before uniform zoom.
    pub fn invalidate_region(&mut self, r: kurbo::Rect) {
        self.neighborhood = None;
        if !r.is_finite() {
            self.invalidate();
            return;
        }
        let r = r.abs();
        self.tiles.damage(r);
        self.anchors.damage(r)
    }
    fn check(&self, t: &Texture, c: Camera) -> Result<(), Error> {
        if !valid(t) || t.width() != self.w as u32 || t.height() != self.h as u32 {
            return Err(Error::InvalidTarget);
        }
        if !c.valid() {
            return Err(Error::InvalidCamera);
        }
        Ok(())
    }
    /// Schedule at most two predicted tiles during idle time. Does not overwrite the target.
    pub fn prefetch(
        &mut self,
        d: &Device,
        q: &Queue,
        t: &Texture,
        c: Camera,
        draw: impl Fn(&mut Scene, u16, u16, Camera) + Sync,
    ) -> Result<usize, Error> {
        self.check(t, c)?;
        let Some(r) = self.anchors.select(t, c) else {
            return Ok(0);
        };
        self.tiles
            .render(
                d,
                q,
                t,
                c,
                Some(r),
                tiles::Mode::Prepare(tiles::Guard::default()),
                &draw,
            )
            .map(|v| v.1)
    }
    /// Prepare up to two tiles outside a clean retained view in all directions.
    /// Call only during idle time, stopping on zero or when input resumes.
    /// This is synchronous CPU work and submits GPU work without touching the target.
    /// The radius is in pixels and capped at one tile. Returns Budget if the
    /// surrounding tiles cannot coexist. No history or a dirty view returns zero.
    pub fn prepare_pan(
        &mut self,
        d: &Device,
        q: &Queue,
        t: &Texture,
        c: Camera,
        radius: u16,
        draw: impl Fn(&mut Scene, u16, u16, Camera) + Sync,
    ) -> Result<usize, Error> {
        self.prepare_pan_directional(d, q, t, c, radius, (0., 0.), draw)
    }
    /// Prepare neighboring tiles using the last observed camera translation in
    /// screen pixels. Positive x exposes the left edge, positive y the top.
    /// An idle axis keeps up to 64 px of guard on each side. Zero motion and
    /// invalid input use the symmetric policy. Call only while idle.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_pan_directional(
        &mut self,
        d: &Device,
        q: &Queue,
        t: &Texture,
        c: Camera,
        radius: u16,
        motion: (f64, f64),
        draw: impl Fn(&mut Scene, u16, u16, Camera) + Sync,
    ) -> Result<usize, Error> {
        self.prepare_guard(d, q, t, c, tiles::Guard::new(radius, motion), true, draw)
    }

    /// Warm a small symmetric guard while waiting for the first movement.
    /// Leave the tiles unpacked so a later directional pass can reuse them.
    pub fn stage_pan(
        &mut self,
        d: &Device,
        q: &Queue,
        t: &Texture,
        c: Camera,
        radius: u16,
        draw: impl Fn(&mut Scene, u16, u16, Camera) + Sync,
    ) -> Result<usize, Error> {
        self.prepare_guard(d, q, t, c, tiles::Guard::new(radius, (0., 0.)), false, draw)
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_guard(
        &mut self,
        d: &Device,
        q: &Queue,
        t: &Texture,
        c: Camera,
        guard: tiles::Guard,
        pack: bool,
        draw: impl Draw,
    ) -> Result<usize, Error> {
        self.check(t, c)?;
        let radius = guard.radius();
        if radius == 0
            || self
                .neighborhood
                .as_ref()
                .is_some_and(|(a, r, _, _)| *a == c && r.contains(guard))
        {
            return Ok(0);
        }
        let Some(r) = self.anchors.select(t, c) else {
            return Ok(0);
        };
        if r.damage.is_some() || r.area.width() != self.w as f64 || r.area.height() != self.h as f64
        {
            return Ok(0);
        }
        let (_, n) = self
            .tiles
            .render(d, q, t, c, Some(r), tiles::Mode::Prepare(guard), &draw)?;
        // A smaller guard for another pixel phase can use the tile cache
        // without evicting a larger packed neighborhood.
        if pack
            && n == 0
            && self
                .neighborhood
                .as_ref()
                .is_none_or(|(_, r, _, _)| r.radius() <= radius)
            && let Some(center) = self.anchors.current()
        {
            self.neighborhood = None;
            #[cfg(feature = "wgpu30")]
            {
                // Packing can consume all spare bytes.
                self.band_scratch = None;
            }
            self.neighborhood = self
                .tiles
                .pack(d, q, center, c, guard, self.spare)
                .map(|(a, t)| (c, guard, a, t));
        }
        Ok(n)
    }
    /// Submit one frame. The callback may run on two persistent workers.
    pub fn render(
        &mut self,
        d: &Device,
        q: &Queue,
        t: &Texture,
        c: Camera,
        draw: impl Fn(&mut Scene, u16, u16, Camera) + Sync,
    ) -> Result<Work, Error> {
        self.frame(d, q, t, c, false, Some(draw))?
            .ok_or(Error::Render)
    }
    /// Submit only if every pixel is cached. A miss returns None without
    /// submitting any commands or changing the target. Schedule prefetch or
    /// a full render separately before presenting the requested camera.
    pub fn try_cached(
        &mut self,
        d: &Device,
        q: &Queue,
        t: &Texture,
        c: Camera,
    ) -> Result<Option<Work>, Error> {
        self.frame(d, q, t, c, false, None::<fn(&mut Scene, u16, u16, Camera)>)
    }
    fn frame(
        &mut self,
        d: &Device,
        q: &Queue,
        t: &Texture,
        c: Camera,
        allow_bands: bool,
        draw: Option<impl Draw>,
    ) -> Result<Option<Work>, Error> {
        self.check(t, c)?;
        let mut enc = d.create_command_encoder(&Default::default());
        if let Some((base, _, a, tex)) = &self.neighborhood {
            let (x, y) = (a.x - c.x, a.y - c.y);
            if c.zoom == base.zoom
                && (base.x - c.x).fract() == 0.
                && (base.y - c.y).fract() == 0.
                && x.fract() == 0.
                && y.fract() == 0.
                && x >= 0.
                && y >= 0.
                && x + f64::from(self.w) <= f64::from(tex.width())
                && y + f64::from(self.h) <= f64::from(tex.height())
            {
                let mut src = tex.as_image_copy();
                src.origin = wgpu::Origin3d {
                    x: x as u32,
                    y: y as u32,
                    z: 0,
                };
                enc.copy_texture_to_texture(src, t.as_image_copy(), t.size());
                q.submit([enc.finish()]);
                return Ok(Some(Work::Restored));
            }
        }
        let work = if let Some(r) = self.anchors.select(t, c) {
            if r.damage.is_none()
                && wide_pan(r.area.area(), self.w, self.h)
                && let Some(paint) = draw.as_ref()
                && paint.atlas()
            {
                // Planning reads only metadata. Do not encode discarded copies
                // or promote tiles in the LRU before the chosen path uses them.
                let (hits, misses) = self.tiles.strip_coverage(c, (t.width(), t.height()), r)?;
                if cold_strip(hits, misses) {
                    let Some(draw) = draw else { return Ok(None) };
                    if full::clock().is_some() {
                        use std::io::Write;
                        let _ = writeln!(
                            std::io::stderr(),
                            "extreme full reason=cold_strip camera={c:?} hits={hits} misses={misses} bands={allow_bands}"
                        );
                    }
                    self.submit_full(d, q, t, c, enc, allow_bands, draw)?;
                    return Ok(Some(Work::Full));
                }
            }
            self.anchors.restore(&mut enc, t, c, r);
            let exact = r.area.width() == self.w as f64 && r.area.height() == self.h as f64;
            if exact && r.damage.is_none() {
                Work::Restored
            } else {
                let (hits, misses) = if let Some(draw) = draw.as_ref() {
                    self.tiles
                        .render(d, q, t, c, Some(r), tiles::Mode::Draw(&mut enc), draw)?
                } else {
                    let result = self.tiles.render(
                        d,
                        q,
                        t,
                        c,
                        Some(r),
                        tiles::Mode::Cached(&mut enc),
                        &|_: &mut Scene, _, _, _| {},
                    )?;
                    if result.1 > 0 {
                        return Ok(None);
                    }
                    result
                };
                if exact && !self.anchors.patch(&mut enc, t, c) {
                    self.anchors.store(d, &mut enc, t, c);
                }
                Work::Tiles { hits, misses }
            }
        } else {
            let Some(draw) = draw else { return Ok(None) };
            if self.tiles.reusable(c, t.width(), t.height()) {
                let (hits, misses) =
                    self.tiles
                        .render(d, q, t, c, None, tiles::Mode::Draw(&mut enc), &draw)?;
                self.anchors.store(d, &mut enc, t, c);
                q.submit([enc.finish()]);
                return Ok(Some(Work::Tiles { hits, misses }));
            }
            if full::clock().is_some() {
                let reason = self.anchors.miss_reason(c);
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "extreme full reason={reason} camera={c:?} tiles_reusable=false bands={allow_bands}"
                );
            }
            self.submit_full(d, q, t, c, enc, allow_bands, draw)?;
            return Ok(Some(Work::Full));
        };
        q.submit([enc.finish()]);
        Ok(Some(work))
    }
}
// Atlas misses serialize scene recording and a GPU submission per tile.
// Keep small strips and warm pans on the incremental path.
fn wide_pan(overlap: f64, width: u16, height: u16) -> bool {
    overlap * 3. <= 2. * f64::from(width) * f64::from(height)
}

fn cold_strip(hits: usize, misses: usize) -> bool {
    hits == 0 && misses >= 4
}

fn valid(t: &Texture) -> bool {
    t.format() == TextureFormat::Rgba8Unorm
        && t.dimension() == wgpu::TextureDimension::D2
        && t.depth_or_array_layers() == 1
        && t.mip_level_count() == 1
        && t.sample_count() == 1
        && t.usage().contains(
            TextureUsages::COPY_SRC | TextureUsages::COPY_DST | TextureUsages::RENDER_ATTACHMENT,
        )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cold_atlas_pan_avoids_serial_submissions_only_for_large_strips() {
        let overlap = |dx: i32| f64::from(1109 - dx) * 617.;
        assert!(wide_pan(overlap(419), 1109, 617));
        assert!(!wide_pan(overlap(93), 1109, 617));
        assert!(cold_strip(0, 4));
        assert!(!cold_strip(1, 4));
        assert!(!cold_strip(0, 3));
    }

    #[test]
    fn budget_and_density() {
        let opts = Options::default();
        assert_eq!(
            layout(
                3840,
                2160,
                Options {
                    cache_bytes: 1024,
                    ..opts
                }
            ),
            Err(Error::Budget)
        );
        for visible_commands in [0, 5, 20_000, 1_000_000] {
            for (w, h) in [(100, 100), (1379, 658), (3840, 2160)] {
                let (side, n, k) = layout(
                    w,
                    h,
                    Options {
                        visible_commands,
                        ..opts
                    },
                )
                .unwrap();
                let bytes =
                    4 * (n as u64 * (u64::from(side) + 4).pow(2) + k as u64 * w as u64 * h as u64);
                assert!(bytes <= opts.cache_bytes);
            }
        }
    }
    #[test]
    fn small_view_uses_bounded_tiles_without_changing_large_views() {
        assert_eq!(layout(459, 367, Options::default()).unwrap().0, 192);
        assert_eq!(layout(1024, 768, Options::default()).unwrap().0, 384);
    }
    #[test]
    fn prediction_stays_on_the_same_pixel_phase() {
        let c = Camera {
            zoom: 1.,
            x: 100.25,
            y: 70.5,
        };
        let p = c.predict(Camera { x: 0., y: 60., ..c }, 100, 100).unwrap();
        assert_eq!((p.x, p.y), (125.25, 81.5));
        assert!(c.predict(Camera { zoom: 2., ..c }, 100, 100).is_none());
    }
}

// Atlas scenes refer to slots in exactly one renderer. A plain scene
// has no such dependency and can be recorded ahead of submission.
trait Draw: Sync {
    fn atlas(&self) -> bool {
        false
    }
    fn record(
        &self,
        scene: &mut Scene,
        w: u16,
        h: u16,
        c: Camera,
        backend: Option<(&mut backend::Raster, &Device, &Queue)>,
    ) -> Result<(), Error>;
}
impl<F: Fn(&mut Scene, u16, u16, Camera) + Sync> Draw for F {
    fn record(
        &self,
        scene: &mut Scene,
        w: u16,
        h: u16,
        c: Camera,
        _: Option<(&mut backend::Raster, &Device, &Queue)>,
    ) -> Result<(), Error> {
        self(scene, w, h, c);
        Ok(())
    }
}
#[cfg(feature = "wgpu30")]
struct Atlas<F>(F);
#[cfg(feature = "wgpu30")]
impl<F: Fn(&mut Scene, &mut Resources, u16, u16, Camera) -> Result<(), Error> + Sync> Draw
    for Atlas<F>
{
    fn atlas(&self) -> bool {
        true
    }
    fn record(
        &self,
        scene: &mut Scene,
        w: u16,
        h: u16,
        c: Camera,
        backend: Option<(&mut backend::Raster, &Device, &Queue)>,
    ) -> Result<(), Error> {
        let (r, d, q) = backend.ok_or(Error::Render)?;
        (self.0)(scene, r.resources(d, q, w, h), w, h, c)
    }
}

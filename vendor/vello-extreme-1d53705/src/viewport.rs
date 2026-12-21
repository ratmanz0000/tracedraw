//! One immutable scene per viewport. The returned texture is read-only
//! for the caller and is retained until its slot is used again.
use crate::{
    Camera, Error, MapRenderer, Scene, Work,
    wgpu::{self, Device, Queue, Texture},
};
use std::time::Duration;

// Each worker owns an immutable vector scene. Its two output textures
// alternate, and only a render or resize can overwrite their pixels.
#[derive(Default)]
struct OutputViews([Option<Camera>; 2]);

impl OutputViews {
    fn matches(&self, slot: usize, camera: Camera) -> bool {
        self.0.get(slot) == Some(&Some(camera))
    }

    // Repeating the front camera must not overwrite the other zoom level.
    // Leave the opposite slot available for the next actual GPU write.
    fn select(&self, next: usize, camera: Camera) -> (usize, bool) {
        let front = next ^ 1;
        if self.matches(front, camera) {
            (front, true)
        } else {
            (next, self.matches(next, camera))
        }
    }

    fn rendered(&mut self, slot: usize, camera: Camera) {
        if let Some(entry) = self.0.get_mut(slot) {
            *entry = Some(camera);
        }
    }
}

#[test]
fn exact_return_reuses_only_the_matching_output() {
    let mut views = OutputViews::default();
    let a = Camera {
        zoom: 1.,
        x: 0.,
        y: 0.,
    };
    let b = Camera { zoom: 2., ..a };
    assert!(!views.matches(0, a));
    views.rendered(0, a);
    views.rendered(1, b);
    assert_eq!(views.select(0, b), (1, true));
    assert_eq!(views.select(0, a), (0, true));
    assert_eq!(views.select(0, Camera { x: 1., ..a }), (0, false));
    assert!(views.matches(0, a));
    assert!(!views.matches(0, b));
    assert!(!views.matches(0, Camera { x: 1., ..a }));
    views.rendered(0, b);
    assert!(!views.matches(0, a));
    assert!(!OutputViews::default().matches(1, b));
}

/// A texture that can be presented without CPU readback.
pub struct Presented {
    pub texture: Texture,
    pub slot: usize,
    pub work: Work,
    /// True when even the GPU copy was avoided.
    pub reused: bool,
}

/// Persistent state for a single scene on one device. Changing document,
/// page or rendering options requires a new viewport or invalidate().
pub struct Viewport {
    targets: [Texture; 2],
    renderer: MapRenderer,
    outputs: OutputViews,
    next: usize,
    anchor: Option<Camera>,
    idle: Option<(Camera, (f64, f64))>,
    pressure: bool,
    backend: Option<wgpu::Backend>,
    #[cfg(feature = "wgpu30")]
    atlas: bool,
    cold_bands: bool,
    images: ImagePyramid,
}

impl Viewport {
    pub fn new(device: &Device, width: u32, height: u32) -> Result<Self, Error> {
        let (targets, renderer) = Self::allocate(device, width, height)?;
        Ok(Self {
            targets,
            renderer,
            outputs: OutputViews::default(),
            next: 0,
            anchor: None,
            idle: None,
            pressure: false,
            backend: None,
            #[cfg(feature = "wgpu30")]
            atlas: false,
            cold_bands: false,
            images: ImagePyramid::default(),
        })
    }

    fn allocate(
        device: &Device,
        width: u32,
        height: u32,
    ) -> Result<([Texture; 2], MapRenderer), Error> {
        if width.min(height) == 0
            || width.max(height)
                > device
                    .limits()
                    .max_texture_dimension_2d
                    .min(u16::MAX.into())
        {
            return Err(Error::InvalidTarget);
        }
        crate::layout(width, height, crate::Options::default())?;
        let targets = Self::make_targets(device, width, height);
        let renderer = MapRenderer::new(device, targets.first().ok_or(Error::InvalidTarget)?)?;
        Ok((targets, renderer))
    }

    fn make_targets(device: &wgpu::Device, width: u32, height: u32) -> [wgpu::Texture; 2] {
        std::array::from_fn(|_| Self::make_target(device, width, height))
    }

    fn make_target(device: &Device, width: u32, height: u32) -> Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Vello Extreme canvas"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
    }

    /// The caller can preserve a live texture without a GPU copy.
    pub const DETACH_OUTPUT: bool = true;

    /// Freeze a presented output for an external owner. Only the matching
    /// slot changes identity. The caller must use the viewport's device and
    /// refresh its binding when the slot is next presented.
    pub fn detach_output(&mut self, device: &Device, texture: &Texture) -> bool {
        let Some((target, camera)) = self
            .targets
            .iter_mut()
            .zip(&mut self.outputs.0)
            .find(|(target, _)| **target == *texture)
        else {
            return false;
        };
        *target = Self::make_target(device, target.width(), target.height());
        *camera = None;
        true
    }

    /// Detach for low-level rendering. Consuming the viewport prevents stale output hits.
    pub fn into_parts(self) -> (MapRenderer, [Texture; 2]) {
        (self.renderer, self.targets)
    }

    /// Transfer the preview mip textures into the completed scene.
    pub fn images(&mut self) -> &mut ImagePyramid {
        &mut self.images
    }

    fn reset_views(&mut self, reason: &'static str) {
        if crate::full::clock().is_some() {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "extreme reset reason={reason} backend={:?} atlas={} pressure={} previous={:?}",
                self.backend,
                self.atlas,
                self.pressure,
                self.anchor
            );
        }
        self.outputs = OutputViews::default();
        self.anchor = None;
        self.idle = None;
    }

    pub fn invalidate(&mut self) {
        self.reset_views("invalidate");
        self.renderer.invalidate();
        self.images = ImagePyramid::default();
    }

    /// Invalidate the affected vectors, retaining independent background mips.
    pub fn invalidate_region(&mut self, bounds: crate::kurbo::Rect) {
        self.reset_views("damage");
        self.renderer.invalidate_region(bounds);
    }

    pub fn render(
        &mut self,
        d: &Device,
        q: &Queue,
        size: (u32, u32),
        c: Camera,
        draw: impl Fn(&mut Scene, u16, u16, Camera) + Sync,
    ) -> Result<Presented, Error> {
        self.render_with_bands(d, q, size, c, false, draw)
    }

    /// Supply the backend of the adapter that owns this device. Omit to
    /// preserve the default cross-backend scheduling policy.
    pub fn set_backend(&mut self, backend: wgpu::Backend) {
        self.backend = Some(backend);
    }

    /// Also allow parallel bands on the first frame after creation or reset.
    /// The caller must still opt into band-safe drawing on every render.
    pub fn set_cold_bands(&mut self, enabled: bool) {
        self.cold_bands = enabled;
    }

    /// Allow two concurrent, overlapping draws on a full zoom miss. The
    /// callback must draw the same image for every translated subviewport
    /// with a 16 px guard. Disable for filters and viewport-relative paint.
    /// Cold starts use one scene unless explicitly enabled via set_cold_bands.
    pub fn render_with_bands(
        &mut self,
        d: &Device,
        q: &Queue,
        size: (u32, u32),
        c: Camera,
        allow_bands: bool,
        draw: impl Fn(&mut Scene, u16, u16, Camera) + Sync,
    ) -> Result<Presented, Error> {
        self.present(d, q, size, c, allow_bands, draw)
    }

    /// The callback must draw every translated tile using the supplied
    /// resources only. Set allow_bands only for band-safe scenes.
    pub fn render_atlas_with_bands(
        &mut self,
        d: &Device,
        q: &Queue,
        size: (u32, u32),
        c: Camera,
        allow_bands: bool,
        draw: impl Fn(&mut Scene, &mut crate::Resources, u16, u16, Camera) -> Result<(), Error> + Sync,
    ) -> Result<Presented, Error> {
        self.present(d, q, size, c, allow_bands, crate::Atlas(draw))
    }

    fn present(
        &mut self,
        d: &Device,
        q: &Queue,
        size: (u32, u32),
        c: Camera,
        allow_bands: bool,
        draw: impl crate::Draw,
    ) -> Result<Presented, Error> {
        if !c.valid() {
            return Err(Error::InvalidCamera);
        }
        self.switch_atlas(draw.atlas());
        if size != (self.renderer.w.into(), self.renderer.h.into()) {
            (self.targets, self.renderer) = Self::allocate(d, size.0, size.1)?;
            self.reset_views("resize");
            self.next = 0;
        }
        let (slot, reused) = self.outputs.select(self.next, c);
        let target = self.targets.get(slot).ok_or(Error::InvalidTarget)?;
        let work = if reused {
            Work::Restored
        } else {
            // A failed submission must not leave a valid key for a damaged texture.
            if let Some(entry) = self.outputs.0.get_mut(slot) {
                *entry = None;
            }
            let split = allow_bands
                && allow_split(self.backend, draw.atlas(), self.cold_bands)
                && !self.pressure
                && self.anchor.map_or(self.cold_bands, |a| a.zoom != c.zoom);
            let work = self
                .renderer
                .frame(d, q, target, c, split, Some(draw))?
                .ok_or(Error::Render)?;
            self.outputs.rendered(slot, c);
            work
        };
        if work == Work::Full {
            if crate::full::clock().is_some() {
                use std::io::Write;
                let _ = writeln!(
                    std::io::stderr(),
                    "extreme full output backend={:?} size={size:?} atlas={} pressure={} slot={slot} previous={:?} camera={c:?}",
                    self.backend,
                    self.atlas,
                    self.pressure,
                    self.anchor
                );
            }
            self.anchor = Some(c);
        }
        self.idle = self
            .anchor
            .filter(|a| a.zoom == c.zoom && (a.x - c.x).fract() == 0. && (a.y - c.y).fract() == 0.)
            .map(|a| (a, (c.x - a.x, c.y - a.y)));
        self.next = slot ^ 1;
        Ok(Presented {
            texture: target.clone(),
            slot,
            work,
            reused,
        })
    }

    pub fn idle_delay(&self) -> Option<Duration> {
        self.idle.map(|_| Duration::from_millis(60))
    }

    /// Run at most one speculative batch. No speculative job is required to present.
    pub fn idle_step(
        &mut self,
        d: &Device,
        q: &Queue,
        free: Option<u64>,
        draw: impl Fn(&mut Scene, u16, u16, Camera) + Sync,
    ) {
        self.idle_draw(d, q, free, draw)
    }

    /// Predict only tiles matching the current atlas mode.
    pub fn idle_step_atlas(
        &mut self,
        d: &Device,
        q: &Queue,
        free: Option<u64>,
        draw: impl Fn(&mut Scene, &mut crate::Resources, u16, u16, Camera) -> Result<(), Error> + Sync,
    ) {
        self.idle_draw(d, q, free, crate::Atlas(draw))
    }

    fn idle_draw(&mut self, d: &Device, q: &Queue, free: Option<u64>, draw: impl crate::Draw) {
        if self.atlas != draw.atlas() {
            return;
        }
        let Some((base, motion)) = self.idle.take() else {
            return;
        };
        if let Some(free) = free {
            let pressure = under_pressure(self.pressure, free);
            self.images.set_headroom(free, pressure);
            if pressure && !self.pressure {
                self.renderer.compact_idle();
                self.images.compact();
            }
            self.pressure = pressure;
        }
        // Keep memory compaction above active on GL. The speculative batch
        // shares its context with presentation and cannot be interrupted.
        if self.pressure || !allow_prefetch(self.backend) {
            return;
        }
        let Some(t) = self.targets.first() else {
            return;
        };
        let pack = motion != (0., 0.);
        let guard = crate::tiles::Guard::new(if pack { 320 } else { 64 }, motion);
        let batch = self
            .renderer
            .prepare_guard(d, q, t, base, guard, pack, draw);
        if matches!(batch,Ok(n) if n>0) {
            self.idle = Some((base, motion));
        }
    }
}

fn allow_prefetch(backend: Option<wgpu::Backend>) -> bool {
    backend != Some(wgpu::Backend::Gl)
}

fn allow_split(backend: Option<wgpu::Backend>, atlas: bool, cold_bands: bool) -> bool {
    match backend {
        // Avoid switching between concurrent GL encoders sharing one context.
        Some(wgpu::Backend::Gl) => false,
        // When startup did not budget for a second atlas, keep using the
        // warmed renderer instead of allocating a second one on a wheel event.
        Some(wgpu::Backend::Vulkan) if atlas => cold_bands,
        _ => true,
    }
}

#[test]
fn scheduling_respects_context_and_startup_atlas_budget() {
    use wgpu::Backend::{Gl, Vulkan};
    assert!(!allow_prefetch(Some(Gl)));
    assert!(!allow_split(Some(Gl), true, true));
    assert!(!allow_split(Some(Gl), false, false));
    assert!(allow_prefetch(Some(Vulkan)));
    assert!(!allow_split(Some(Vulkan), true, false));
    assert!(allow_split(Some(Vulkan), true, true));
    assert!(allow_split(Some(Vulkan), false, false));
    assert!(allow_split(None, true, false));
    assert!(allow_prefetch(None));
}

fn under_pressure(previous: bool, free: u64) -> bool {
    if previous {
        free < 768 << 20
    } else {
        free <= 384 << 20
    }
}

#[test]
fn pressure_recovery_has_hysteresis() {
    assert!(under_pressure(false, 384 << 20));
    assert!(under_pressure(true, 600 << 20));
    assert!(!under_pressure(true, 768 << 20));
    assert!(!under_pressure(false, 600 << 20));
}

// A page fit, a detail view and a second fit can use three different mips.
// Keep the existing two-level policy for large images. The idle pressure
// handler can still reclaim every image except the one on screen.
pub fn keep_small_mips(total_pixels: u64) -> bool {
    total_pixels <= (48 << 20) / 4
}

#[cfg(test)]
#[test]
fn three_map_mips_fit_only_within_the_small_texture_budget() {
    assert!(keep_small_mips(750 * 750 + 1500 * 1500 + 3000 * 3000));
    assert!(!keep_small_mips(4096 * 4096 + 2048 * 2048 + 1024 * 1024));
}

/// Residency belongs to one bitmap source and one device. A key is
/// (mip level, sharpened). Never share it between changed sources.
#[derive(Default)]
pub struct ImagePyramid {
    // Reported process headroom is a pressure signal, not a VRAM reading.
    headroom: Option<(u64, bool)>,
    // Only the pipeline is device-specific. Each mip supplies its own coefficients.
    matrix_pass: Option<crate::MatrixPass>,
    entries: Vec<((u32, bool), Texture)>,
}
// Always admit the requested mip. Keep the previous zoom when possible,
// and drop older levels before allocating a replacement or filter scratch.
fn mip_capacity(headroom: Option<(u64, bool)>, pixels: u64, filtered: bool) -> usize {
    let Some((free, pressure)) = headroom else {
        return 3;
    };
    if pressure {
        return 1;
    }
    let bytes = pixels.saturating_mul(if filtered { 8 } else { 4 });
    if bytes > free / 16 { 2 } else { 3 }
}

#[test]
fn mip_residency_tracks_pressure_and_filter_scratch() {
    let free = Some((768 << 20, false));
    assert_eq!(mip_capacity(free, 2048 * 2048, false), 3);
    assert_eq!(mip_capacity(free, 3072 * 3072, true), 2);
    assert_eq!(mip_capacity(Some((300 << 20, true)), 1024, false), 1);
    assert_eq!(mip_capacity(None, 1024, false), 3);
}

impl ImagePyramid {
    fn set_headroom(&mut self, free: u64, pressure: bool) {
        self.headroom = Some((free, pressure));
    }

    /// Number of distinct mip and sharpening keys retained for this source.
    pub fn resident_levels(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&mut self, key: (u32, bool)) -> Option<Texture> {
        let i = self.entries.iter().position(|(k, _)| *k == key)?;
        let entry = self.entries.remove(i);
        let texture = entry.1.clone();
        self.entries.push(entry);
        Some(texture)
    }

    fn compact(&mut self) {
        self.entries.drain(..self.entries.len().saturating_sub(1));
    }

    /// Upload premultiplied RGBA8. Validate before creating or changing textures.
    pub fn upload(
        &mut self,
        device: &Device,
        queue: &Queue,
        key: (u32, bool),
        size: (u32, u32),
        pixels: &[u8],
        matrices: Option<&[crate::ColorMatrix]>,
    ) -> Option<Texture> {
        let (width, height) = size;
        let count = u64::from(width) * u64::from(height);
        if width.min(height) == 0
            || width.max(height) > device.limits().max_texture_dimension_2d
            || count > 16 * 1024 * 1024
            || pixels.len() as u64 != count * 4
        {
            return None;
        }
        // Reject invalid effects before staging the source pixels on the GPU.
        let encoded = match matrices {
            Some(chain) => Some(crate::MatrixPass::encode(chain)?),
            None => None,
        };
        let cap = mip_capacity(self.headroom, count, encoded.is_some());
        // A previously returned Texture may still be bound by a visible
        // frame. Only release cache references, never overwrite its pixels.
        if !self.entries.iter().any(|(k, _)| *k == key) {
            let reserve = cap - 1;
            self.entries
                .drain(..self.entries.len().saturating_sub(reserve));
        }
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Extreme map base"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            texture.as_image_copy(),
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: None,
            },
            size,
        );
        let texture = if let Some(data) = encoded {
            self.matrix_pass
                .get_or_insert_with(|| crate::MatrixPass::new(device))
                .apply_encoded(device, queue, &texture, &data)?
        } else {
            texture
        };

        self.entries.retain(|(k, _)| *k != key);
        self.entries.push((key, texture.clone()));
        while self.entries.len() > cap {
            self.entries.remove(0);
        }
        if self.entries.len() == 3
            && !keep_small_mips(
                self.entries
                    .iter()
                    .map(|(_, t)| u64::from(t.width()) * u64::from(t.height()))
                    .sum(),
            )
        {
            self.entries.remove(0);
        }
        Some(texture)
    }
}
use std::sync::{Arc, Weak};

type Entry<D, R> = (Weak<D>, Box<R>);

/// The two immutable snapshots can share a revision but never a texture.
pub struct LayerCache<D, R> {
    active: Option<Entry<D, R>>,
    previous: Option<Entry<D, R>>,
}

impl<D, R> Default for LayerCache<D, R> {
    fn default() -> Self {
        Self {
            active: None,
            previous: None,
        }
    }
}

impl<D, R: Default> LayerCache<D, R> {
    pub fn select(
        &mut self,
        doc: &Arc<D>,
        retain: bool,
        park: impl FnOnce(&mut R) -> bool,
    ) -> &mut R {
        if !retain {
            self.previous = None;
        }
        let key = Arc::downgrade(doc);
        if self.active.as_ref().is_some_and(|(id, _)| !id.ptr_eq(&key)) {
            let next = self.previous.take().filter(|(id, _)| id.ptr_eq(&key));
            self.previous = self
                .active
                .take()
                .and_then(|mut entry| (retain && park(&mut entry.1)).then_some(entry));
            self.active = next;
        }
        self.active
            .get_or_insert_with(|| (key, Box::default()))
            .1
            .as_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn return_reuses_only_the_same_snapshot_and_respects_pressure() {
        let a = Arc::new(1);
        let b = Arc::new(1);
        let mut cache = LayerCache::<_, usize>::default();
        *cache.select(&a, true, |_| true) = 7;
        assert_eq!(*cache.select(&b, true, |_| true), 0);
        assert_eq!(*cache.select(&a, true, |_| true), 7);
        cache.select(&b, false, |_| true);
        assert_eq!(*cache.select(&a, true, |_| true), 0);
        *cache.select(&a, true, |_| true) = 9;
        cache.select(&b, true, |_| false);
        assert_eq!(*cache.select(&a, true, |_| true), 0);
    }
}

#[cfg(feature = "wgpu30")]
impl Viewport {
    fn switch_atlas(&mut self, enabled: bool) {
        if self.atlas != enabled {
            self.reset_views("atlas_switch");
            self.renderer.invalidate();
            self.atlas = enabled;
        }
    }

    /// Keep glyph uploads and draws on the same renderer. Do not splice
    /// path tiles into atlas frames, even on an integer pan.
    pub fn render_atlas(
        &mut self,
        d: &Device,
        q: &Queue,
        size: (u32, u32),
        c: Camera,
        draw: impl FnOnce(&mut Scene, &mut crate::Resources, u16, u16, Camera) -> Result<(), Error>,
    ) -> Result<Presented, Error> {
        if !c.valid() {
            return Err(Error::InvalidCamera);
        }
        self.switch_atlas(true);
        if size != (self.renderer.w.into(), self.renderer.h.into()) {
            (self.targets, self.renderer) = Self::allocate(d, size.0, size.1)?;
            self.reset_views("resize");
            self.next = 0;
        }
        let (slot, reused) = self.outputs.select(self.next, c);
        let target = self.targets.get(slot).ok_or(Error::InvalidTarget)?;
        let mut work = Work::Restored;
        if !reused {
            *self.outputs.0.get_mut(slot).ok_or(Error::InvalidTarget)? = None;
            let r = &mut self.renderer;
            let (w, h) = (r.w, r.h);
            let mut enc = d.create_command_encoder(&Default::default());
            let region = r.anchors.select(target, c);
            let exact = region
                .as_ref()
                .is_some_and(|a| a.area.width() == f64::from(w) && a.area.height() == f64::from(h));
            if let Some(clean) = region.as_ref().filter(|a| exact && a.damage.is_none()) {
                r.anchors.restore(&mut enc, target, c, *clean);
            } else {
                let scene = r.scene.get_or_insert_with(|| Scene::new(w, h));
                scene.reset();
                draw(scene, r.full.resources(d, q, w, h), w, h, c)?;
                r.full.render(scene, d, q, &mut enc, target)?;
                // A small pan must not evict a different zoom level.
                if region.is_none() || exact {
                    r.anchors.store(d, &mut enc, target, c);
                }
                work = Work::Full;
            }
            q.submit([enc.finish()]);
            self.outputs.rendered(slot, c);
        }
        self.next = slot ^ 1;
        Ok(Presented {
            texture: target.clone(),
            slot,
            reused,
            work,
        })
    }
}

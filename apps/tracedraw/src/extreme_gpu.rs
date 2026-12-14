//! Direct, double-buffered map presentation on the window's wgpu device.
use std::sync::{mpsc, Arc, Weak};
use std::time::Duration;
#[cfg(test)]
mod tests;
use eframe::{egui_wgpu::RenderState, wgpu};
use egui::{Context, TextureId};
use tracedraw_core::{Document, PageId};
use tracedraw_render::{
    extreme::{Camera, MapRenderer, Work},
    extreme_scene::{BitmapBase, MapScene},
    ViewTransform,
};

pub(crate) fn enabled() -> bool {
    // The native feature selects direct presentation. Allow a process-local
    // opt-out for driver recovery and comparisons with the CPU canvas.
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("TRACEDRAW_VELLO_DRAFT").as_deref() != Some(std::ffi::OsStr::new("0"))
    })
}

fn context_key() -> egui::Id {
    egui::Id::new("tracedraw.extreme.device")
}

pub(crate) fn install(ctx: &Context, rs: &RenderState) {
    ctx.data_mut(|data| data.insert_temp(context_key(), rs.clone()));
}

fn camera(view: ViewTransform) -> Camera {
    Camera {
        zoom: view.zoom,
        x: view.origin_x,
        y: view.origin_y,
    }
}

struct Ready {
    bitmap: Option<Resident>,
    // The first notification can carry just the immutable underlay and
    // its matching bitmap. It never acknowledges a camera request.
    top: Option<(wgpu::Texture, ViewTransform, usize)>,
    underlay: Option<Arc<Document>>,
}

#[derive(Clone)]
struct Resident {
    texture: wgpu::Texture,
    rect: tracedraw_core::geometry::Rect,
    key: (u32, bool),
}

// A page fit, a detail view and a second fit can use three different mips.
// Keep the existing two-level policy for large images. The idle pressure
// handler can still reclaim every image except the one on screen.
fn keep_small_mips(total_pixels: u64) -> bool {
    total_pixels <= (48 << 20) / 4
}

#[cfg(test)]
#[test]
fn three_map_mips_fit_only_within_the_small_texture_budget() {
    assert!(keep_small_mips(750 * 750 + 1500 * 1500 + 3000 * 3000));
    assert!(!keep_small_mips(4096 * 4096 + 2048 * 2048 + 1024 * 1024));
}

fn resident_image(
    base: &BitmapBase,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    zoom: f64,
    cache: &mut Vec<Resident>,
) -> Option<Resident> {
    let limit = device.limits().max_texture_dimension_2d;
    let level = base.level(zoom, limit)?;
    let key = (level, level > 0 && tracedraw_render::sharpen_reduced());
    if let Some(i) = cache.iter().position(|r| r.key == key) {
        let hit = cache.remove(i);
        cache.push(hit.clone());
        return Some(hit);
    }
    let image = base.pixels(level, key.1)?;
    let (width, height) = (image.width(), image.height());
    if width.max(height) > limit || image.data().len() > 64 * 1024 * 1024 {
        return None;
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
        image.data(),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: None,
        },
        size,
    );
    let texture = if let Some(chain) = base.matrices(level) {
        tracedraw_render::extreme::MatrixPass::new(device).apply(device, queue, &texture, chain)?
    } else {
        texture
    };
    let entry = Resident {
        texture,
        rect: base.rect,
        key,
    };
    cache.push(entry.clone());
    if cache.len() > 3 {
        cache.remove(0);
    }
    if cache.len() == 3 {
        let pixels = cache.iter().map(|r| {
            u64::from(r.texture.width()) * u64::from(r.texture.height())
        }).sum();
        if !keep_small_mips(pixels) {
            cache.remove(0);
        }
    }
    Some(entry)
}

struct PreparedBase {
    base: Option<BitmapBase>,
    images: Vec<Resident>,
    separated: bool,
}

impl PreparedBase {
    fn new(lower: Option<&Document>, page: PageId) -> Self {
        let base = lower.and_then(|doc| {
            if std::env::var_os("TRACEDRAW_EXTREME_MATRIX").as_deref()
                != Some(std::ffi::OsStr::new("0"))
            {
                BitmapBase::split_filters(doc, page)
            } else {
                BitmapBase::split(doc, page)
            }
        });
        Self {
            base,
            images: Vec::new(),
            separated: false,
        }
    }

    fn publish(
        &mut self,
        lower: &mut Arc<Document>,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        zoom: f64,
    ) -> Ready {
        // Decide bitmap visibility before sharing the snapshot. The worker
        // keeps this exact Arc and resident cache, even if a later zoom
        // requires switching back to an embedded CPU bitmap.
        let bitmap = self
            .base
            .as_ref()
            .filter(|_| tracedraw_render::smooth_bitmaps())
            .and_then(|base| {
                let bitmap = resident_image(base, device, queue, zoom, &mut self.images)?;
                base.set_cpu_bitmap(lower, false)?;
                Some(bitmap)
            });
        self.separated = bitmap.is_some();
        Ready {
            top: None,
            bitmap,
            underlay: Some(Arc::clone(lower)),
        }
    }
}

/// Preserve the early preview's identity when the first completed camera
/// switches sides of the resident bitmap limit. Either mode may arrive first.
fn select_bitmap_mode(
    lower: &mut Option<Arc<Document>>,
    alternate: &mut Option<Arc<Document>>,
    base: Option<&BitmapBase>,
    separated: &mut bool,
    requested: bool,
) -> Option<()> {
    if *separated == requested {
        return Some(());
    }
    if alternate.is_some() {
        std::mem::swap(lower, alternate);
    } else {
        let snapshot = lower.as_mut()?;
        // If no one has seen this snapshot yet we can update it in place.
        if Arc::strong_count(snapshot) > 1 || Arc::weak_count(snapshot) > 0 {
            *alternate = Some(Arc::clone(snapshot));
        }
        base?.set_cpu_bitmap(snapshot, !requested)?;
    }
    *separated = requested;
    Some(())
}

type RenderRequest = (ViewTransform, (u32, u32));

struct Worker {
    device: wgpu::Device,
    queue: wgpu::Queue,
    targets: [wgpu::Texture; 2],
    renderer: MapRenderer,
    scene: MapScene,
}

impl Worker {
    fn new(
        device: wgpu::Device,
        queue: wgpu::Queue,
        width: u32,
        height: u32,
        scene: MapScene,
    ) -> Option<Self> {
        let targets = Self::make_targets(&device, width, height);
        let renderer = MapRenderer::new(&device, targets.first()?).ok()?;
        Some(Self {
            device,
            queue,
            targets,
            renderer,
            scene,
        })
    }

    fn make_targets(device: &wgpu::Device, width: u32, height: u32) -> [wgpu::Texture; 2] {
        std::array::from_fn(|_| {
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
        })
    }

    fn run(
        mut self,
        page: PageId,
        ctx: &Context,
        requests: mpsc::Receiver<RenderRequest>,
        replies: mpsc::Sender<Ready>,
        prepared: Option<PreparedBase>,
    ) {
        let mut slot = 0;
        let mut anchor = None;
        let mut idle = None;
        let mut lower = self.scene.take_underlay();
        let PreparedBase {
            base,
            mut images,
            mut separated,
        } = prepared.unwrap_or_else(|| PreparedBase::new(lower.as_deref(), page));
        let mut alternate = None;
        // Keep both the original and reduced snapshots stable across zooms.
        let mut reduced = [None, None];
        let mut compacted = false;
        let mut pressure_check = None;
        let draw = |s: &mut _, w, h, c| self.scene.draw(s, w, h, c);
        loop {
            // A new drag takes priority over speculative work. Never wait for
            // completion on the UI thread or submit a backlog of camera moves.
            let (view, size) = if let Some((base, motion)) = idle {
                match requests.recv_timeout(Duration::from_millis(60)) {
                    Ok(view) => view,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if pressure_check.is_none_or(|last: std::time::Instant| {
                            last.elapsed() >= Duration::from_secs(1)
                        }) {
                            pressure_check = Some(std::time::Instant::now());
                            if let Some(free) = tracedraw_render::render_memory_headroom() {
                                if free <= 384 << 20 && !compacted {
                                    self.renderer.compact_idle();
                                    images.drain(..images.len().saturating_sub(1));
                                    compacted = true;
                                } else if free >= 768 << 20 {
                                    compacted = false;
                                }
                            }
                        }
                        if compacted {
                            idle = None;
                            continue;
                        }
                        let Some(t) = self.targets.first() else { break };
                        let prepared = if motion == (0., 0.) {
                            self.renderer
                                .stage_pan(&self.device, &self.queue, t, base, 64, draw)
                        } else {
                            self.renderer.prepare_pan_directional(
                                &self.device,
                                &self.queue,
                                t,
                                base,
                                320,
                                motion,
                                draw,
                            )
                        };
                        if !matches!(prepared, Ok(n) if n > 0) {
                            idle = None;
                        }
                        continue;
                    }
                }
            } else if let Ok(next) = requests.recv() {
                next
            } else {
                break;
            };
            // A resize invalidates screen-space caches only. Retain the
            // text outlines, world-space index, lower layers and bitmap mips.
            if self.targets.first().is_some_and(|t| (t.width(), t.height()) != size) {
                let targets = Self::make_targets(&self.device, size.0, size.1);
                let Some(renderer) = targets.first().and_then(|t| MapRenderer::new(&self.device, t).ok()) else {
                    break;
                };
                self.targets = targets;
                self.renderer = renderer;
                anchor = None;
                slot = 0;
                if crate::raster::edge_trace_enabled() {
                    log::info!(target: "tracedraw::edge_trace", "extreme resize retained scene size={size:?}");
                }
            }
            let Some(t) = self.targets.get(slot) else {
                break;
            };
            let c = camera(view);
            let bitmap = base
                .as_ref()
                .filter(|_| tracedraw_render::smooth_bitmaps())
                .and_then(|base| {
                    resident_image(base, &self.device, &self.queue, c.zoom, &mut images)
                });
            if select_bitmap_mode(
                &mut lower,
                &mut alternate,
                base.as_ref(),
                &mut separated,
                bitmap.is_some(),
            )
            .is_none()
            {
                break;
            }
            let underlay = if self.scene.promoted_count(c.zoom) > 0 {
                let Some(entry) = reduced.get_mut(usize::from(separated)) else {
                    break;
                };
                if entry.is_none() {
                    *entry = lower
                        .as_deref()
                        .and_then(|doc| self.scene.reduced_underlay(doc, page));
                }
                if entry.is_none() {
                    break;
                }
                entry.clone()
            } else {
                lower.clone()
            };
            let Ok(work) = self.renderer.render(&self.device, &self.queue, t, c, draw) else {
                break;
            };
            if work == Work::Full {
                anchor = Some(c);
            }
            idle = anchor
                .filter(|a| {
                    a.zoom == c.zoom && (a.x - c.x).fract() == 0. && (a.y - c.y).fract() == 0.
                })
                .map(|a| (a, (c.x - a.x, c.y - a.y)));
            // The UI submits sampling on the same queue after this message.
            if replies
                .send(Ready {
                    bitmap,
                    top: Some((t.clone(), view, slot)),
                    underlay,
                })
                .is_err()
            {
                break;
            }
            slot ^= 1;
            ctx.request_repaint();
        }
    }
}

struct Session {
    bitmap: Option<(Resident, TextureId)>,
    _lifetime: Arc<()>,
    doc: Weak<Document>,
    page: PageId,
    revision: u64,
    size: (u32, u32),
    state: RenderState,
    requests: mpsc::Sender<RenderRequest>,
    replies: mpsc::Receiver<Ready>,
    ids: [Option<TextureId>; 2],
    front: Option<(TextureId, ViewTransform)>,
    underlay: Option<Arc<Document>>,
    pending: bool,
    failed: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut renderer = self.state.renderer.write();
        if let Some((_, id)) = &self.bitmap {
            renderer.free_texture(id);
        }
        for id in self.ids.iter().flatten() {
            renderer.free_texture(id);
        }
    }
}

impl Session {
    fn frame(&mut self, view: ViewTransform, size: (u32, u32)) -> Option<(TextureId, ViewTransform)> {
        if self.failed {
            return None;
        }
        loop {
            match self.replies.try_recv() {
                Ok(frame) => {
                    if self.bitmap.as_ref().map(|(r, _)| &r.texture)
                        != frame.bitmap.as_ref().map(|r| &r.texture)
                    {
                        let mut painter = self.state.renderer.write();
                        if let Some((_, id)) = self.bitmap.take() {
                            painter.free_texture(&id);
                        }
                        self.bitmap = frame.bitmap.map(|r| {
                            let v = r.texture.create_view(&Default::default());
                            let id = painter.register_native_texture(
                                &self.state.device,
                                &v,
                                wgpu::FilterMode::Linear,
                            );
                            (r, id)
                        });
                    }
                    self.underlay = frame.underlay;
                    let Some((texture, actual, slot)) = frame.top else {
                        // The scene is still being built. Consume the completed
                        // frame in this pass if it already followed its preview.
                        continue;
                    };
                    self.pending = false;
                    let received = (texture.width(), texture.height());
                    if received != self.size {
                        let mut painter = self.state.renderer.write();
                        for id in &mut self.ids {
                            if let Some(old) = id.take() {
                                painter.free_texture(&old);
                            }
                        }
                        self.size = received;
                    }
                    let id = self.ids.get_mut(slot)?.get_or_insert_with(|| {
                        let v = texture.create_view(&Default::default());
                        self.state.renderer.write().register_native_texture(
                            &self.state.device,
                            &v,
                            wgpu::FilterMode::Linear,
                        )
                    });
                    self.front = Some((*id, actual));
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.failed = true;
                    self.front = None;
                    self.underlay = None;
                    return None;
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        if !self.pending && (size != self.size || self.front.is_none_or(|(_, v)| camera(v) != camera(view))) {
            self.requests.send((view, size)).ok()?;
            self.pending = true;
        }
        self.front
    }
}

#[cfg(test)]
#[test]
fn early_base_survives_a_change_of_bitmap_mode_on_the_first_frame() {
    use tracedraw_core::{Shape, ShapeId, ShapeKind, Size};
    let mut doc = Document::new("base", Size::new(2., 2.));
    let page = doc.pages[0].id;
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(2, 2)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    let mut shape = Shape::new(
        ShapeId(101),
        ShapeKind::Bitmap {
            rect: doc.pages[0].rect(),
            width_px: 2,
            height_px: 2,
            png: bytes.into_inner().into(),
            fx: None,
        },
    );
    shape.stroke = None;
    doc.pages[0].layers[0].shapes.push(shape);
    let base = BitmapBase::split(&doc, page).unwrap();
    for early in [true, false] {
        let mut snapshot = Arc::new(doc.clone());
        base.set_cpu_bitmap(&mut snapshot, !early).unwrap();
        let mut lower = Some(snapshot.clone());
        let mut alternate = None;
        let mut mode = early;
        for target in [early, !early, early] {
            select_bitmap_mode(&mut lower, &mut alternate, Some(&base), &mut mode, target).unwrap();
            let current = lower.as_ref().unwrap();
            assert_eq!(Arc::ptr_eq(current, &snapshot), early == target);
            assert_eq!(current.pages[0].layers[0].visible, !target);
            assert_eq!(snapshot.pages[0].layers[0].visible, !early);
        }
    }
}

#[derive(Default)]
pub(crate) struct Canvas(Option<Session>);

impl Canvas {
    pub(crate) fn failed(&self) -> bool {
        self.0.as_ref().is_some_and(|session| session.failed)
    }

    pub(crate) fn front_size(&self) -> Option<(u32, u32)> {
        self.0.as_ref().filter(|s| s.front.is_some()).map(|s| s.size)
    }

    pub(crate) fn awaiting_first(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|s| s.pending && s.front.is_none() && !s.failed)
    }

    pub(crate) fn bitmap(&self) -> Option<(TextureId, tracedraw_core::geometry::Rect)> {
        let (r, id) = self.0.as_ref()?.bitmap.as_ref()?;
        Some((*id, r.rect))
    }
    pub(crate) fn underlay(&self) -> Option<&Arc<Document>> {
        self.0.as_ref()?.underlay.as_ref()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn texture(
        &mut self,
        ctx: &Context,
        doc: &Arc<Document>,
        page: PageId,
        revision: u64,
        width: u32,
        height: u32,
        view: ViewTransform,
    ) -> Option<(TextureId, ViewTransform)> {
        if view.stretch_y != 1.
            || !view.zoom.is_finite()
            || view.zoom <= 0.
            || !view.origin_x.is_finite()
            || !view.origin_y.is_finite()
            || width.min(height) == 0
            || width.max(height) > 4096
        {
            return None;
        }
        let state = ctx.data(|d| d.get_temp::<RenderState>(context_key()))?;
        if width.max(height) > state.device.limits().max_texture_dimension_2d {
            return None;
        }
        let weak = Arc::downgrade(doc);
        if self.0.as_ref().is_none_or(|s| {
            s.page != page
                || s.revision != revision
                || !Weak::ptr_eq(&s.doc, &weak)
                || s.state.device != state.device
        }) {
            self.0 = None;
            let (requests, rx) = mpsc::channel();
            let (tx, replies) = mpsc::channel();
            let device = state.device.clone();
            let queue = state.queue.clone();
            let lifetime = Arc::new(());
            let active = Arc::downgrade(&lifetime);
            let source = weak.clone();
            let ctx = ctx.clone();
            std::thread::Builder::new()
                .name("extreme-canvas".into())
                .spawn(move || {
                    // Resize and edit bursts must not build multiple large
                    // spatial indices in parallel or retain old documents.
                    static BUILD: std::sync::Mutex<()> = std::sync::Mutex::new(());
                    let guard = BUILD.lock().unwrap_or_else(|e| e.into_inner());
                    if active.strong_count() == 0 {
                        return;
                    }
                    let trace = crate::raster::edge_trace_enabled();
                    let started = std::time::Instant::now();
                    let mut prepared = None;
                    let worker = source
                        .upgrade()
                        .and_then(|doc| {
                            // Keep mixed effects layers opt-in until both the
                            // tail latency and the raster comparison pass.
                            if std::env::var_os("TRACEDRAW_EXTREME_MIXED").as_deref()
                                == Some(std::ffi::OsStr::new("1"))
                            {
                                if std::env::var_os("TRACEDRAW_EXTREME_FILTERS").as_deref()
                                    == Some(std::ffi::OsStr::new("1"))
                                {
                                    MapScene::mixed_filters(&doc, page)
                                } else if std::env::var_os("TRACEDRAW_EXTREME_SHADOWS").as_deref()
                                    == Some(std::ffi::OsStr::new("1"))
                                {
                                    MapScene::mixed_shadows(&doc, page)
                                } else {
                                    MapScene::mixed(&doc, page)
                                }
                            } else {
                                MapScene::new_with_underlay(&doc, page, |lower| {
                                    if active.strong_count() == 0 {
                                        return;
                                    }
                                    let mut state = PreparedBase::new(Some(lower.as_ref()), page);
                                    let early = state.publish(lower, &device, &queue, view.zoom);
                                    if trace {
                                        log::info!(target: "tracedraw::edge_trace",
                                            "extreme early base revision={revision} elapsed_ms={} bitmap={}",
                                            started.elapsed().as_millis(), early.bitmap.is_some());
                                    }
                                    prepared = Some(state);
                                    if tx.send(early).is_ok() {
                                        ctx.request_repaint();
                                    }
                                })
                            }
                        })
                        .filter(|_| active.strong_count() != 0)
                        .and_then(|s| Worker::new(device, queue, width, height, s));
                    drop(guard);
                    if let Some(worker) = worker {
                        if trace {
                            log::info!(target: "tracedraw::edge_trace",
                                "extreme scene prepared revision={revision} elapsed_ms={}",
                                started.elapsed().as_millis());
                        }
                        worker.run(page, &ctx, rx, tx, prepared);
                    } else {
                        drop(tx);
                    }
                    ctx.request_repaint();
                })
                .ok()?;
            self.0 = Some(Session {
                bitmap: None,
                _lifetime: lifetime,
                doc: weak,
                page,
                revision,
                size: (width, height),
                state,
                requests,
                replies,
                ids: [None; 2],
                front: None,
                underlay: None,
                pending: false,
                failed: false,
            });
        }
        self.0.as_mut()?.frame(view, (width, height))
    }
}

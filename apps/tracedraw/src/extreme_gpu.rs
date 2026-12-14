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
    texture: wgpu::Texture,
    view: ViewTransform,
    slot: usize,
    underlay: Option<Arc<Document>>,
}

#[derive(Clone)]
struct Resident {
    texture: wgpu::Texture,
    rect: tracedraw_core::geometry::Rect,
    key: (u32, bool),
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
    if cache.len() >= 2 {
        cache.remove(0);
    }
    cache.push(entry.clone());
    Some(entry)
}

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
        let targets = std::array::from_fn(|_| {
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
        });
        let renderer = MapRenderer::new(&device, targets.first()?).ok()?;
        Some(Self {
            device,
            queue,
            targets,
            renderer,
            scene,
        })
    }

    fn run(
        mut self,
        page: PageId,
        ctx: &Context,
        requests: mpsc::Receiver<ViewTransform>,
        replies: mpsc::Sender<Ready>,
    ) {
        let mut slot = 0;
        let mut anchor = None;
        let mut idle = None;
        let mut lower = self.scene.take_underlay();
        let base = lower.as_deref().and_then(|doc| {
            if std::env::var_os("TRACEDRAW_EXTREME_MATRIX").as_deref()
                != Some(std::ffi::OsStr::new("0"))
            {
                BitmapBase::split_filters(doc, page)
            } else {
                BitmapBase::split(doc, page)
            }
        });
        let mut alternate = None;
        let mut separated = false;
        // Keep both the original and reduced snapshots stable across zooms.
        let mut reduced = [None, None];
        let mut images = Vec::new();
        let mut compacted = false;
        let mut pressure_check = None;
        let draw = |s: &mut _, w, h, c| self.scene.draw(s, w, h, c);
        loop {
            // A new drag takes priority over speculative work. Never wait for
            // completion on the UI thread or submit a backlog of camera moves.
            let view = if let Some((base, motion)) = idle {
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
            if separated != bitmap.is_some() {
                if alternate.is_some() {
                    std::mem::swap(&mut lower, &mut alternate);
                } else {
                    let (Some(base), Some(snapshot)) = (&base, &mut lower) else {
                        break;
                    };
                    // The initial snapshot is unique. Preserve it only when
                    // switching modes after an earlier frame was published.
                    if Arc::strong_count(snapshot) > 1 || Arc::weak_count(snapshot) > 0 {
                        alternate = Some(snapshot.clone());
                    }
                    if base.set_cpu_bitmap(snapshot, bitmap.is_none()).is_none() {
                        break;
                    }
                }
                separated = bitmap.is_some();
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
                    texture: t.clone(),
                    view,
                    slot,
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
    requests: mpsc::Sender<ViewTransform>,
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
    fn frame(&mut self, view: ViewTransform) -> Option<(TextureId, ViewTransform)> {
        if self.failed {
            return None;
        }
        match self.replies.try_recv() {
            Ok(frame) => {
                self.pending = false;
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
                let id = self.ids.get_mut(frame.slot)?.get_or_insert_with(|| {
                    let v = frame.texture.create_view(&Default::default());
                    self.state.renderer.write().register_native_texture(
                        &self.state.device,
                        &v,
                        wgpu::FilterMode::Linear,
                    )
                });
                self.underlay = frame.underlay;
                self.front = Some((*id, frame.view));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.failed = true;
                self.front = None;
                self.underlay = None;
                return None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if !self.pending && self.front.is_none_or(|(_, v)| camera(v) != camera(view)) {
            self.requests.send(view).ok()?;
            self.pending = true;
        }
        self.front
    }
}

#[derive(Default)]
pub(crate) struct Canvas(Option<Session>);

impl Canvas {
    pub(crate) fn awaiting_first(&self) -> bool {
        self.0.as_ref().is_some_and(|s| s.pending && s.front.is_none() && !s.failed)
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
                || s.size != (width, height)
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
                                MapScene::new(&doc, page)
                            }
                        })
                        .filter(|_| active.strong_count() != 0)
                        .and_then(|s| Worker::new(device, queue, width, height, s));
                    drop(guard);
                    if let Some(worker) = worker {
                        worker.run(page, &ctx, rx, tx);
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
        self.0.as_mut()?.frame(view)
    }
}

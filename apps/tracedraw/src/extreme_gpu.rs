//! Direct, double-buffered map presentation on the window's wgpu device.
use std::sync::{mpsc, Arc, Weak};
use std::time::Duration;
#[cfg(test)]
mod tests;
mod zoom;
use eframe::{egui_wgpu::RenderState, wgpu};
use egui::{Context, TextureId};
use tracedraw_core::{Document, PageId};
use tracedraw_render::{
    extreme::{
        Camera,
        viewport::{ImagePyramid, Viewport},
    },
    extreme_scene::{BitmapBase, LabelCache, MapScene},
    ViewTransform,
};

// Use the existing two workers only when the initial scene has enough
// headroom. The per-view band safety and scratch budget checks still apply.
fn cold_bands(threads: usize, free: Option<usize>) -> bool {
    threads >= 4 && free.is_some_and(|bytes| bytes >= 768 << 20)
}

#[test]
fn cold_bands_leave_room_for_input_and_surface_memory() {
    assert!(!cold_bands(3, Some(1024 << 20)));
    assert!(!cold_bands(4, None));
    assert!(!cold_bands(4, Some((768 << 20) - 1)));
    assert!(cold_bands(4, Some(768 << 20)));
}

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
    // A handle to the same immutable texture retained by the worker.
    preserved: Option<(Camera, usize, wgpu::Texture)>,
    bitmap: Option<Resident>,
    // The first notification can carry just the immutable underlay and
    // its matching bitmap. It never acknowledges a camera request.
    top: Option<(wgpu::Texture, ViewTransform, usize)>,
    window: Option<Arc<Document>>,
    underlay: Option<Arc<Document>>,
}

#[derive(Clone)]
struct Resident {
    texture: wgpu::Texture,
    rect: tracedraw_core::geometry::Rect,
    key: (u32, bool),
    // Share the worker's level calculation and isolated bitmap without
    // registering the window as an additional visible layer.
    preview: Option<(Arc<BitmapBase>, Arc<Document>)>,
}

#[cfg(test)]
use tracedraw_render::extreme::{Work, viewport::keep_small_mips};

#[test]
fn three_map_mips_fit_only_within_the_small_texture_budget() {
    assert!(keep_small_mips(750 * 750 + 1500 * 1500 + 3000 * 3000));
    assert!(!keep_small_mips(4096 * 4096 + 2048 * 2048 + 1024 * 1024));
}

fn window_needed(base: &BitmapBase, zoom: f64, limit: u32) -> bool {
    base.level(zoom, limit).is_none() && tracedraw_render::smooth_bitmaps()
}

fn resident_image(
    base: &BitmapBase,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    zoom: f64,
    cache: &mut ImagePyramid,
) -> Option<Resident> {
    let level = base.level(zoom, device.limits().max_texture_dimension_2d)?;
    let key = (level, level > 0 && tracedraw_render::sharpen_reduced());
    let texture = if let Some(hit) = cache.get(key) {
        if crate::raster::edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace", "extreme mip hit key={key:?}");
        }
        hit
    } else {
        let image = base.pixels(level, key.1)?;
        let texture = cache.upload(
            device, queue, key, (image.width(), image.height()), image.data(), base.matrices(level),
        )?;
        if crate::raster::edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace", "extreme mip upload key={key:?} bytes={}", image.data().len());
        }
        texture
    };
    Some(Resident { texture, rect: base.rect, key, preview: None })
}

// The source has passed BitmapBase's independent layer checks. Keep
// the shared PNG, without cloning the layers above it.
fn bitmap_page(doc: &Document, page: PageId) -> Option<Arc<Document>> {
    let p = doc.page(page).ok()?;
    let mut layer = p.layers.first()?.clone();
    layer.visible = true;
    let mut result = Document::new("bitmap", p.size);
    let target = result.pages.first_mut()?;
    target.id = page;
    target.layers = vec![layer];
    Some(Arc::new(result))
}

// A move can start a new scene at a zoom where the full bitmap cannot
// reside on the GPU. Reuse the independent window only after verifying
// the new layer, including the image bytes, transform and effects.
fn matching_window(
    lower: &Document, page: PageId, previous: &Arc<Document>,
) -> Option<Arc<Document>> {
    let current = bitmap_page(lower, page)?;
    (current.page(page).ok()? == previous.page(page).ok()?).then(|| previous.clone())
}

struct PreparedBase {
    window: Option<Arc<Document>>,
    base: Option<Arc<BitmapBase>>,
    images: ImagePyramid,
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
            base: base.map(Arc::new),
            window: None,
            images: ImagePyramid::default(),
            separated: false,
        }
    }

    fn publish(
        &mut self,
        lower: &mut Arc<Document>,
        page: PageId,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        zoom: f64,
        prior_window: Option<&Arc<Document>>,
    ) -> Ready {
        // Decide bitmap visibility before sharing the snapshot. The worker
        // keeps this exact Arc and resident cache, even if a later zoom
        // requires switching back to an embedded CPU bitmap.
        let mut bitmap = self
            .base
            .as_ref()
            .filter(|_| tracedraw_render::smooth_bitmaps())
            .and_then(|base| {
                let bitmap = if window_needed(base, zoom, device.limits().max_texture_dimension_2d)
                    && base.matrices(0).is_none() && prior_window.is_none()
                {
                    // Start deep views with a small bridge. The first real
                    // camera requests the native window independently.
                    let scale = 256.0 / base.rect.width().max(base.rect.height());
                    resident_image(base, device, queue, scale, &mut self.images)?
                } else {
                    resident_image(base, device, queue, zoom, &mut self.images)?
                };
                base.set_cpu_bitmap(lower, false)?;
                Some(bitmap)
            });
        let window = prior_window.and_then(|previous| {
            let base = self.base.as_ref()?;
            if bitmap.is_some() || !tracedraw_render::smooth_bitmaps() || base.matrices(0).is_some() {
                return None;
            }
            let window = matching_window(lower, page, previous)?;
            base.set_cpu_bitmap(lower, false)?;
            Some(window)
        });
        self.separated = bitmap.is_some() || window.is_some();
        self.window = window.clone();
        if bitmap.as_ref().is_some_and(|r| keep_overview(
            u64::from(r.texture.width()) * u64::from(r.texture.height()), None,
        )) && self.base.as_ref().is_some_and(|b| b.matrices(0).is_none()) {
            self.window = bitmap_page(lower, page);
            if let Some(resident) = &mut bitmap {
                resident.preview = self.base.clone().zip(self.window.clone());
            }
        }
        Ready {
            preserved: None,
            top: None,
            window,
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

type RenderRequest = (ViewTransform, (u32, u32), Option<std::time::Instant>);

// A wakeup represents one output slot. Replace the view only before
// the worker claims it, never while drawing or after immediate reuse.
#[derive(Default)]
struct Mailbox(
    std::sync::Mutex<Option<(RenderRequest, bool)>>,
);

struct Wake(Weak<Mailbox>);

// An ordinary reply transfers ownership to the UI. A promoted reply
// contains a filtered copy, so its complete source must stay on the worker.
fn park_lower(lower: &mut Option<Arc<Document>>, reply: Option<&Arc<Document>>) -> Option<Weak<Document>> {
    let source = lower.as_ref()?;
    if !Arc::ptr_eq(source, reply?) { return None; }
    let weak = Arc::downgrade(source);
    *lower = None;
    Some(weak)
}

#[test]
fn parked_lower_does_not_pin_the_ui_snapshot_or_discard_a_promoted_source() {
    let reply = Arc::new(Document::new("base", tracedraw_core::Size::new(1., 1.)));
    let mut worker = Some(reply.clone());
    let filtered = Arc::new((*reply).clone());
    assert!(park_lower(&mut worker, Some(&filtered)).is_none());
    assert!(worker.is_some());
    let parked = park_lower(&mut worker, Some(&reply)).unwrap();
    assert_eq!(Arc::strong_count(&reply), 1);
    assert!(Arc::ptr_eq(&parked.upgrade().unwrap(), &reply));
    drop(reply);
    assert!(parked.upgrade().is_none());
}

// Share the camera FIFO without pinning intermediate document revisions.
// A later move may supersede the weak reference before the worker wakes.
enum WorkItem {
    Camera(Wake),
    Lower(Weak<Document>),
}

impl Mailbox {
    fn enqueue(self: &Arc<Self>, request: RenderRequest, pinned: bool) -> Option<Wake> {
        *self.0.try_lock().ok()? = Some((request, pinned));
        Some(Wake(Arc::downgrade(self)))
    }

    fn update(&self, view: ViewTransform, size: (u32, u32)) {
        // A contended slot is already being claimed. Never block the UI.
        let Ok(mut slot) = self.0.try_lock() else { return };
        let Some(((queued, target, sent), false)) = slot.as_mut() else { return };
        if !exact_zoom_return(*queued, view, *target, size) {
            *queued = view;
            *target = size;
            *sent = sent.map(|_| std::time::Instant::now());
        }
    }
}

impl Wake {
    fn peek(&self) -> Option<RenderRequest> {
        let mailbox = self.0.upgrade()?;
        let slot = mailbox.0.lock().ok()?;
        slot.as_ref().map(|(request, _)| *request)
    }

    fn claim(&self) -> Option<RenderRequest> {
        let mailbox = self.0.upgrade()?;
        let mut slot = mailbox.0.lock().ok()?;
        slot.take().map(|(request, _)| request)
    }
}

#[test]
fn queued_views_coalesce_until_claimed_but_pinned_returns_stay_exact() {
    let mailbox = Arc::new(Mailbox::default());
    let a = ViewTransform { zoom: 1., origin_x: 1., origin_y: 2., stretch_y: 1. };
    let b = ViewTransform { zoom: 2., origin_x: 3., ..a };
    let request = (a, (800, 600), None);
    let wake = mailbox.enqueue(request, false).unwrap();
    assert_eq!(wake.peek().unwrap().1, (800, 600));
    mailbox.update(b, (900, 600));
    let (actual, size, _) = wake.claim().unwrap();
    assert!(exact_zoom_return(actual, b, size, (900, 600)));
    mailbox.update(a, (800, 600));
    assert!(mailbox.0.lock().unwrap().is_none());
    let pinned = mailbox.enqueue(request, true).unwrap();
    mailbox.update(b, (900, 600));
    let (actual, size, _) = pinned.claim().unwrap();
    assert!(exact_zoom_return(actual, a, size, (800, 600)));
    let stale = mailbox.enqueue(request, true).unwrap();
    drop(mailbox);
    assert!(stale.claim().is_none());
}

// A denied spare scene must not skip the one idle call which releases
// pressure-sensitive GPU caches. Conversely, a stale healthy UI sample
// must not admit guard work after the worker has measured low headroom.
fn idle_guard_allowed(spare: bool, free: Option<u64>) -> bool {
    spare && free.is_none_or(|bytes| bytes >= 768 << 20)
}

fn retry_idle_guard(spare: bool, free: Option<u64>, retried: bool) -> bool {
    !retried && spare && free.is_some_and(|bytes| bytes > 384 << 20 && bytes < 768 << 20)
}

#[test]
fn temporary_zoom_pressure_allows_one_recheck_without_lowering_the_budget() {
    let free = Some(541_047_116);
    assert!(!idle_guard_allowed(true, free));
    assert!(retry_idle_guard(true, free, false));
    assert!(!retry_idle_guard(true, free, true));
    assert!(!retry_idle_guard(false, free, false));
    assert!(!retry_idle_guard(true, Some(384 << 20), false));
    assert!(!retry_idle_guard(true, None, false));
}

#[test]
fn cold_bands_leave_room_before_idle_preparation() {
    assert!(!idle_guard_allowed(false, None));
    assert!(!idle_guard_allowed(false, Some(1024 << 20)));
    assert!(!idle_guard_allowed(true, Some(384 << 20)));
    assert!(!idle_guard_allowed(true, Some(565_403_648)));
    assert!(!idle_guard_allowed(true, Some((768 << 20) - 1)));
    assert!(idle_guard_allowed(true, Some(768 << 20)));
    assert!(idle_guard_allowed(true, None));
}

struct Worker {
    device: wgpu::Device,
    queue: wgpu::Queue,
    viewport: Viewport,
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
        let viewport = Viewport::new(&device, width, height).ok()?;
        Some(Self { device, queue, viewport, scene })
    }

    fn run(
        mut self,
        page: PageId,
        ctx: &Context,
        requests: mpsc::Receiver<WorkItem>,
        replies: mpsc::Sender<Ready>,
        prepared: Option<PreparedBase>,
        filter: (Arc<std::sync::OnceLock<zoom::Filter>>, wgpu::TextureFormat),
    ) -> Viewport {
        let mut lower = self.scene.take_underlay();
        let mut pending_lower = None;
        let PreparedBase {
            base,
            images,
            window,
            mut separated,
        } = prepared.unwrap_or_else(|| PreparedBase::new(lower.as_deref(), page));
        let mut alternate = None;
        // Keep both the original and reduced snapshots stable across zooms.
        let mut reduced = [None, None];
        *self.viewport.images() = images;
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        self.viewport.set_cold_bands(
            std::env::var_os("TRACEDRAW_COLD_BANDS").is_none_or(|v| v != "0")
                && cold_bands(threads, tracedraw_render::render_memory_headroom()),
        );
        let mut suppressed = false;
        let mut retry_guard = false;
        let mut anchors = ReturnAnchors::default();
        let mut warm_pending = false;
        let mut warm_done = window.is_none();
        let draw = |s: &mut _, w, h, c| self.scene.draw(s, w, h, c);
        let atlas = self.scene.atlas_enabled();
        let draw_atlas = |s: &mut _, resources: &mut _, w, h, c| {
            self.scene.draw_atlas(s, resources, w, h, c);
            Ok(())
        };
        loop {
            // A new drag takes priority over speculative work. Never wait for
            // completion on the UI thread or submit a backlog of camera moves.
            let wake = if warm_pending {
                // Only warm after a submitted view and a quiet interval. The
                // GL context is never used for this CPU source index.
                match requests.recv_timeout(Duration::from_millis(350)) {
                    Ok(view) => view,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        warm_pending = false;
                        warm_done = true;
                        if let Some(source) = base.as_ref() {
                            source.warm_source();
                        }
                        continue;
                    }
                }
            } else if let Some(delay) = self.viewport.idle_delay().filter(|_| {
                // Reuse the CPU cache pressure watcher. Wait for a real
                // request instead of waking every 60 ms to speculate.
                !suppressed
            }) {
                // A full underlay can briefly consume the spare memory.
                // Recheck once after it settles, interruptible by input.
                let timeout = if retry_guard { delay.max(Duration::from_millis(650)) } else { delay };
                match requests.recv_timeout(timeout) {
                    Ok(view) => view,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let spare = crate::raster::allow_spare_scene(ctx);
                        // A new camera request can consume most of the previous
                        // margin. Never pass unknown headroom during a debounce
                        // interval: that would admit speculation after a denial.
                        // Only the idle worker samples here, never the input path.
                        let free = tracedraw_render::render_memory_headroom().map(|bytes| bytes as u64);
                        if retry_idle_guard(spare, free, retry_guard) {
                            retry_guard = true;
                            continue;
                        }
                        let retried = std::mem::take(&mut retry_guard);
                        if !idle_guard_allowed(spare, free) || (retried && free.is_none()) {
                            suppressed = true;
                            if crate::raster::edge_trace_enabled() {
                                log::info!(target: "tracedraw::edge_trace",
                                    "extreme idle suppressed spare={spare} free_bytes={free:?}");
                            }
                            // Give the viewport one chance to compact under
                            // critical pressure before blocking on input.
                            if !free.is_some_and(|bytes| bytes <= 384 << 20) {
                                continue;
                            }
                        }
                        if atlas {
                            self.viewport.idle_step_atlas(&self.device, &self.queue, free, draw_atlas);
                        } else {
                            self.viewport.idle_step(&self.device, &self.queue, free, draw);
                        }
                        continue;
                    }
                }
            } else if let Ok(next) = requests.recv() {
                next
            } else {
                break;
            };
            let wake = match wake {
                WorkItem::Camera(wake) => wake,
                WorkItem::Lower(source) => {
                    // Release both stale bitmap modes even if no further
                    // camera input arrives. Do not render or claim a slot.
                    lower = None;
                    pending_lower = Some(source);
                    alternate = None;
                    reduced = [None, None];
                    continue;
                }
            };
            let Some((preview, _, preview_sent)) = wake.peek() else { break };
            if let Some(source) = pending_lower.take() {
                let Some(current) = source.upgrade() else { break };
                lower = Some(current);
            }
            suppressed = false;
            retry_guard = false;
            let queued = preview_sent.map_or(0, |t| t.elapsed().as_micros());
            let mut load = |zoom| base
                .as_ref()
                .filter(|_| tracedraw_render::smooth_bitmaps())
                .and_then(|base| {
                    resident_image(base, &self.device, &self.queue, zoom, self.viewport.images())
                });
            // Leave unpinned requests replaceable throughout cold decoding.
            let mut bitmap = load(preview.zoom);
            let Some((view, size, sent)) = wake.claim() else { break };
            let c = camera(view);
            if view.zoom != preview.zoom {
                bitmap = load(c.zoom);
            }
            let queue_us = if sent == preview_sent { queued } else { 0 };
            if wake.0.strong_count() == 0 { break; }
            let bitmap_us = sent.map_or(0, |t| t.elapsed().as_micros().saturating_sub(queue_us));
            if let Some(resident) = &mut bitmap {
                resident.preview = base.clone().zip(window.clone());
            }
            let detail = window.as_ref().filter(|_| bitmap.is_none() && tracedraw_render::smooth_bitmaps());
            if select_bitmap_mode(
                &mut lower,
                &mut alternate,
                base.as_deref(),
                &mut separated,
                bitmap.is_some() || detail.is_some(),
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
            // Ready, then the session, owns this snapshot until the next
            // camera is claimed. A move supersedes the weak key via Lower.
            pending_lower = park_lower(&mut lower, underlay.as_ref());
            // Resolve all lower layers for this exact camera before publishing
            // an anchor. The live viewport and its next slot stay untouched.
            anchors.resize(size);
            if let Some((slot, texture)) = anchors.get(c) {
                if let Some(sent) = sent {
                    log::info!(target: "tracedraw::edge_trace",
                        "extreme anchor camera={c:?} slot={slot} total_us={}", sent.elapsed().as_micros());
                }
                if replies.send(Ready {
                    preserved: None,
                    window: detail.cloned(),
                    bitmap,
                    top: Some((texture, view, slot)),
                    underlay,
                }).is_err() {
                    break;
                }
                ctx.request_repaint();
                continue;
            }
            let preserved = anchors.before_write(&mut self.viewport, &self.device, c);
            let allow_bands = self.scene.allow_parallel_bands(c.zoom)
                && crate::raster::allow_spare_scene(ctx);
            let before_render = sent.map(|t| t.elapsed().as_micros());
            let result = if atlas {
                self.viewport.render_atlas_with_bands(
                    &self.device, &self.queue, size, c, allow_bands, draw_atlas,
                )
            } else {
                self.viewport.render_with_bands(
                    &self.device, &self.queue, size, c, allow_bands, draw,
                )
            };
            let Ok(frame) = result else {
                break;
            };
            if let (Some(sent), Some(before)) = (sent, before_render) {
                let viewport_us = sent.elapsed().as_micros().saturating_sub(before);
                let underlay_us = before.saturating_sub(queue_us + bitmap_us);
                log::info!(target: "tracedraw::edge_trace",
                    "extreme viewport zoom={} bands_allowed={allow_bands} atlas={atlas} underlay_us={underlay_us} viewport_us={viewport_us}", c.zoom);
                log::info!(target: "tracedraw::edge_trace",
                    "extreme submit camera={c:?} slot={} reuse={} work={:?} mip={:?} queue_us={queue_us} bitmap_us={bitmap_us} total_us={}",
                    frame.slot, frame.reused, frame.work, bitmap.as_ref().map(|b| b.key), sent.elapsed().as_micros());
            }
            anchors.record(frame.slot, c, &frame.texture);
            // The UI submits sampling on the same queue after this message.
            if replies
                .send(Ready {
                    preserved,
                    window: detail.cloned(),
                    bitmap,
                    top: Some((frame.texture, view, frame.slot)),
                    underlay,
                })
                .is_err()
            {
                break;
            }
            ctx.request_repaint();
            warm_pending = !warm_done;
            // Compile off the UI thread after the first exact frame is available.
            // Other framebuffer formats keep egui's own gamma conversion.
            if !filter.1.is_srgb() && filter.0.get().is_none() {
                filter.0.get_or_init(|| zoom::Filter::new(&self.device, filter.1));
                ctx.request_repaint();
            }
        }
        self.viewport
    }
}

// Slots 0 and 1 belong to the viewport. Before a third distinct camera
// overwrites one, preserve the overview and a pan or zoom turnaround.
// Slots 2 and 3 are immutable until resize or session replacement. This
// keeps egui registrations valid even when a newer gesture is in flight.
#[derive(Default)]
struct ReturnAnchors {
    size: (u32, u32),
    live: [Option<(Camera, wgpu::Texture)>; 2],
    next: usize,
    saved: [Option<(Camera, wgpu::Texture)>; 2],
}

// Budget the exact RGBA8 viewport rather than rejecting every machine
// below a fixed free-memory threshold. Include row and allocation padding
// conservatively. Both saved slots have the same dimensions until resize.
fn anchor_bytes((width, height): (u32, u32)) -> Option<usize> {
    if width == 0 || height == 0 {
        return None;
    }
    let stride = (width as usize).checked_mul(4)?.checked_next_multiple_of(256)?;
    stride.checked_mul(height as usize)?.checked_next_multiple_of(64 << 10)
}

fn anchor_fits(size: (u32, u32), saved: usize, free: Option<usize>) -> bool {
    let (Some(bytes), Some(free)) = (anchor_bytes(size), free) else {
        return false;
    };
    // Limit both snapshots together to about 4% of current physical and
    // commit headroom, including any still-live first snapshot. Even with
    // abundant RAM cap the working set at two 4K frames.
    let budget = (free / 24).min(64 << 20);
    saved < 2 && bytes <= budget / (saved + 1)
}

// Do not spend the second immutable slot on a wheel step between the
// overview and the most recently drawn view. A pan at the same scale or
// a change of zoom direction identifies a useful return point.
fn keep_return_scale(overview: Option<f64>, outgoing: f64, newer: f64) -> bool {
    let Some(start) = overview else { return true };
    (outgoing > start && outgoing >= newer) || (outgoing < start && outgoing <= newer)
}

#[test]
fn return_slots_skip_intermediate_wheel_steps_before_panning() {
    assert!(keep_return_scale(None, 0.222, 0.255));
    let overview = Some(0.222);
    assert!(!keep_return_scale(overview, 0.255, 0.337));
    assert!(!keep_return_scale(overview, 0.337, 0.446));
    assert!(keep_return_scale(overview, 0.446, 0.446));
    assert!(keep_return_scale(overview, 0.446, 0.388));
    assert!(!keep_return_scale(overview, 0.19, 0.16));
    assert!(keep_return_scale(overview, 0.16, 0.19));
    assert!(!keep_return_scale(overview, 0.222, 0.222));
}

impl ReturnAnchors {
    fn resize(&mut self, size: (u32, u32)) {
        if self.size != size {
            *self = Self { size, ..Self::default() };
        }
    }

    fn get(&self, camera: Camera) -> Option<(usize, wgpu::Texture)> {
        self.saved.iter().enumerate().find_map(|(index, entry)| {
            let (old, texture) = entry.as_ref()?;
            (*old == camera).then(|| (index + 2, texture.clone()))
        })
    }

    fn record(&mut self, slot: usize, camera: Camera, texture: &wgpu::Texture) {
        if let Some(entry) = self.live.get_mut(slot) {
            *entry = Some((camera, texture.clone()));
            self.next = slot ^ 1;
        }
    }

    fn before_write(
        &mut self, viewport: &mut Viewport, device: &wgpu::Device, target: Camera,
    ) -> Option<(Camera, usize, wgpu::Texture)> {
        let (old, src) = self.live.get(self.next)?.as_ref()?;
        let (newer, _) = self.live.get(self.next ^ 1)?.as_ref()?;
        let index = self.saved.iter().position(Option::is_none)?;
        let overview = self.saved.iter().flatten().next().map(|(c, _)| c.zoom);
        if !keep_return_scale(overview, old.zoom, newer.zoom)
            || self.live.iter().flatten().any(|(c, _)| *c == target)
            || src.format() != wgpu::TextureFormat::Rgba8Unorm
            || !anchor_fits(
                self.size,
                index,
                tracedraw_render::render_memory_headroom(),
            )
        {
            return None;
        }
        let entry = self.saved.get_mut(index)?;
        // Require the pinned viewport's ownership transfer. A stale handle
        // cannot protect a slot and must never become a saved return image.
        if !viewport.detach_output(device, src) {
            return None;
        }
        *entry = Some((*old, src.clone()));
        Some((*old, index + 2, src.clone()))
    }
}

#[test]
fn exact_zoom_return_caps_both_anchors_under_pressure() {
    let map = (1109, 617);
    let room = anchor_bytes(map).unwrap() * 24;
    assert!(anchor_fits(map, 0, Some(room)));
    assert!(!anchor_fits(map, 0, Some(room - 1)));
    assert!(!anchor_fits(map, 0, None));
    assert!(!anchor_fits((3840, 2160), 0, Some(room)));
    assert!(!anchor_fits((u32::MAX, u32::MAX), 0, Some(usize::MAX)));
    assert!(!anchor_fits((0, 617), 0, Some(room)));
    assert!(!anchor_fits(map, 1, Some(room)));
    assert!(anchor_fits(map, 1, Some(2 * room)));
    assert!(!anchor_fits(map, 2, Some(usize::MAX)));
    assert!(anchor_fits((3840, 2160), 1, Some(2usize << 30)));
    assert!(!anchor_fits((7680, 4320), 0, Some(usize::MAX)));
}

#[test]
fn exact_zoom_return_keeps_the_map_overview_with_limited_headroom() {
    // Headroom observed when the map first displaced its overview.
    let map = (1109, 617);
    assert_eq!(anchor_bytes(map), Some(44 * 65536));
    assert!(anchor_fits(map, 0, Some(388_190_208)));
    assert!(anchor_fits(map, 1, Some(475_742_208)));
    assert!(!anchor_fits(map, 0, Some(35_360_768)));
}

// Metadata for the other output already owned by the viewport or anchors.
// The bitmap handle refers to the original mip, never a copy of its pixels.
#[derive(Clone)]
struct ZoomReturn {
    top: (TextureId, ViewTransform),
    bitmap: Option<Resident>,
    window: Option<Arc<Document>>,
    underlay: Option<Arc<Document>>,
}

fn exact_zoom_return(previous: ViewTransform, view: ViewTransform, size: (u32, u32), target: (u32, u32)) -> bool {
    size == target && camera(previous) == camera(view) && previous.stretch_y == view.stretch_y
}

fn matching_return<'a>(
    previous: Option<&'a ZoomReturn>,
    preserved: &'a [Option<ZoomReturn>; 2],
    view: ViewTransform,
    size: (u32, u32),
    target: (u32, u32),
) -> Option<&'a ZoomReturn> {
    previous.into_iter().chain(preserved.iter().flatten()).find(|saved| {
        exact_zoom_return(saved.top.1, view, size, target)
            && (saved.bitmap.is_none() || tracedraw_render::smooth_bitmaps())
    })
}

#[test]
fn exact_zoom_return_after_two_pans_uses_the_preserved_registration() {
    let view = ViewTransform { zoom: 9., origin_x: 30., origin_y: 60., stretch_y: 1. };
    let make = |id, x| ZoomReturn {
        top: (TextureId::User(id), ViewTransform { origin_x: x, ..view }),
        bitmap: None,
        window: None,
        underlay: None,
    };
    let size = (1109, 617);
    let previous = make(1, 557.);
    let saved = [None, Some(make(3, 30.))];
    let get = |v, target| matching_return(Some(&previous), &saved, v, size, target).map(|r| r.top.0);
    assert_eq!(get(view, size), Some(TextureId::User(3)));
    assert_eq!(get(previous.top.1, size), Some(TextureId::User(1)));
    assert_eq!(get(ViewTransform { origin_x: 31., ..view }, size), None);
    assert_eq!(get(view, (1108, 617)), None);
}

#[test]
fn exact_zoom_return_rejects_shift_and_resize() {
    let view = ViewTransform { zoom: 0.5, origin_x: 297., origin_y: 567., stretch_y: 1. };
    let size = (1109, 617);
    assert!(exact_zoom_return(view, view, size, size));
    assert!(!exact_zoom_return(view, view, size, (1109, 618)));
    assert!(!exact_zoom_return(view, ViewTransform { origin_x: 298., ..view }, size, size));
    assert!(!exact_zoom_return(view, ViewTransform { zoom: 0.51, ..view }, size, size));
}

struct Session {
    previous: Option<ZoomReturn>,
    preserved: [Option<ZoomReturn>; 2],
    bitmap: Option<(Resident, TextureId)>,
    overview: Option<(Resident, TextureId)>,
    doc: Weak<Document>,
    fonts: Option<u64>,
    retired: Option<mpsc::Receiver<Viewport>>,
    last_lower_move: Option<tracedraw_core::MoveChange>,
    page: PageId,
    revision: u64,
    size: (u32, u32),
    state: RenderState,
    requests: mpsc::Sender<WorkItem>,
    mailbox: Arc<Mailbox>,
    replies: mpsc::Receiver<Ready>,
    ids: [Option<(TextureId, wgpu::TextureView)>; 4],
    filter: Arc<std::sync::OnceLock<zoom::Filter>>,
    scaled: Option<(TextureId, f32, egui::epaint::PaintCallback)>,
    front: Option<(TextureId, ViewTransform)>,
    window: Option<Arc<Document>>,
    underlay: Option<Arc<Document>>,
    pending: bool,
    failed: bool,
}

fn keep_overview(pixels: u64, previous: Option<u64>) -> bool {
    pixels <= 1024 * 1024 && previous.is_none_or(|old| pixels < old)
}

#[test]
fn overview_retains_only_one_small_mip() {
    assert!(keep_overview(750 * 750, None));
    assert!(!keep_overview(1500 * 1500, None));
    assert!(!keep_overview(750 * 750, Some(512 * 512)));
    assert!(keep_overview(512 * 512, Some(750 * 750)));
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut renderer = self.state.renderer.write();
        if let Some((_, id)) = &self.bitmap {
            renderer.free_texture(id);
        }
        if let Some((_, id)) = &self.overview {
            renderer.free_texture(id);
        }
        for (id, _) in self.ids.iter().flatten() {
            renderer.free_texture(id);
        }
    }
}

impl Session {
    fn set_base(&mut self, bitmap: Option<Resident>, underlay: Option<Arc<Document>>) {
        // A windowed bitmap keeps the resident mip bound as an overview.
        // Promote that binding before releasing a temporary large bridge.
        if self.bitmap.is_none() && self.overview.as_ref().zip(bitmap.as_ref())
            .is_some_and(|((old, _), next)| old.texture == next.texture)
        {
            // Reuse the registration, but follow the new source snapshot.
            self.bitmap = self.overview.take();
            if let (Some((registered, _)), Some(next)) = (&mut self.bitmap, bitmap) {
                registered.preview = next.preview;
            }
            self.underlay = underlay;
            return;
        }
        if self.bitmap.as_ref().map(|(r, _)| &r.texture)
            != bitmap.as_ref().map(|r| &r.texture)
        {
            let mut painter = self.state.renderer.write();
            let split = bitmap.is_none() && self.window.is_some();
            // An oversized bridge is needed only while the CPU owns the
            // bitmap. Release it when returning to a resident GPU level.
            if !split && self.overview.as_ref().is_some_and(|(r, _)|
                u64::from(r.texture.width()) * u64::from(r.texture.height()) > 1024 * 1024)
            {
                if let Some((_, id)) = self.overview.take() {
                    painter.free_texture(&id);
                }
            }
            if let Some((resident, id)) = self.bitmap.take() {
                // Keep the smallest existing mip registration for holes in
                // the CPU picture. No readback, upload or texture copy.
                let area = u64::from(resident.texture.width()) * u64::from(resident.texture.height());
                // A cold handoff can start without a small overview. Keep
                // this registration alive until the windowed layer can
                // cover its first pan. No pixel copy or upload is needed.
                if (split && self.overview.is_none()) || keep_overview(area, self.overview.as_ref().map(|(old, _)| {
                    u64::from(old.texture.width()) * u64::from(old.texture.height())
                })) {
                    if let Some((_, old)) = self.overview.replace((resident, id)) {
                        painter.free_texture(&old);
                    }
                } else {
                    painter.free_texture(&id);
                }
            }
            self.bitmap = bitmap.map(|r| {
                let v = r.texture.create_view(&Default::default());
                let id = painter.register_native_texture(
                    &self.state.device,
                    &v,
                    wgpu::FilterMode::Linear,
                );
                (r, id)
            });
        } else if let (Some((registered, _)), Some(next)) = (&mut self.bitmap, bitmap) {
            registered.preview = next.preview;
        }
        self.underlay = underlay;
    }

    fn register_top(&mut self, slot: usize, texture: &wgpu::Texture) -> Option<TextureId> {
        let (id, view) = self.ids.get_mut(slot)?.get_or_insert_with(|| {
            let v = texture.create_view(&Default::default());
            let id = self.state.renderer.write().register_native_texture(
                &self.state.device, &v, wgpu::FilterMode::Linear,
            );
            (id, v)
        });
        // The same slot can now have a different render target even when
        // its dimensions have not changed. Keep the saved slot untouched.
        if view.texture() != texture {
            *view = texture.create_view(&Default::default());
            self.state.renderer.write().update_egui_texture_from_wgpu_texture(
                &self.state.device, view, wgpu::FilterMode::Linear, *id,
            );
        }
        Some(*id)
    }

    fn remember_zoom(&mut self, next: ViewTransform) {
        self.previous = self.front.filter(|(_, current)| camera(*current) != camera(next)).map(|top| ZoomReturn {
            top,
            bitmap: self.bitmap.as_ref().map(|(resident, _)| resident.clone()),
            window: self.window.clone(),
            underlay: self.underlay.clone(),
        });
    }

    fn frame(&mut self, view: ViewTransform, size: (u32, u32)) -> Option<(TextureId, ViewTransform)> {
        if self.failed {
            return None;
        }
        loop {
            match self.replies.try_recv() {
                Ok(frame) => {
                    // Capture the old binding before remember_zoom replaces it.
                    // Keep only a small resident mip or a windowed source.
                    if let Some((old, slot, texture)) = frame.preserved {
                        if let Some(mut saved) = self.previous.as_ref().filter(|prev| {
                            camera(prev.top.1) == old && prev.bitmap.as_ref().is_none_or(|b| {
                                u64::from(b.texture.width()) * u64::from(b.texture.height()) <= 1024 * 1024
                            })
                        }).cloned() {
                            saved.top.0 = self.register_top(slot, &texture)?;
                            *self.preserved.get_mut(slot.checked_sub(2)?)? = Some(saved);
                        }
                    }
                    if let Some((texture, actual, slot)) = &frame.top {
                        if (texture.width(), texture.height()) != self.size {
                            self.previous = None;
                            self.preserved = [None, None];
                        } else if self.front.is_some_and(|(_, v)| camera(v) != camera(*actual)) {
                            self.remember_zoom(*actual);
                        } else if self.front.is_some_and(|(id, _)| {
                            self.ids.get(*slot)
                                .and_then(Option::as_ref).is_none_or(|(other, _)| id != *other)
                        }) {
                            // A queued gesture returned to the front view. Its
                            // new slot has overwritten the saved zoom texture.
                            self.previous = None;
                        }
                    }
                    self.window = frame.window;
                    self.set_base(frame.bitmap, frame.underlay);
                    let Some((texture, actual, slot)) = frame.top else {
                        // The scene is still being built. Consume the completed
                        // frame in this pass if it already followed its preview.
                        continue;
                    };
                    self.pending = false;
                    if crate::raster::edge_trace_enabled() {
                        log::info!(target: "tracedraw::edge_trace", "extreme ready ms={} camera={:?} slot={slot} current={}", crate::raster::edge_trace_ms(), camera(actual), camera(actual) == camera(view));
                    }
                    let received = (texture.width(), texture.height());
                    if received != self.size {
                        let mut painter = self.state.renderer.write();
                        for id in &mut self.ids {
                            if let Some((old, _)) = id.take() {
                                painter.free_texture(&old);
                            }
                        }
                        self.scaled = None;
                        self.size = received;
                    }
                    let id = self.register_top(slot, &texture)?;
                    self.front = Some((id, actual));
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
        if self.pending {
            self.mailbox.update(view, size);
        } else if size != self.size || self.front.is_none_or(|(_, v)| camera(v) != camera(view)) {
            let sent = crate::raster::edge_trace_enabled().then(std::time::Instant::now);
            if sent.is_some() {
                log::info!(target: "tracedraw::edge_trace", "extreme request ms={} camera={:?} size={size:?}",
                    crate::raster::edge_trace_ms(), camera(view));
            }
            // The worker still acknowledges this camera and resolves its lower layers.
            // No other submission can overwrite this slot while pending.
            let hit = matching_return(
                self.previous.as_ref(), &self.preserved, view, self.size, size,
            ).cloned();
            let pinned = hit.is_some();
            self.requests.send(WorkItem::Camera(self.mailbox.enqueue((view, size, sent), pinned)?)).ok()?;
            self.pending = true;
            if let Some(saved) = hit {
                self.remember_zoom(view);
                self.window = saved.window;
                self.set_base(saved.bitmap, saved.underlay);
                self.front = Some(saved.top);
                if sent.is_some() {
                    log::info!(target: "tracedraw::edge_trace", "extreme immediate zoom ms={}", crate::raster::edge_trace_ms());
                }
            }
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
    assert!(!window_needed(&base, 1., 2));
    assert_eq!(window_needed(&base, 1., 1), tracedraw_render::smooth_bitmaps());
    let mut hidden = Arc::new(doc.clone());
    base.set_cpu_bitmap(&mut hidden, false).unwrap();
    let isolated = bitmap_page(&hidden, page).unwrap();
    assert_eq!(isolated.pages[0].layers, doc.pages[0].layers);
    assert!(Arc::ptr_eq(&matching_window(&doc, page, &isolated).unwrap(), &isolated));
    let mut changed = doc.clone();
    changed.pages[0].layers[0].shapes[0].opacity = 0.5;
    assert!(matching_window(&changed, page, &isolated).is_none());
    assert!(!hidden.pages[0].layers[0].visible);
    let stale = Arc::new(doc.clone());
    let (tx, rx) = mpsc::channel();
    assert!(tx.send(WorkItem::Lower(Arc::downgrade(&stale))).is_ok());
    assert!(tx.send(WorkItem::Lower(Arc::downgrade(&hidden))).is_ok());
    drop(stale);
    assert!(matches!(rx.try_recv(), Ok(WorkItem::Lower(d)) if d.upgrade().is_none()));
    assert!(matches!(rx.try_recv(), Ok(WorkItem::Lower(d)) if d.upgrade().is_some_and(|v| Arc::ptr_eq(&v, &hidden))));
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
pub(crate) struct Canvas(Option<Session>, Option<Transfer>);

struct Transfer {
    protected: Option<wgpu::Texture>,
    viewport: mpsc::Receiver<Viewport>,
    device: wgpu::Device,
    page: PageId,
    fonts: Option<u64>,
    damage: [tracedraw_render::extreme::kurbo::Rect; 2],
}

fn font_generation() -> Option<u64> {
    tracedraw_text::fonts_loaded().then(|| tracedraw_text::fonts().generation())
}

fn world_damage(r: tracedraw_core::geometry::Rect) -> Option<tracedraw_render::extreme::kurbo::Rect> {
    // Vello's spatial cache uses world coordinates with Y increasing downwards.
    (r.is_finite() && r.x0 < r.x1 && r.y0 < r.y1).then(|| {
        tracedraw_render::extreme::kurbo::Rect::new(r.x0, -r.y1, r.x1, -r.y0)
    })
}

#[test]
fn region_damage_flips_world_y_and_rejects_invalid_input() {
    use tracedraw_core::geometry::Rect;
    let r = world_damage(Rect::new(1., -3., 4., 9.)).unwrap();
    assert_eq!((r.x0, r.y0, r.x1, r.y1), (1., -9., 4., 3.));
    assert!(world_damage(Rect::new(0., 1., 0., 2.)).is_none());
    assert!(world_damage(Rect::new(0., 1., f64::INFINITY, 2.)).is_none());
}

impl Canvas {
    pub(crate) fn can_transfer(&self) -> bool {
        self.0.as_ref().is_some_and(|s| !s.pending && !s.failed && s.front.is_some()
            && s.fonts == font_generation()
            && std::env::var_os("TRACEDRAW_EXTREME_MIXED").as_deref() != Some(std::ffi::OsStr::new("1")))
    }

    pub(crate) fn reuse_upper(&mut self, doc: &Arc<Document>, change: tracedraw_core::MoveChange, page: PageId) -> bool {
        let revision = change.revision;
        let Some(s) = self.0.as_mut().filter(|s| s.page == page) else { return false };
        if s.revision.checked_add(1) != Some(revision) { return false; }
        let Some(lower) = s.underlay.as_mut() else { return false };
        let repeated = s.last_lower_move.is_some_and(|prev| {
            prev.revision == s.revision && prev.target == change.target
                && prev.layer == change.layer && prev.index == change.index
                && prev.after == change.before && change.after.is_finite()
                && change.before.as_coeffs().get(..4) == change.after.as_coeffs().get(..4)
        });
        // Discard obsolete lower snapshots before testing exclusivity.
        // Upper textures and the worker's camera anchors stay resident.
        let owners_before = Arc::strong_count(lower);
        s.previous = None;
        s.preserved = [None, None];
        let owners = Arc::strong_count(lower);
        let mode = if repeated && owners == 1 {
            // The same isolated shape has already passed the split proof.
            // Preserve the layer's chosen bitmap visibility. make_mut also
            // detaches weak keys, so no earlier revision aliases this one.
            let Ok(p) = Arc::make_mut(lower).page_mut(page) else { return false };
            let Some(shape) = p.layers.iter_mut().find(|l| l.id == change.layer)
                .and_then(|l| l.shapes.get_mut(change.index)) else { return false };
            if shape.id != change.target || shape.transform != change.before { return false; }
            shape.transform = change.after;
            "repeat"
        } else {
            match MapScene::refresh_underlay(change, doc, page, lower) {
                Some(true) => "in_place",
                Some(false) => "prefix_copy",
                None => return false,
            }
        };
        if s.requests.send(WorkItem::Lower(Arc::downgrade(lower))).is_err() {
            s.failed = true;
            return false;
        }
        s.last_lower_move = Some(change);
        s.doc = Arc::downgrade(doc);
        s.revision = revision;
        if crate::raster::edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace", "extreme retained upper revision={revision} lower={mode} owners_before={owners_before} owners={owners}");
        }
        true
    }

    // Caller proves that only the painted region changed. Keep the old
    // bridge readable while the new scene is built on its own worker.
    pub(crate) fn inherit_region(&mut self, old: &mut Canvas, damage: [tracedraw_core::geometry::Rect; 2]) {
        let [Some(a), Some(b)] = damage.map(world_damage) else { return };
        let damage = [a, b];
        let Some(s) = old.0.as_mut() else { return };
        if s.failed || s.pending || s.scaled.is_some() || s.retired.is_none() { return; }
        let Some((front, _)) = s.front else { return };
        // The retiring worker is idle. Pin the visible handle until the
        // next worker detaches it. Saved slots are already independent.
        let Some(slot) = s.ids.iter().position(|entry| {
            entry.as_ref().is_some_and(|(id, _)| *id == front)
        }) else { return };
        let protected = if slot < 2 {
            let Some((_, binding)) = s.ids.get(slot).and_then(Option::as_ref) else { return };
            Some(binding.texture().clone())
        } else {
            None
        };
        let Some(viewport) = s.retired.take() else { return };
        s.requests = mpsc::channel().0;
        self.1 = Some(Transfer {
            protected, viewport, damage, page: s.page, device: s.state.device.clone(), fonts: s.fonts,
        });
    }

    pub(crate) fn failed(&self) -> bool {
        self.0.as_ref().is_some_and(|session| session.failed)
    }

    pub(crate) fn enlarged_front(
        &mut self,
        id: TextureId,
        at: egui::Rect,
        ppp: f32,
    ) -> Option<egui::epaint::PaintCallback> {
        let session = self.0.as_mut()?;
        let filter = session.filter.get()?;
        if let Some((_, _, callback)) = session.scaled.as_ref().filter(|(old, scale, callback)| {
            *old == id && *scale == ppp && callback.rect == at
        }) {
            return Some(callback.clone());
        }
        let (_, texture) = session.ids.iter().flatten().find(|(key, _)| *key == id)?;
        let callback = filter.callback(&session.state.device, texture, at, ppp);
        session.scaled = Some((id, ppp, callback.clone()));
        Some(callback)
    }

    pub(crate) fn front_size(&self) -> Option<(u32, u32)> {
        self.0.as_ref().filter(|s| s.front.is_some()).map(|s| s.size)
    }

    pub(crate) fn awaiting_first(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|s| s.pending && s.front.is_none() && !s.failed)
    }

    pub(crate) fn pending_window(&self, zoom: f64) -> Option<&Arc<Document>> {
        let session = self.0.as_ref()?;
        if !session.pending || zoom <= session.front?.1.zoom {
            return None;
        }
        let (base, source) = session.bitmap.as_ref()?.0.preview.as_ref()?;
        let limit = session.state.device.limits().max_texture_dimension_2d;
        window_needed(base, zoom, limit).then_some(source)
    }

    pub(crate) fn bitmap_window(&self) -> Option<&Arc<Document>> {
        self.0.as_ref()?.window.as_ref()
    }

    pub(crate) fn overview(&self) -> Option<(TextureId, tracedraw_core::geometry::Rect)> {
        let (r, id) = self.0.as_ref()?.overview.as_ref()?;
        Some((*id, r.rect))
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
        labels: Arc<std::sync::Mutex<LabelCache>>,
        prior_window: Option<Arc<Document>>,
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
            let (retire, retired) = mpsc::channel();
            let fonts = font_generation();
            let transfer = self.1.take().filter(|t| t.page == page && t.device == state.device && t.fonts == fonts);
            let (tx, replies) = mpsc::channel();
            let device = state.device.clone();
            let queue = state.queue.clone();
            let mailbox = Arc::new(Mailbox::default());
            let active = Arc::downgrade(&mailbox);
            let source = weak.clone();
            let filter = Arc::new(std::sync::OnceLock::new());
            let backend = state.adapter.get_info().backend;
            let warm = (filter.clone(), state.target_format);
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
                                let mut cache = labels.lock().unwrap_or_else(|e| e.into_inner());
                                let generation = tracedraw_text::fonts_loaded().then(|| tracedraw_text::fonts().generation());
                                MapScene::with_label_cache(&doc, page, &mut cache, generation,
                                    || active.strong_count() != 0 && generation.is_none_or(|g| tracedraw_text::fonts().generation() == g), |lower| {
                                    if active.strong_count() == 0 {
                                        return;
                                    }
                                    let mut state = PreparedBase::new(Some(lower.as_ref()), page);
                                    let early = state.publish(lower, page, &device, &queue, view.zoom, prior_window.as_ref());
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
                        .and_then(|scene| {
                            if let Some(t) = transfer.filter(|t| t.fonts == font_generation()) {
                                if let Ok(mut viewport) = t.viewport.try_recv() {
                                    // A stale handle must never authorize overwriting the bridge.
                                    if t.protected.as_ref().is_some_and(|texture| {
                                        !viewport.detach_output(&device, texture)
                                    }) {
                                        drop(viewport);
                                        return Worker::new(device, queue, width, height, scene);
                                    }
                                    for area in t.damage { viewport.invalidate_region(area); }
                                    if trace {
                                        log::info!(target: "tracedraw::edge_trace", "extreme regional revision={revision}");
                                    }
                                    return Some(Worker { device, queue, viewport, scene });
                                }
                            }
                            Worker::new(device, queue, width, height, scene)
                        });
                    drop(guard);
                    if let Some(mut worker) = worker {
                        worker.viewport.set_backend(backend);
                        if trace {
                            log::info!(target: "tracedraw::edge_trace",
                                "extreme scene prepared revision={revision} elapsed_ms={}",
                                started.elapsed().as_millis());
                        }
                        let viewport = worker.run(page, &ctx, rx, tx, prepared, warm);
                        let _ = retire.send(viewport);
                    } else {
                        drop(tx);
                    }
                    ctx.request_repaint();
                })
                .ok()?;
            self.0 = Some(Session {
                previous: None,
                preserved: [None, None],
                bitmap: None,
                overview: None,
                doc: weak,
                fonts,
                retired: Some(retired),
                last_lower_move: None,
                page,
                revision,
                size: (width, height),
                state,
                requests,
                mailbox,
                replies,
                ids: std::array::from_fn(|_| None),
                filter,
                scaled: None,
                front: None,
                window: None,
                underlay: None,
                pending: false,
                failed: false,
            });
        }
        self.0.as_mut()?.frame(view, (width, height))
    }
}

//! Keeps the rasterized page as an egui texture, re-rendering only when the
//! document, view, canvas size or drag preview changed. While the view
//! moves (a pan, a scroll, a zoom) the last render is shown shifted or
//! scaled into place and the page is rendered anew once the view has
//! rested for a moment, so a page of thousands of objects pans smoothly.
//! A page that takes long to draw is drawn on a thread of its own: the
//! window keeps answering, showing the last picture moved into place,
//! until the new one is ready (#345).
//!
//! A zoom on the main canvas does not wait for the view to rest: the
//! last picture, scaled, looks blurry, so the page is rendered for the
//! new zoom on a thread at once. A zoom step that comes while that render
//! runs does not restart it: its picture is taken when ready (closer to
//! the zoom shown than the one before) and the next render starts at once
//! for the latest zoom, so a burst of wheel notches shows a sharper
//! picture every render and the last one about a render after the last
//! step. Pictures of the zooms the view showed last are kept (#3894):
//! while a new zoom is drawn the nearest kept picture that covers the
//! view is shown, sharper than the last one scaled, and coming back to
//! a zoom shows its picture at once.

use crate::view::View;
use egui::{ColorImage, Context, Rect, TextureHandle, TextureId, TextureOptions};
#[cfg(not(target_arch = "wasm32"))]
mod pan_texture;
#[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
mod extreme;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "raster_strip_upload_tests.rs"]
mod raster_strip_upload_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "raster_workload_tests.rs"]
mod raster_workload_tests;
use tracedraw_core::{geometry::Affine, Document, PageId, ShapeId};
use tracedraw_render::{render_page, Preview, RenderOptions, ViewTransform};
#[cfg(not(target_arch = "wasm32"))]
use tracedraw_render::{
    render_page_cancellable, render_page_on_one_thread_cancellable, visit_progressive_page,
};

impl crate::app::App {
    /// Drop UI references to the document before an in-place translation.
    /// Keep displayed pixels and all worker-owned snapshots alive. A busy
    /// worker still forces copy-on-write, protecting its immutable input.
    pub(crate) fn release_move_snapshots(&self) {
        let doc = self.engine.document();
        if let Ok(mut snap) = self.page_snapshot.try_borrow_mut() {
            if snap.as_ref().is_some_and(|(_, d)| std::ptr::eq(d.as_ref(), doc)) {
                *snap = None;
            }
        }
        if let Ok(mut raster) = self.raster.try_borrow_mut() {
            raster.release_move_sources(doc, self.page);
        }
        if let Ok(mut pages) = self.page_rasters.try_borrow_mut() {
            for (&page, raster) in pages.iter_mut() {
                raster.release_move_sources(doc, page);
            }
        }
    }
}

impl Raster {
    /// Retire a drag preview before the engine needs exclusive access.
    /// A live worker observes Job::drop asynchronously. Never wait for it
    /// or discard the composited planes still needed during handoff.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn retire_drag_preview(&mut self) {
        // Cancel before Engine::run. Keep the key as a tombstone so the
        // release frame cannot start a second worker for the same drag.
        if let Some(layers) = self.move_layers.as_mut() {
            if let MoveLayersState::Drawing { cancel, .. } = &layers.state {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                if edge_trace_enabled() {
                    log::info!(target: "tracedraw::edge_trace", "move planes retired before commit");
                }
                layers.state = MoveLayersState::Refused;
            }
        }
        if self.job.as_ref().is_some_and(|job| job.key.preview.is_some()) {
            self.job = None;
        }
        self.drag_backdrop = None;
        self.drag_backdrop_blocked = false;
    }

    fn release_move_sources(&mut self, doc: &Document, _page: PageId) {
        if self.snapshot.as_deref().is_some_and(|d| std::ptr::eq(d, doc)) {
            self.snapshot = None;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.progressive_page.as_ref().is_some_and(|p| p.matches(doc, _page)) {
                self.progressive_page = None;
            }
            self.retire_drag_preview();
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn releasing_move_sources_keeps_worker_and_other_documents_alive() {
    use std::sync::Arc;
    let app = crate::app::App::headless();
    let worker = app.engine.shared_document();
    let owners = Arc::strong_count(&worker);
    let other = Arc::new((*worker).clone());
    *app.page_snapshot.borrow_mut() = Some((app.engine.revision(), worker.clone()));
    {
        let mut raster = app.raster.borrow_mut();
        raster.snapshot = Some(worker.clone());
        raster.progressive_page = Some(Arc::new(tracedraw_render::ProgressivePage::new(
            worker.clone(), app.page,
        )));
        raster.drag_backdrop = Some(Arc::new(tracedraw_render::DragBackdrop::new(
            worker.clone(), app.page, &RenderOptions::default(),
        )));
    }
    app.release_move_snapshots();
    assert_eq!(Arc::strong_count(&worker), owners);
    assert!(std::ptr::eq(worker.as_ref(), app.engine.document()));
    app.raster.borrow_mut().snapshot = Some(other.clone());
    app.release_move_snapshots();
    assert_eq!(Arc::strong_count(&other), 2);
}

/// How long the view must rest, seconds, before a moved view is
/// rendered anew instead of showing the last render moved into place.
pub const SETTLE_SECONDS: f64 = 0.12;

// Smooth cached pictures while the new zoom is rendering (#6460).
const CANVAS_FILTER: TextureOptions = TextureOptions::LINEAR;

/// How long the drawing must rest at a revision, seconds, before a render
/// still running for an earlier one is asked to give up (#4233): a few
/// frames, enough to tell a drag that goes on from one that has stopped.
#[cfg(not(target_arch = "wasm32"))]
pub const REVISION_REST: f64 = 0.08;

/// The shortest wait, seconds, after the last step of a zoom before a
/// render still running for an earlier zoom is asked to give up: a few
/// frames, enough to tell a wheel that has stopped from one that goes on.
pub const ZOOM_SETTLE_MIN: f64 = 0.04;

/// How much longer than the gap between the last two steps of a zoom the
/// wait grows: notches a beat apart wait the shortest wait, slower turns
/// wait long enough that the render in flight still lands between the
/// notches.
pub const ZOOM_SETTLE_PACE: f64 = 1.5;

/// With Light zoom (Options > Tools > Zoom/Pan): how long the view rests
/// after a zoom before the drawing is drawn anew for it, seconds. Long
/// enough for the notches of one turn of the wheel to make one render.
pub const LIGHT_SETTLE_SECONDS: f64 = 0.3;

/// How long the view rests, seconds, on a quick picture of a page with
/// large procedural fills before it is drawn once more at full quality
/// (#4902).
#[cfg(not(target_arch = "wasm32"))]
const FINE_REST: f64 = 0.25;

/// A page turned to is drawn at once when the last picture took no
/// longer than this, seconds; else on its thread (#5113).
#[cfg(not(target_arch = "wasm32"))]
const PAGE_TURN_AT_ONCE: f64 = 0.05;

/// In tests, a render that took longer than this, seconds, makes the
/// next ones run on a thread of their own; the program draws every
/// picture after the first on its thread (#3440).
#[cfg(test)]
const SLOW_RENDER: f64 = 0.03;

/// How long the page's picture must have been the one asked for, seconds,
/// before the whole page is drawn small for the backdrop: while the
/// drawing or the view keeps changing no backdrop is drawn.
#[cfg(not(target_arch = "wasm32"))]
pub const BACKDROP_REST: f64 = 0.4;

/// How long until the backdrop is tried again when the pointer was
/// moving in the frame it came due, seconds.
#[cfg(not(target_arch = "wasm32"))]
const BACKDROP_IDLE: f64 = 0.1;

/// Largest side of the backdrop, pixels.
#[cfg(not(target_arch = "wasm32"))]
const BACKDROP_MAX: f64 = 2048.0;

/// What a backdrop shows: the drawing at a revision, drawn one way.
#[cfg(not(target_arch = "wasm32"))]
#[derive(PartialEq, Clone, Debug)]
struct BackKey {
    revision: u64,
    page: PageId,
    /// The part of the page it covers, thousandths of a millimetre.
    area: [i64; 4],
    size: (u32, u32),
    wireframe: bool,
    simulate_overprints: bool,
    complex_effects: bool,
    proof: bool,
    quality: ViewQuality,
}

/// The whole page drawn small (see [`Raster::backdrop`]).
#[cfg(not(target_arch = "wasm32"))]
struct Backdrop {
    texture: TextureHandle,
    key: BackKey,
    page_rect: tracedraw_core::geometry::Rect,
}

/// A backdrop being drawn on its thread.
#[cfg(not(target_arch = "wasm32"))]
struct BackJob {
    key: BackKey,
    page_rect: tracedraw_core::geometry::Rect,
    rx: std::sync::mpsc::Receiver<Option<ColorImage>>,
    /// Set to make the backdrop give up when it is no longer wanted
    /// (#4361).
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// A render no longer waited for gives up (#4361): its picture could
/// never be taken, and on a large drawing it went on for seconds with
/// the drawing's copy, and the main render the render turn, so a drawing
/// closed in another tab kept the one left open slow.
#[cfg(not(target_arch = "wasm32"))]
impl Drop for BackJob {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Strips drawn ahead of a pan on a thread (#5459): beside the picture
/// of `key`, on the side the view moves towards, in that picture's pixels
/// (`origin` its view's origin). Kept in memory only, never sent to the
/// graphics card; a later pan at the same zoom of the same drawing takes
/// its edge from them instead of drawing it.
#[cfg(not(target_arch = "wasm32"))]
struct PanAhead {
    key: Key,
    origin: (f64, f64),
    /// The direction of the pan it was drawn for, as the drawing moved
    /// (right and down positive).
    dir: (i64, i64),
    /// The strips asked for: `(x, y, width, height)` in the picture's
    /// pixels, outside it.
    parts: Vec<(i64, i64, u32, u32)>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    rx: Option<std::sync::mpsc::Receiver<Option<Vec<ColorImage>>>>,
    /// The strips once drawn, in the order of `parts`.
    images: Option<Vec<ColorImage>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for PanAhead {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl PanAhead {
    /// Takes the strips when the thread has finished them; never waits.
    fn poll(&mut self) {
        if let Some(rx) = &self.rx {
            match rx.try_recv() {
                Ok(images) => {
                    self.images = images;
                    self.rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.rx = None,
            }
        }
    }

    /// The pixels of the part `(x0, y0, w, h)` of a picture whose view's
    /// origin is `origin`, when one drawn strip holds all of it.
    fn part(&self, origin: (f64, f64), x0: u32, y0: u32, w: u32, h: u32) -> Option<ColorImage> {
        let images = self.images.as_ref()?;
        let (ox, oy) = (origin.0 - self.origin.0, origin.1 - self.origin.1);
        let (rx, ry) = (ox.round(), oy.round());
        if (ox - rx).abs() > 0.01 || (oy - ry).abs() > 0.01 {
            return None;
        }
        // A pixel at x in the new picture is at x - ox in the old one.
        let (px, py) = (i64::from(x0) - rx as i64, i64::from(y0) - ry as i64);
        for (&(sx, sy, sw, sh), img) in self.parts.iter().zip(images) {
            if px >= sx
                && py >= sy
                && px + i64::from(w) <= sx + i64::from(sw)
                && py + i64::from(h) <= sy + i64::from(sh)
                && img.size == [sw as usize, sh as usize]
            {
                let (cx, cy) = ((px - sx) as usize, (py - sy) as usize);
                let mut pixels = Vec::with_capacity(w as usize * h as usize);
                for row in 0..h as usize {
                    let from = (cy + row) * sw as usize + cx;
                    pixels.extend_from_slice(&img.pixels[from..from + w as usize]);
                }
                return Some(ColorImage::new([w as usize, h as usize], pixels));
            }
        }
        None
    }
}

/// The strips to draw ahead of a pan of `dx`, `dy` pixels (the drawing
/// moving right and down) beside a `w` by `h` picture (#5459): on each
/// side the view moves towards, a few times the step deep, at least 32
/// pixels and at most a quarter of the picture.
#[cfg(not(target_arch = "wasm32"))]
fn pan_ahead_parts(w: u32, h: u32, dx: i64, dy: i64) -> Vec<(i64, i64, u32, u32)> {
    let depth = |step: i64, side: u32| -> u32 {
        let most = (side / 4).max(1);
        ((step.unsigned_abs() * 3).max(32) as u32).min(most)
    };
    let mut out = Vec::new();
    if dx != 0 {
        let d = depth(dx, w);
        // The drawing moving right uncovers the left.
        let x = if dx > 0 { -i64::from(d) } else { i64::from(w) };
        out.push((x, 0, d, h));
    }
    if dy != 0 {
        let d = depth(dy, h);
        let y = if dy > 0 { -i64::from(d) } else { i64::from(h) };
        out.push((0, y, w, d));
    }
    out
}

/// A render running on its own thread: what it is for, and where its
/// picture will come from.
#[cfg(not(target_arch = "wasm32"))]
struct Job {
    /// Individual exact textures, already usable by the compositor at their final size.
    pan_parts: Option<Vec<PanPiece>>,
    key: Key,
    page_rect: Option<tracedraw_core::geometry::Rect>,
    rx: std::sync::mpsc::Receiver<Option<(JobPicture, f64, bool)>>,
    /// Set to make the render give up: the view zoomed on before it
    /// was ready (#2522).
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The main canvas's picture a band of rows at a time as the bands
    /// come done (#2389), or a pan patch: its target origin and pixels.
    bands: Option<std::sync::mpsc::Receiver<PreviewUpdate>>,
    /// The bands come so far, on a see-through texture the picture's
    /// size, shown over the last picture until the whole one is ready.
    incoming: Option<TextureHandle>,
    /// Target rectangles covered so far. The last picture is not shown
    /// under them (#3639).
    arrived: Vec<[u32; 4]>,
    /// Temporary coverage only. Never counts towards the finished picture.
    approximate: Option<[u32; 4]>,
    /// The exact viewport already accepted while this job warms the reserve.
    pan_viewport_ready: Option<tracedraw_core::geometry::Rect>,
    /// The picture's size, pixels.
    size: (u32, u32),
    /// How the picture is laid on screen: document pixels (the Pixels
    /// view) as blocks.
    filter: TextureOptions,
    /// Drawn at full quality, every fill worked out pixel by pixel
    /// (#4902), not the quick picture shown at first.
    fine: bool,
}

#[cfg(not(target_arch = "wasm32"))]
enum JobPicture {
    Whole(ColorImage),
    /// The same converted rows that were offered to the preview.
    Banded(BandedPicture),
    Moved(MovedPicture),
    MovedParts(pan_move::MovedParts),
    /// A complete viewport, separate from optional offscreen work.
    PanViewport {
        image: ColorImage,
        bounds: [u32; 4],
        reused: Option<[u32; 4]>,
        ppp: f32,
    },
    /// The viewport was sent already. No additional texture to upload.
    PanViewportOnly,
}

#[cfg(not(target_arch = "wasm32"))]
struct MoveBase {
    key: Key,
    texture: TextureId,
    rect: tracedraw_core::geometry::Rect,
    stable_pan: bool,
}

#[cfg(not(target_arch = "wasm32"))]
struct MovedPicture {
    base: MoveBase,
    pixels: std::sync::Arc<ColorImage>,
    patches: Vec<MovePatch>,
}

#[cfg(not(target_arch = "wasm32"))]
struct MovePatch {
    at: [usize; 2],
    pixels: ColorImage,
}

// A split view can paint its transparent marks while the raster reads
// tiles. Both workers retain immutable snapshots and own separate outputs.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, PartialEq)]
struct SplitView {
    page: PageId,
    revision: u64,
    zoom: f32,
    ppp: f32,
    origin: egui::Pos2,
    viewport: Rect,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
enum Plane {
    Single,
    Bitmap(SplitView),
    Marks(SplitView),
}

/// Turns to render on a thread: one page runs at a time in the whole
/// program (each holds a copy of the drawing and decodes on band threads
/// of its own; Multipage view used to start one per slow page at once,
/// and a job made stale kept running beside the next one). The page being
/// edited goes first: when it had to wait, the turn is kept for it for a
/// moment after the running job ends, and other pages wait.
#[cfg(not(target_arch = "wasm32"))]
struct Turns(std::sync::Mutex<TurnState>);

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct TurnState {
    busy: bool,
    bitmap: Option<SplitView>,
    companion: bool,
    /// Only a neighbouring page can be interrupted by the active page.
    neighbour: Option<std::sync::Weak<std::sync::atomic::AtomicBool>>,
    /// The current page asked while a job ran.
    current_waits: bool,
    /// Until when a freed turn is kept for the current page.
    kept_until: Option<web_time::Instant>,
    /// Turns given to other pages, for tests.
    #[cfg(test)]
    to_others: usize,
}

/// How long a freed turn waits for the current page that asked for it.
#[cfg(not(target_arch = "wasm32"))]
const KEEP_FOR_CURRENT: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(not(target_arch = "wasm32"))]
impl Turns {
    const fn new() -> Self {
        Turns(std::sync::Mutex::new(TurnState {
            busy: false,
            bitmap: None,
            companion: false,
            neighbour: None,
            current_waits: false,
            kept_until: None,
            #[cfg(test)]
            to_others: 0,
        }))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, TurnState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The turn for the current page (`current`) or another one, unless a
    /// job holds it or it is kept for the current page.
    #[cfg(test)]
    fn take(&'static self, current: bool) -> Option<Turn> {
        self.request(current, false)
    }

    #[cfg(test)]
    fn request(&'static self, current: bool, zoom_now: bool) -> Option<Turn> {
        self.request_plane(current, zoom_now, Plane::Single)
    }

    fn request_plane(&'static self, current: bool, zoom_now: bool, plane: Plane) -> Option<Turn> {
        let mut st = self.state();
        if st.busy || st.companion {
            if let Plane::Marks(view) = plane {
                if current && !st.companion && st.bitmap == Some(view) {
                    st.companion = true;
                    return Some(Turn(self, true));
                }
            }
            st.current_waits |= current;
            // Let the worker release its own turn and buffers before the
            // zoom starts. Repeated frames need only signal it once.
            if current && zoom_now {
                if let Some(cancel) = st.neighbour.take().and_then(|weak| weak.upgrade()) {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            return None;
        }
        if !current && st.kept_until.is_some_and(|t| web_time::Instant::now() < t) {
            return None;
        }
        st.busy = true;
        st.bitmap = match plane {
            Plane::Bitmap(view) if current => Some(view),
            _ => None,
        };
        #[cfg(test)]
        if !current {
            st.to_others += 1;
        }
        if current {
            st.current_waits = false;
            st.kept_until = None;
        }
        Some(Turn(self, false))
    }

    /// How long until a refused page should ask again, or `None` when a
    /// job holds the turn (its end repaints the window). A turn that is
    /// only kept for the current page has no job to wake the window, so
    /// whoever was refused must ask for a repaint of its own (#1384).
    fn retry_after(&self, current: bool) -> Option<std::time::Duration> {
        let st = self.state();
        if st.busy || st.companion {
            return None;
        }
        // The worker may have finished between request and retry_after.
        // The reservation delays neighbours only.
        if current {
            return Some(std::time::Duration::ZERO);
        }
        Some(st.kept_until.map_or(std::time::Duration::ZERO, |t| {
            t.saturating_duration_since(web_time::Instant::now())
        }))
    }
}

/// A job's turn, given back when it is dropped.
#[cfg(not(target_arch = "wasm32"))]
struct Turn(&'static Turns, bool);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Turn {
    fn drop(&mut self) {
        let mut st = self.0.state();
        if self.1 {
            st.companion = false;
        } else {
            st.busy = false;
            st.bitmap = None;
            st.neighbour = None;
        }
        if st.busy || st.companion {
            return;
        }
        if std::mem::take(&mut st.current_waits) {
            st.kept_until = Some(web_time::Instant::now() + KEEP_FOR_CURRENT);
        }
    }
}

#[cfg(all(not(target_arch = "wasm32"), not(test)))]
static RENDER_TURNS: Turns = Turns::new();

/// The program's turns, which every page of its window shares. Under
/// test each test thread has turns of its own: the tests run at the same
/// time, each with a window of its own, and one test's job would hold
/// back another's page, whose picture then came at a moment the test
/// could not foresee (a render starting in the middle of a drag).
#[cfg(not(target_arch = "wasm32"))]
fn program_turns() -> &'static Turns {
    #[cfg(test)]
    {
        thread_local! {
            static TURNS: &'static Turns = Box::leak(Box::new(Turns::new()));
        }
        TURNS.with(|t| *t)
    }
    #[cfg(not(test))]
    {
        &RENDER_TURNS
    }
}

/// A picture kept of a zoom the view has left (#3894).
struct Level {
    key: Key,
    texture: TextureHandle,
    page_rect: tracedraw_core::geometry::Rect,
    /// Additional exact textures from the same committed pan viewport.
    #[cfg(not(target_arch = "wasm32"))]
    pieces: Vec<PanPiece>,
    #[cfg(not(target_arch = "wasm32"))]
    display_pieces: Vec<(Key, tracedraw_core::geometry::Rect, TextureHandle)>,
    #[cfg(not(target_arch = "wasm32"))]
    pixels: Option<std::sync::Arc<ColorImage>>,
    #[cfg(not(target_arch = "wasm32"))]
    committed_viewport: bool,
    // Sampling provenance survives eviction of the optional CPU seed.
    #[cfg(not(target_arch = "wasm32"))]
    stable_grid: bool,
    bytes: u64,
    #[cfg(not(target_arch = "wasm32"))]
    parked_at: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl Level {
    fn other_textures(&self) -> impl Iterator<Item = (&Key, tracedraw_core::geometry::Rect, &TextureHandle)> {
        self.pieces.iter().map(|p| (&p.key, p.area, &p.texture))
            .chain(self.display_pieces.iter().map(|(key, area, texture)| (key, *area, texture)))
    }

    fn discard_cpu_pixels(&mut self) {
        if let Some(pixels) = self.pixels.take() {
            self.bytes -= pixels.pixels.len() as u64 * 4;
        }
        for piece in self.pieces.drain(..) {
            self.bytes -= piece.pixels.pixels.len() as u64 * 4;
            self.display_pieces.push((piece.key, piece.area, piece.texture));
        }
    }
}

/// Exact return needs the texture. Keep CPU seeds for subsequent pans
/// only when the retained pictures fit together.
#[cfg(not(target_arch = "wasm32"))]
fn release_optional_pixels<'a>(
    levels: impl Iterator<Item = &'a mut Level>,
    total: &mut u128,
    budget: u64,
) {
    for level in levels {
        if *total <= u128::from(budget) {
            break;
        }
        let before = level.bytes;
        level.discard_cpu_pixels();
        *total -= u128::from(before - level.bytes);
    }
}

/// Evict from the front without asking the texture manager for sizes again.
fn trim_kept_levels(levels: &mut Vec<Level>, max_count: usize, max_bytes: u64) {
    let excess = levels.len().saturating_sub(max_count);
    levels.drain(..excess);
    let mut bytes: u128 = levels.iter().map(|level| u128::from(level.bytes)).sum();
    #[cfg(not(target_arch = "wasm32"))]
    release_optional_pixels(levels.iter_mut(), &mut bytes, max_bytes);
    while bytes > u128::from(max_bytes) && !levels.is_empty() {
        bytes -= u128::from(levels.remove(0).bytes);
    }
}

/// One exact, composed viewport. Pixel backing seeds the next pan, but
/// the GPU keeps the old texture handles and receives only the new edge.
#[cfg(not(target_arch = "wasm32"))]
struct CompositePan {
    key: Key,
    area: tracedraw_core::geometry::Rect,
    pixels: Option<std::sync::Arc<ColorImage>>,
    pieces: Vec<PanPiece>,
    painted: Option<PaintedMosaic>,
}

/// The disjoint clips actually painted for this committed viewport, in paint order.
#[cfg(not(target_arch = "wasm32"))]
struct PaintedMosaic {
    view: View,
    viewport: Rect,
    clips: Vec<(TextureId, Rect, Rect)>,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
struct PanPiece {
    key: Key,
    area: tracedraw_core::geometry::Rect,
    texture: TextureHandle,
    pixels: std::sync::Arc<ColorImage>,
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "raster_pan_parts.rs"]
mod pan_parts;
#[cfg(not(target_arch = "wasm32"))]
#[path = "raster_pan_move.rs"]
mod pan_move;

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
struct SharpFrame {
    key: Key,
    viewport: Rect,
    ppp: f32,
    view: View,
    textures: Vec<(TextureHandle, Rect)>,
}

#[cfg(not(target_arch = "wasm32"))]
impl SharpFrame {
    fn projected(&self, view: View, wanted: Rect) -> impl Iterator<Item = (TextureId, Rect)> + '_ {
        self.textures.iter().filter_map(move |(t, at)| {
            let at = view.rect_to_screen(self.view.visible_page_rect(*at));
            at.intersect(wanted).is_positive().then_some((t.id(), at))
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct ZoomBands {
    key: Key,
    area: tracedraw_core::geometry::Rect,
    texture: TextureHandle,
    arrived: Vec<[u32; 4]>,
}

#[cfg(not(target_arch = "wasm32"))]
const ZOOM_BAND_LIMIT: usize = 32;

/// The longest a part of a live drag frame may be expected to take on
/// the window's thread (#4483).
#[cfg(not(target_arch = "wasm32"))]
const DRAG_PART_SECONDS: f64 = 0.008;

/// Without a pressure measurement, keep the existing limits for each store.
const ZOOM_PICTURES_KEPT: usize = 6;
#[cfg(not(target_arch = "wasm32"))]
const PAN_PICTURES_KEPT: usize = 4;
const KEPT_TEXTURE_BYTES: u64 = 96 << 20;

/// These count only parked textures, not the front picture or an in-flight
/// upload. Host RAM gates retention pressure, not the amount of GPU memory.
/// Even with plenty of RAM, both stores together cannot keep more than they
/// could with their old separate limits.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
enum RetentionBudget {
    Critical,
    Reduced,
    #[default]
    Separate,
    Shared,
}

#[cfg(all(not(target_arch = "wasm32"), any(test, windows, target_os = "linux")))]
#[derive(Default)]
struct RetentionPressure {
    budget: RetentionBudget,
    pending: Option<(RetentionBudget, u8)>,
}

#[cfg(all(not(target_arch = "wasm32"), any(test, windows, target_os = "linux")))]
impl RetentionPressure {
    fn sample(&mut self, headroom: Option<u64>, may_expand: bool) -> RetentionBudget {
        const SAFETY_RESERVE: u64 = 768 << 20;
        const CRITICAL_RESERVE: u64 = 384 << 20;
        const RECOVERY_MARGIN: u64 = 128 << 20;
        let Some(free) = headroom else {
            self.pending = None;
            return self.budget;
        };
        let next = match free {
            ..=CRITICAL_RESERVE => RetentionBudget::Critical,
            _ if self.budget == RetentionBudget::Critical
                && free < CRITICAL_RESERVE + RECOVERY_MARGIN => RetentionBudget::Critical,
            ..=SAFETY_RESERVE => RetentionBudget::Reduced,
            _ if self.budget <= RetentionBudget::Reduced
                && free < SAFETY_RESERVE + RECOVERY_MARGIN => RetentionBudget::Reduced,
            free if may_expand
                && (free >= (2 << 30)
                    || (self.budget == RetentionBudget::Shared && free >= (1 << 30))) =>
            {
                RetentionBudget::Shared
            }
            _ => RetentionBudget::Separate,
        };
        // A single upload can depress one sample. Only critical pressure
        // warrants immediate eviction. Require three samples to grow again.
        if next == self.budget || next == RetentionBudget::Critical {
            self.budget = next;
            self.pending = None;
            return self.budget;
        }
        let shrinking = next < self.budget;
        // If samples straddle two thresholds, commit only the change
        // supported by every sample in the same direction.
        let (target, count) = match self.pending {
            Some((prev, n)) if shrinking && prev < self.budget => (prev.max(next), n + 1),
            Some((prev, n)) if !shrinking && prev > self.budget => (prev.min(next), n + 1),
            _ => (next, 1),
        };
        let required = if shrinking { 2 } else { 3 };
        if count >= required {
            self.budget = target;
            self.pending = None;
        } else {
            self.pending = Some((target, count));
        }
        self.budget
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn curve_budget(budget: RetentionBudget) -> usize {
    match budget {
        RetentionBudget::Critical => 0,
        RetentionBudget::Reduced => 8 << 20,
        RetentionBudget::Separate => 24 << 20,
        RetentionBudget::Shared => 64 << 20,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn curve_retention_yields_to_visible_textures() {
    use RetentionBudget::*;
    assert_eq!(curve_budget(Critical), 0);
    assert!(curve_budget(Reduced) < curve_budget(Separate));
    assert!(curve_budget(Separate) < curve_budget(Shared));
}

#[cfg(all(not(test), not(target_arch = "wasm32")))]
fn retained_texture_budget(_ctx: &Context) -> RetentionBudget {
    // Read /proc or ask the OS off the frame thread. One watcher serves all
    // raster views. Its first sample is only requested once a cache is used.
    #[cfg(all(not(test), any(windows, target_os = "linux")))]
    let budget = {
        use std::sync::atomic::{AtomicU8, Ordering};
        static BUDGET: AtomicU8 = AtomicU8::new(RetentionBudget::Separate as u8);
        static WATCH: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        WATCH.get_or_init(|| {
            let ctx = _ctx.clone();
            let _ = std::thread::Builder::new()
                .name("texture-cache-pressure".into())
                .spawn(move || {
                    let mut pressure = RetentionPressure::default();
                    loop {
                        let budget = pressure.sample(
                            tracedraw_render::render_memory_headroom().map(|bytes| bytes as u64),
                            cfg!(target_pointer_width = "64"),
                        );
                        let available = curve_budget(budget).saturating_sub(DRAG_BYTES.load(Ordering::Relaxed));
                        tracedraw_render::set_quick_curve_budget(available);
                        if BUDGET.swap(budget as u8, Ordering::Relaxed) != budget as u8 {
                            ctx.request_repaint();
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                });
        });
        BUDGET.load(Ordering::Relaxed)
    };
    #[cfg(any(test, not(any(windows, target_os = "linux"))))]
    let budget = RetentionBudget::Separate as u8;
    match budget {
        value if value == RetentionBudget::Critical as u8 => RetentionBudget::Critical,
        value if value == RetentionBudget::Reduced as u8 => RetentionBudget::Reduced,
        value if value == RetentionBudget::Shared as u8 => RetentionBudget::Shared,
        _ => RetentionBudget::Separate,
    }
}

#[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
pub(crate) fn allow_spare_scene(ctx: &Context) -> bool {
    #[cfg(not(test))]
    { retained_texture_budget(ctx) >= RetentionBudget::Separate }
    #[cfg(test)]
    { let _ = ctx; true }
}

// A twofold enlargement and a twofold reduction have the same scale
// distance. Prefer the higher resolution source when distances tie.
fn zoom_distance(source: f32, wanted: f32) -> f32 {
    if source > 0.0 && wanted > 0.0 && source.is_finite() && wanted.is_finite() {
        (source / wanted).max(wanted / source)
    } else {
        f32::INFINITY
    }
}

fn better_zoom(candidate: f32, current: f32, wanted: f32) -> bool {
    let score = zoom_distance(candidate, wanted);
    let previous = zoom_distance(current, wanted);
    score.is_finite() && (score < previous || (score == previous && candidate > current))
}

/// Which of the pictures (their zoom and the part of the page they show,
/// page mm) to show for a view at `zoom` showing `visible`: among those
/// that cover all of it, the nearest in zoom; `None` when none does
/// (#3894).
fn nearest_level(
    pictures: impl IntoIterator<Item = (f32, tracedraw_core::geometry::Rect)>,
    zoom: f32,
    visible: tracedraw_core::geometry::Rect,
) -> Option<usize> {
    let covers = |r: &tracedraw_core::geometry::Rect| {
        let slack = 1e-6 * (visible.width() + visible.height()).max(1.0);
        r.x0 <= visible.x0 + slack
            && r.y0 <= visible.y0 + slack
            && r.x1 >= visible.x1 - slack
            && r.y1 >= visible.y1 - slack
    };
    pictures.into_iter().enumerate()
        .filter_map(|(i, (z, area))| {
            let score = zoom_distance(z, zoom);
            (score.is_finite() && covers(&area)).then_some((i, score, z))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| b.2.total_cmp(&a.2)))
        .map(|(i, _, _)| i)
}

#[cfg(not(target_arch = "wasm32"))]
struct FocusSession {
    source: (u64, PageId),
    revision: u64,
    normal: Option<Box<Raster>>,
}

#[cfg(not(target_arch = "wasm32"))]
struct FocusCover {
    source: (u64, PageId),
    revision: u64,
    key: Key,
    area: tracedraw_core::geometry::Rect,
    texture: TextureHandle,
}

// A large pan can leave a slow worker painting a strip that the next
// camera has already passed. Two wheel notches likewise change scale by
// more than a quarter. Keep small moves incremental and never wait for
// input to stop before handing the worker to the latest camera.
#[cfg(not(target_arch = "wasm32"))]
fn stale_underlay(old: f32, new: f32, area: Rect, viewport: Rect) -> bool {
    if old != new {
        return old.max(new) > old.min(new) * 1.25;
    }
    let overlap = area.intersect(viewport);
    !overlap.is_positive() || overlap.width() * overlap.height() * 3. < viewport.width() * viewport.height() * 2.
}

#[derive(Default)]
pub struct Raster {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) opening_preview: Option<(u64, PageId, u64, std::sync::Arc<crate::opening::OpeningPreview>)>,
    // Vello's immutable CPU underlay has its own texture cache. It may
    // contain opaque paper even when there is no separate GPU bitmap.
    #[cfg(not(target_arch = "wasm32"))]
    extreme_underlay: bool,
    #[cfg(not(target_arch = "wasm32"))]
    underlay_overview: bool,
    #[cfg(not(target_arch = "wasm32"))]
    bitmap_detail: bool,
    // A projected picture returned before a worker could own this frame.
    #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
    waiting_for_turn: bool,
    // The isolated effects pass is composited over a separate GPU image.
    transparent_base: bool,
    #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
    extreme: Option<Box<extreme::Direct>>,
    #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
    underlay_seed: Option<extreme::UnderlaySeed>,
    // The normal canvas and the isolated group must never write to the
    // same texture. Keep just one return point, even for nested groups.
    #[cfg(not(target_arch = "wasm32"))]
    focus_session: Option<Box<FocusSession>>,
    #[cfg(not(target_arch = "wasm32"))]
    focus_cover: Option<Box<FocusCover>>,
    #[cfg(not(target_arch = "wasm32"))]
    canvas_instance: Option<u64>,
    picture_page: Option<PageId>,
    #[cfg(not(target_arch = "wasm32"))]
    awaiting_page: bool,
    #[cfg(not(target_arch = "wasm32"))]
    edge_trace: EdgeTrace,
    texture: Option<TextureHandle>,
    key: Option<Key>,
    // A failed render can record its key without replacing the pixels.
    picture_failed: bool,
    failed_key: Option<Key>,
    #[cfg(not(target_arch = "wasm32"))]
    failed_retry: Option<(Key, f64)>,
    pub(crate) strict_sharp: bool,
    #[cfg(not(target_arch = "wasm32"))]
    stable_pan_geometry: tracedraw_render::StablePanGeometry,
    #[cfg(not(target_arch = "wasm32"))]
    stroke_preview_gate: Option<(u64, PageId, bool)>,
    #[cfg(not(target_arch = "wasm32"))]
    stroke_preview_warm: Option<((u64, PageId, u64), std::sync::Arc<std::sync::atomic::AtomicBool>)>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) stroke_preview_allowed: bool,
    #[cfg(not(target_arch = "wasm32"))]
    sharp_frame: Option<SharpFrame>,
    #[cfg(not(target_arch = "wasm32"))]
    zoom_bands: Option<ZoomBands>,
    #[cfg(not(target_arch = "wasm32"))]
    strict_view: Option<View>,
    #[cfg(not(target_arch = "wasm32"))]
    strict_pan: bool,
    #[cfg(not(target_arch = "wasm32"))]
    composite_pan: Option<CompositePan>,
    #[cfg(not(target_arch = "wasm32"))]
    pan_fragments: Vec<PanPiece>,
    /// The full request satisfied by an exact cropped viewport.
    #[cfg(not(target_arch = "wasm32"))]
    pan_viewport_request: Option<Key>,
    #[cfg(not(target_arch = "wasm32"))]
    move_frame: Option<SharpFrame>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) move_commit_revision: Option<u64>,
    #[cfg(not(target_arch = "wasm32"))]
    history_handoff: Option<u64>,
    #[cfg(not(target_arch = "wasm32"))]
    move_seed: Option<(Key, std::sync::Arc<ColorImage>)>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) move_damage: Option<(u64, [tracedraw_core::geometry::Rect; 2])>,
    #[cfg(not(target_arch = "wasm32"))]
    pub drag_backdrop_enabled: bool,
    #[cfg(not(target_arch = "wasm32"))]
    drag_backdrop: Option<std::sync::Arc<tracedraw_render::DragBackdrop>>,
    #[cfg(not(target_arch = "wasm32"))]
    drag_backdrop_blocked: bool,
    /// The part of the page the texture shows, page mm.
    page_rect: Option<tracedraw_core::geometry::Rect>,
    /// The pictures of the zooms the view showed last, of the drawing as
    /// it stands (#3894): a zoom shows the nearest of them while its own
    /// is drawn, sharper than the last picture scaled, and coming back to
    /// one of them shows it at once.
    levels: Vec<Level>,
    #[cfg(not(target_arch = "wasm32"))]
    pan_regions: Vec<Level>,
    #[cfg(not(target_arch = "wasm32"))]
    retention_budget: RetentionBudget,
    #[cfg(not(target_arch = "wasm32"))]
    retention_clock: u64,
    pub(crate) cache_pan_regions: bool,
    /// While the view moves: the view last asked for and when (egui
    /// time) it will be rendered if it stays.
    settle: Option<(Key, f64)>,
    /// When (egui time) the view last stepped to a new zoom while a
    /// render ran: the wait before a render in flight for an earlier
    /// zoom is asked to give up follows the pace of these steps.
    zoom_step: Option<f64>,
    /// The drawing's revision last asked for and when (egui time) it was
    /// first asked for: a render for an earlier revision gives up only
    /// once the drawing has rested at this one (#4233).
    #[cfg(not(target_arch = "wasm32"))]
    revision_since: Option<(u64, f64)>,
    /// Proofed colours on a grid of screen colours (View > Proof Colors),
    /// made when first needed and dropped with the texture (the colour
    /// settings changed).
    proof: Option<std::sync::Arc<ProofLut>>,
    /// How long the last render took, seconds.
    last_seconds: f64,
    /// The render running on its own thread, if any.
    #[cfg(not(target_arch = "wasm32"))]
    job: Option<Job>,
    #[cfg(not(target_arch = "wasm32"))]
    worker_retry_until: Option<f64>,
    /// A picture whose canvas follows the zoom (a page beside the current
    /// one in the Multipage View): the last render stays moved and scaled
    /// into place while the view moves even though the canvas changed
    /// size, instead of rendering anew every frame, and once there is a
    /// picture the next ones are drawn on a thread of their own
    /// (#902, #903).
    pub follows_zoom: bool,
    /// No render this frame (the frame's time for them is spent): the
    /// last picture shows where its part of the page now is, and the
    /// render waits for a later frame (#903).
    pub defer: bool,
    /// The visible main canvas inside the render's extra margin.
    pub main_viewport: Option<Rect>,
    pub(crate) fixed_pan_sheet: bool,
    pan_sample: Option<(crate::view::View, Rect, f64)>,
    pan_lead: egui::Vec2,
    #[cfg(not(target_arch = "wasm32"))]
    fixed_pan_direction: egui::Vec2,
    #[cfg(not(target_arch = "wasm32"))]
    pan_pixels: Option<(std::sync::Arc<ColorImage>, bool)>,
    /// Light zoom (Options > Tools > Zoom/Pan, for slow computers): a
    /// zoom shows the last picture scaled, like a pan, and the drawing
    /// is drawn anew once, when the view has rested
    /// [`LIGHT_SETTLE_SECONDS`], instead of at every step of the zoom.
    pub light_zoom: bool,
    #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
    pub(crate) stationary_target: Option<ShapeId>,
    /// Reuse pixels when panning (Options > Tools > Zoom/Pan, #5458):
    /// a pan that rests at the zoom of the picture shown
    /// keeps that picture's pixels still in view, moved by whole device
    /// pixels, and draws only the edge it uncovers.
    pub pan_reuse: bool,
    /// The picture shown as pixels, with its key, while [`Self::pan_reuse`]
    /// is on: what a pan at the same zoom takes its pixels from. Only a
    /// whole picture is kept; one changed in parts since has another key.
    #[cfg(not(target_arch = "wasm32"))]
    option_pan_pixels: Option<(Key, std::sync::Arc<ColorImage>)>,
    #[cfg(not(target_arch = "wasm32"))]
    pan_texture: pan_texture::PanTexture,
    /// Draw ahead of a pan (Options > Tools > Zoom/Pan, off at first,
    /// #5459): with [`Self::pan_reuse`], once a pan's visible edge is
    /// shown, a thin strip on the side the view moves towards is drawn on
    /// a thread, for the next step of the pan to take its edge from.
    pub pan_prefetch: bool,
    #[cfg(not(target_arch = "wasm32"))]
    pan_ahead: Option<PanAhead>,
    /// Edges taken from strips drawn ahead, for tests.
    #[cfg(test)]
    pan_ahead_used: u64,
    /// Pictures made from kept pixels by a pan, for tests.
    #[cfg(test)]
    pan_reused: u64,
    /// The view the wheel's glide lands at, set by the canvas every
    /// frame while the glide goes: the picture is drawn for it while the
    /// view is still on its way, and the glide puts the view at it when
    /// it ends, so the picture fits the landing exactly.
    pub zoom_target: Option<View>,
    /// The drawing as given, shared, for a render on its own thread to
    /// take instead of a copy of its own (no threads in the browser).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub snapshot: Option<std::sync::Arc<Document>>,
    #[cfg(not(target_arch = "wasm32"))]
    progressive_page: Option<std::sync::Arc<tracedraw_render::ProgressivePage>>,
    #[cfg(not(target_arch = "wasm32"))]
    requested_picture: Option<Key>,
    /// The picture shown is drawn at full quality (#4902): large
    /// procedural fills (meshes, conical, square and point gradients,
    /// textures) worked out pixel by pixel, not on the coarser grid the
    /// pictures drawn while the view moves or the drawing changes use.
    shown_fine: bool,
    /// The picture of the ordinary view, kept while a group is in focus
    /// (#6215): leaving focus with the drawing and the view as they were
    /// shows it again at once instead of drawing the page anew.
    focus_stash: Option<Box<FocusStash>>,
    /// Whether the page, at the revision, has such a fill, so a quick
    /// picture of it is followed by a full-quality one once the view
    /// rests (#4902).
    draft_fills: Option<(u64, PageId, tracedraw_render::DraftQuality, bool)>,
    /// What the page's objects cover (page mm), keyed by revision and
    /// page: navigating to another spread can reuse the current raster
    /// for a different page without changing the drawing.
    pub content: Option<(u64, PageId, Option<tracedraw_core::geometry::Rect>)>,
    /// The copy of the drawing the last render on a thread took, with
    /// its revision: the next renders of the same drawing (every step of
    /// a zoom) share it instead of copying the drawing again on the
    /// window's thread (a copy of a large drawing takes a frame's time).
    #[cfg(not(target_arch = "wasm32"))]
    kept: Option<(u64, std::sync::Arc<Document>)>,
    /// While a fill (or an outline colour) is dragged in a colour picker,
    /// the part of the page the drag can change (page mm: the selection's
    /// boxes, widened by its outlines and shadows; set by the canvas every
    /// frame, `None` otherwise): only it is rendered anew at every move of
    /// the pointer, into the picture already shown, instead of the whole
    /// page being drawn again for each move (#3559). The Pixels view, a
    /// drag preview, a focus and the pages beside the current one never
    /// take this path.
    pub live_region: Option<tracedraw_core::geometry::Rect>,
    /// Effect reach is stable while a gesture changes only the selection's paint.
    live_colour_reach: Option<(PageId, (bool, f64))>,
    /// A move of objects just let go with the Pick tool: the drawing's
    /// revision before and after it (set by the canvas, taken by the next
    /// picture asked for). When only the moved objects changed, only the
    /// part of the page they left and the part they reach now are drawn
    /// again, into the picture of the drawing before the move (#4556).
    pub move_commit: Option<(u64, u64)>,
    /// Device pixels the main canvas's picture reaches past the canvas on
    /// every side (0: none, the pages beside the current one and the
    /// Pixels view never), so the edge a short pan uncovers shows sharp
    /// pixels until the next picture comes, not the small backdrop
    /// (#4291).
    pub margin: u32,
    /// Shared source of the previous single-texture request. Its revision
    /// must match the displayed texture before a release can patch it.
    /// Undo or a worker may keep it alive without pinning it here.
    #[cfg(not(target_arch = "wasm32"))]
    move_source: Option<(u64, std::sync::Weak<Document>)>,
    /// Whether a page (at a revision) draws the same in parts as whole
    /// ([`tracedraw_render::page_redraws_in_parts`]), asked once per
    /// revision for the frames of a drag.
    #[cfg(not(target_arch = "wasm32"))]
    parts_ok: Option<(u64, PageId, tracedraw_render::DraftQuality, bool)>,
    /// Seconds per pixel the last part of a drag frame took to draw: a
    /// part estimated past [`DRAG_PART_SECONDS`] goes to a thread with the
    /// whole page instead of holding the window up.
    #[cfg(not(target_arch = "wasm32"))]
    part_rate: Option<f64>,
    /// Renders started so far, on this thread or another.
    renders: u64,
    /// Since when (egui time) the picture has been the one asked for,
    /// frame after frame: nothing moved and nothing changed.
    #[cfg(not(target_arch = "wasm32"))]
    rested: Option<f64>,
    // A sharp resident mosaic can bypass the picture timer every frame.
    #[cfg(not(target_arch = "wasm32"))]
    backdrop_view: Option<(u64, PageId, f32, egui::Pos2, f64)>,
    /// The whole page drawn small, shown where the picture does not
    /// reach while the view moves (#2048).
    #[cfg(not(target_arch = "wasm32"))]
    backdrop: Option<Backdrop>,
    /// The backdrop being drawn on its thread, if any.
    #[cfg(not(target_arch = "wasm32"))]
    backdrop_job: Option<BackJob>,
    /// Backdrops started so far.
    #[cfg(not(target_arch = "wasm32"))]
    backdrops: u64,
    /// Turns other than the program's, for tests.
    #[cfg(not(target_arch = "wasm32"))]
    turns: Option<&'static Turns>,
    /// The page without the dragged objects and the dragged objects
    /// alone, for the frames of a move shown by laying one over the
    /// other (#5757).
    #[cfg(not(target_arch = "wasm32"))]
    move_layers: Option<Box<MoveLayers>>,
    /// Presentation only. Never used as exact pixels for zoom or history.
    #[cfg(not(target_arch = "wasm32"))]
    released_drag: Option<Box<ReleasedDrag>>,
    /// The move being dragged (the objects and the move, page mm) while
    /// the drawing is given without it (objects shown as an outline while
    /// they move), set by the canvas every frame (#5757).
    pub move_hint: Option<(Vec<ShapeId>, Affine)>,
    /// Every render counts as slow, for tests.
    #[cfg(test)]
    always_slow: bool,
    /// Every picture after the first drawn on its thread, as the program
    /// does, for tests (#3440).
    #[cfg(test)]
    threaded: bool,
    /// A lock a render on its thread takes before drawing, for tests that
    /// hold a render while the view moves on.
    #[cfg(test)]
    hold: Option<std::sync::Arc<std::sync::Mutex<()>>>,
}

/// Screen colours as they would print, on a `N` x `N` x `N` grid of the
/// screen's red, green and blue; colours between are interpolated.
struct ProofLut {
    table: Vec<[f32; 3]>,
}

impl ProofLut {
    const N: usize = 17;

    fn new() -> Self {
        let n = Self::N;
        let step = 1.0 / (n - 1) as f32;
        let mut table = Vec::with_capacity(n * n * n);
        for r in 0..n {
            for g in 0..n {
                for b in 0..n {
                    table.push(tracedraw_core::color::proof_rgb([
                        r as f32 * step,
                        g as f32 * step,
                        b as f32 * step,
                    ]));
                }
            }
        }
        ProofLut { table }
    }

    /// The proofed colour of `rgb` (0 to 1), interpolated between the
    /// eight grid colours around it.
    fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        let n = Self::N;
        let scale = (n - 1) as f32;
        let mut i0 = [0usize; 3];
        let mut t = [0.0f32; 3];
        for k in 0..3 {
            let x = (rgb[k].clamp(0.0, 1.0)) * scale;
            let i = (x.floor() as usize).min(n - 2);
            i0[k] = i;
            t[k] = x - i as f32;
        }
        let at = |r: usize, g: usize, b: usize| self.table[(r * n + g) * n + b];
        let mut out = [0.0f32; 3];
        for (dr, wr) in [(0, 1.0 - t[0]), (1, t[0])] {
            for (dg, wg) in [(0, 1.0 - t[1]), (1, t[1])] {
                for (db, wb) in [(0, 1.0 - t[2]), (1, t[2])] {
                    let w = wr * wg * wb;
                    if w == 0.0 {
                        continue;
                    }
                    let c = at(i0[0] + dr, i0[1] + dg, i0[2] + db);
                    for k in 0..3 {
                        out[k] += c[k] * w;
                    }
                }
            }
        }
        out
    }

    /// A premultiplied pixel, proofed.
    fn pixel(&self, r: u8, g: u8, b: u8, a: u8) -> egui::Color32 {
        if a == 0 {
            return egui::Color32::TRANSPARENT;
        }
        let af = a as f32 / 255.0;
        let un = |v: u8| (v as f32 / 255.0 / af).min(1.0);
        let p = self.apply([un(r), un(g), un(b)]);
        let q = |v: f32| (v.clamp(0.0, 1.0) * af * 255.0).round() as u8;
        egui::Color32::from_rgba_premultiplied(q(p[0]), q(p[1]), q(p[2]), a)
    }
}

fn display_pixels(size: [usize; 2]) -> Option<Vec<egui::Color32>> {
    let len = size[0].checked_mul(size[1])?;
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(len).ok()?;
    Some(pixels)
}

#[cfg(not(target_arch = "wasm32"))]
fn transparent_picture(size: [usize; 2]) -> Option<ColorImage> {
    let mut pixels = display_pixels(size)?;
    pixels.resize(size[0].checked_mul(size[1])?, egui::Color32::TRANSPARENT);
    Some(ColorImage {
        size,
        source_size: egui::vec2(size[0] as f32, size[1] as f32),
        pixels,
    })
}

/// A rendered pixmap as an egui image, proofed through `lut` when given.
fn try_to_image(pixmap: &tiny_skia::Pixmap, lut: Option<&ProofLut>) -> Option<ColorImage> {
    try_image_rows(pixmap, 0..pixmap.height() as usize, lut)
}

fn try_image_rows(
    pixmap: &tiny_skia::Pixmap,
    rows: std::ops::Range<usize>,
    lut: Option<&ProofLut>,
) -> Option<ColorImage> {
    let w = pixmap.width() as usize;
    let size = [w, rows.len()];
    let start = rows.start.checked_mul(w)?;
    let end = rows.end.checked_mul(w)?;
    let mut pixels = display_pixels(size)?;
    if let Some(lut) = lut {
        pixels.extend(pixmap.pixels().get(start..end)?.iter()
            .map(|p| lut.pixel(p.red(), p.green(), p.blue(), p.alpha())));
    } else {
        // Both formats store the same four premultiplied RGBA bytes.
        // Color32 has stronger alignment than Pixmap's byte buffer.
        let rgba = pixmap.data().get(start.checked_mul(4)?..end.checked_mul(4)?)?;
        if let Ok(src) = bytemuck::try_cast_slice::<u8, egui::Color32>(rgba) {
            pixels.extend_from_slice(src);
        } else {
            pixels.resize(end - start, egui::Color32::TRANSPARENT);
            bytemuck::cast_slice_mut(&mut pixels).copy_from_slice(rgba);
        }
    }
    Some(ColorImage::new(size, pixels))
}

#[cfg(test)]
fn to_image(pixmap: &tiny_skia::Pixmap, lut: Option<&ProofLut>) -> ColorImage {
    try_to_image(pixmap, lut).expect("display pixels")
}

#[cfg(test)]
#[test]
fn display_rows_preserve_rgba_and_apply_proof_when_requested() {
    let source = [[240, 64, 22, 255], [75, 50, 14, 96], [0; 4], [4, 3, 2, 8]];
    let mut pixmap = tiny_skia::Pixmap::new(2, 2).unwrap();
    pixmap.data_mut().copy_from_slice(source.as_flattened());
    let full = to_image(&pixmap, None);
    assert_eq!(bytemuck::cast_slice::<_, u8>(&full.pixels), source.as_flattened());
    let rows = try_image_rows(&pixmap, 1..2, None).unwrap();
    assert_eq!(rows.pixels, full.pixels[2..]);

    let lut = ProofLut { table: vec![[0.25, 0.5, 0.75]; ProofLut::N.pow(3)] };
    let proof = to_image(&pixmap, Some(&lut));
    assert_eq!(
        proof.pixels,
        source.map(|[r, g, b, a]| lut.pixel(r, g, b, a))
    );
    assert_ne!(proof.pixels, full.pixels);
}

#[cfg(not(target_arch = "wasm32"))]
const WORKER_RETRY: f64 = 0.25;

#[cfg(all(test, not(target_arch = "wasm32")))]
thread_local! {
    static FAIL_NEXT_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A failed start discards the closure and releases what it owns.
/// Never do the render on the window's thread as a fallback.
#[cfg(not(target_arch = "wasm32"))]
fn start_worker(
    name: &str,
    work: impl FnOnce() + Send + 'static,
) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_NEXT_WORKER.with(|fail| fail.replace(false)) {
        return Err(std::io::Error::other("test worker unavailable"));
    }
    drop(std::thread::Builder::new().name(name.into()).spawn(work)?);
    Ok(())
}

/// The two pictures a move of plain objects is shown with (#5757): the
/// page drawn once without them and they drawn once alone, each frame of
/// the drag laying the second over the first moved by whole device
/// pixels, instead of drawing the page again at every frame. A move of
/// an object that fills much of the window (close up) drew the whole
/// window again at each frame, a few frames behind the pointer.
#[cfg(not(target_arch = "wasm32"))]
struct MoveLayers {
    /// The picture of the drawing as it stands they are for.
    key: Key,
    ids: std::collections::HashSet<ShapeId>,
    state: MoveLayersState,
    /// The last move shown or named, page mm.
    last_move: Option<(f64, f64)>,
}

#[cfg(not(target_arch = "wasm32"))]
static DRAG_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(not(target_arch = "wasm32"))]
struct ReleasedDrag {
    key: Key,
    reach: [usize; 4],
    planes: DragPlanes,
}

#[cfg(not(target_arch = "wasm32"))]
struct FixedUpper {
    image: std::sync::Arc<ColorImage>,
    origin: [usize; 2],
}

#[cfg(not(target_arch = "wasm32"))]
impl FixedUpper {
    fn crop(image: ColorImage) -> Option<Self> {
        let bounds = painted_reach(&image);
        let [x, y, r, b] = bounds;
        if bounds == [0; 4] { return None; }
        if image.size != [r - x, b - y] {
            if let Some(part) = crop_pan_viewport(&image, bounds.map(|v| v as u32)) {
                return Some(Self { image: part.into(), origin: [x, y] });
            }
        }
        Some(Self { image: image.into(), origin: [0, 0] })
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct DragPlanes {
    // A pan reserve may resize on release without moving the camera.
    // Record the actual presented origin, not the temporary paint margin.
    presented_origin: Option<egui::Pos2>,
    screen: Rect,
    margin: i64,
    background: TextureHandle,
    foreground: TextureHandle,
    upper: Option<(TextureHandle, [usize; 2])>,
    shift: (i64, i64),
    bytes: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for DragPlanes {
    fn drop(&mut self) {
        DRAG_BYTES.fetch_sub(self.bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn drag_bytes([w, h]: [usize; 2], [l, t, r, b]: [usize; 4], upper: [usize; 2], limit: usize) -> Option<usize> {
    if l >= r || t >= b { return None; }
    let bytes = w.checked_mul(h)?.checked_add(upper[0].checked_mul(upper[1])?)?.checked_add((r - l).checked_mul(b - t)?)?.checked_mul(4)?;
    (bytes <= limit).then_some(bytes)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn drag_budget_counts_cropped_alpha_and_rejects_overflow() {
    let reduced = curve_budget(RetentionBudget::Reduced);
    let group = [0, 0, 570, 430];
    assert_eq!(drag_bytes([1241, 749], group, [1241, 749], reduced), None);
    assert!(drag_bytes([1241, 749], group, [1200, 749], reduced).is_some());
    assert_eq!(drag_bytes([1, 1], group, [usize::MAX, 2], usize::MAX), None);
    assert_eq!(drag_bytes([10, 10], [2, 3, 4, 6], [0, 0], 424), Some(424));
    assert_eq!(drag_bytes([10, 10], [2, 3, 4, 6], [10, 10], 824), Some(824));
    assert_eq!(drag_bytes([10, 10], [2, 3, 4, 6], [10, 10], 823), None);
    assert_eq!(drag_bytes([10, 10], [2, 3, 4, 6], [0, 0], 423), None);
    assert_eq!(drag_bytes([usize::MAX, 2], [0, 0, 1, 1], [0, 0], usize::MAX), None);
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::large_enum_variant)]
enum MoveLayersState {
    /// The drag cannot be shown so: drawn as before.
    Refused,
    Drawing {
        rx: std::sync::mpsc::Receiver<Option<(ColorImage, DragCrop, Option<FixedUpper>, [usize; 4])>>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    Ready {
        base: std::sync::Arc<ColorImage>,
        moved: DragCrop,
        upper: Option<FixedUpper>,
        /// Bounds of the crop in the original padded image: first column,
        /// first row, last column + 1, last row + 1.
        reach: [usize; 4],
        /// The picture shown when it is one of these frames: its key and
        /// the shift it was laid with, so the next frame only redraws
        /// where the objects were and where they go.
        shown: Option<(Key, i64, i64)>,
        planes: Option<DragPlanes>,
    },
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for MoveLayers {
    fn drop(&mut self) {
        if let MoveLayersState::Drawing { cancel, .. } = &self.state {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Keep only painted pixels between frames. The original device bounds
/// remain available for visibility checks and release positioning.
#[cfg(not(target_arch = "wasm32"))]
struct DragCrop {
    image: std::sync::Arc<ColorImage>,
    margin: i64,
}

#[cfg(not(target_arch = "wasm32"))]
impl DragCrop {
    fn new(base: &ColorImage, image: ColorImage, reach: [usize; 4]) -> Option<Self> {
        let margin = drag_pad(base, &image);
        let image = if reach == [0, 0, image.size[0], image.size[1]] {
            image
        } else {
            crop_pan_viewport(&image, reach.map(|v| v as u32))?
        };
        Some(Self { image: std::sync::Arc::new(image), margin })
    }

    fn compose(&self, base: &ColorImage, upper: Option<&FixedUpper>, reach: [usize; 4],
        dx: i64, dy: i64, area: [usize; 4]) -> ColorImage {
        let [w, h] = self.image.size;
        let x = dx.saturating_add(reach[0] as i64 - self.margin);
        let y = dy.saturating_add(reach[1] as i64 - self.margin);
        if x >= area[2] as i64 || y >= area[3] as i64 {
            return compose_drag(base, upper.map(|u| (u.image.as_ref(), u.origin)), &self.image, [0; 4], 0, 0, area);
        }
        compose_drag(base, upper.map(|u| (u.image.as_ref(), u.origin)), &self.image, [0, 0, w, h], x, y, area)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn cropped_move_matches_padded_pixels_even_when_wider_than_view() {
    let base = ColorImage::filled([6, 6], egui::Color32::WHITE);
    let mut moved = ColorImage::filled([12, 12], egui::Color32::TRANSPARENT);
    let mut upper = ColorImage::filled([6, 6], egui::Color32::TRANSPARENT);
    upper.pixels[15] = egui::Color32::from_black_alpha(32);
    let fixed = FixedUpper::crop(upper.clone()).unwrap();
    assert_eq!(fixed.origin, [3, 2]);
    assert_eq!(fixed.image.size, [1, 1]);
    for x in 2..11 {
        moved.pixels[5 * 12 + x] = egui::Color32::from_black_alpha(127);
    }
    let reach = painted_reach(&moved);
    let crop = DragCrop::new(&base, moved.clone(), reach).unwrap();
    assert_eq!(crop.image.size, [9, 1]);
    for dx in [-12, -2, 0, 3, 8] {
        for area in [[0, 0, 6, 6], [1, 1, 5, 4]] {
            let expected = laid_over(&base, Some(&upper), &moved, reach, dx, 1, area);
            let actual = crop.compose(&base, Some(&fixed), reach, dx, 1, area);
            assert_eq!(actual.pixels, expected.pixels);
        }
    }
}

/// The part `area` (first column, first row, last column + 1, last
/// row + 1, inside the pictures) of `moved` laid over `base` (both
/// premultiplied, with an optional margin on the moving plane) shifted
/// by `dx`, `dy` pixels, its pixels
/// only looked at inside `reach`.
#[cfg(all(test, not(target_arch = "wasm32")))]
fn laid_over(
    base: &ColorImage,
    upper: Option<&ColorImage>,
    moved: &ColorImage,
    reach: [usize; 4],
    dx: i64,
    dy: i64,
    area: [usize; 4],
) -> ColorImage {
    let pad = drag_pad(base, moved);
    compose_drag(base, upper.map(|u| (u, [0, 0])), moved, reach, dx.saturating_sub(pad), dy.saturating_sub(pad), area)
}

#[cfg(not(target_arch = "wasm32"))]
fn compose_drag(
    base: &ColorImage,
    upper: Option<(&ColorImage, [usize; 2])>,
    moved: &ColorImage,
    reach: [usize; 4],
    dx: i64,
    dy: i64,
    area: [usize; 4],
) -> ColorImage {
    let w = base.size[0];
    let [ax0, ay0, ax1, ay1] = area;
    let (aw, ah) = (ax1 - ax0, ay1 - ay0);
    let mut pixels = Vec::with_capacity(aw * ah);
    for y in ay0..ay1 {
        pixels.extend_from_slice(&base.pixels[y * w + ax0..y * w + ax1]);
    }
    let mut blend = |moved: &ColorImage, reach: [usize; 4], dx: i64, dy: i64| {
        let [x0, y0, x1, y1] = reach.map(|v| v as i64);
        let (cx0, cx1) = ((x0 + dx).max(ax0 as i64), (x1 + dx).min(ax1 as i64));
        let (cy0, cy1) = ((y0 + dy).max(ay0 as i64), (y1 + dy).min(ay1 as i64));
        for y in cy0..cy1 {
            let row = (y as usize - ay0) * aw;
            let src_row = (y - dy) as usize * moved.size[0];
            for x in cx0..cx1 {
                let s = moved.pixels[src_row + (x - dx) as usize];
                let a = s.a();
                if a == 0 {
                    continue;
                }
                let d = &mut pixels[row + x as usize - ax0];
                if a == 255 {
                    *d = s;
                    continue;
                }
                let k = u16::from(255 - a);
                let mixed = |sc: u8, dc: u8| (u16::from(sc) + (u16::from(dc) * k + 127) / 255).min(255) as u8;
                *d = egui::Color32::from_rgba_premultiplied(
                    mixed(s.r(), d.r()),
                    mixed(s.g(), d.g()),
                    mixed(s.b(), d.b()),
                    mixed(a, d.a()),
                );
            }
        }
    };
    blend(moved, reach, dx, dy);
    if let Some((upper, [x, y])) = upper {
        blend(upper, [0, 0, upper.size[0], upper.size[1]], x as i64, y as i64);
    }
    ColorImage {
        size: [aw, ah],
        source_size: egui::vec2(aw as f32, ah as f32),
        pixels,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn drag_pad(base: &ColorImage, moved: &ColorImage) -> i64 {
    (moved.size[0].saturating_sub(base.size[0]) / 2) as i64
}

#[cfg(not(target_arch = "wasm32"))]
fn missing_drag_pixels(reach: [usize; 4], dx: i64, dy: i64, w: usize, h: usize, pad: i64) -> bool {
    if pad == 0 {
        return clipped_drag(reach, dx, dy, w, h);
    }
    // A longer move is still safe if the whole source fits on that side.
    // Reject only a shift that exposes a clipped outer edge.
    let [l, t, r, b] = reach;
    let extra = 2 * pad as usize;
    (l == 0 && dx > pad) || (t == 0 && dy > pad)
        || (r == w + extra && dx < -pad) || (b == h + extra && dy < -pad)
}

#[cfg(not(target_arch = "wasm32"))]
fn clipped_drag([l, t, r, b]: [usize; 4], dx: i64, dy: i64, w: usize, h: usize) -> bool {
    (l == 0 && dx > 0) || (t == 0 && dy > 0) || (r == w && dx < 0) || (b == h && dy < 0)
}

/// Decompose the union without uploading an untouched strip between distant positions.
#[cfg(not(target_arch = "wasm32"))]
fn move_uploads(a: [usize; 4], b: [usize; 4]) -> Vec<[usize; 4]> {
    let [l, t, r, bottom] = [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])];
    let mut areas = vec![a];
    if l >= r || t >= bottom {
        areas.push(b);
    } else {
        areas.extend([[b[0], b[1], b[2], t], [b[0], bottom, b[2], b[3]], [b[0], t, l, bottom], [r, t, b[2], bottom]]);
    }
    areas.retain(|v| v[0] < v[2] && v[1] < v[3]);
    areas
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn move_planes_keep_upper_fixed_and_upload_only_the_union() {
    use egui::Color32;
    let mut base = ColorImage::filled([6, 1], Color32::BLACK);
    let mut moved = ColorImage::filled([6, 1], Color32::TRANSPARENT);
    moved.pixels[0] = Color32::RED;
    let mut upper = ColorImage::filled([6, 1], Color32::TRANSPARENT);
    upper.pixels[5] = Color32::from_rgba_premultiplied(0, 0, 128, 128);
    let areas = move_uploads([0, 0, 1, 1], [5, 0, 6, 1]);
    assert_eq!(areas.len(), 2);
    for a in areas {
        let image = laid_over(&base, Some(&upper), &moved, [0, 0, 1, 1], 5, 0, a);
        assert_eq!(image.size, [1, 1]);
        base.pixels[a[0]] = image.pixels[0];
    }
    assert_eq!(base.pixels[5], Color32::from_rgb(127, 0, 128));
    assert_eq!(base.pixels[0], Color32::BLACK);
    let overlap = move_uploads([0, 0, 4, 4], [1, 1, 5, 5]);
    assert_eq!(overlap.iter().map(|a| (a[2]-a[0])*(a[3]-a[1])).sum::<usize>(), 23);
    let base = ColorImage::filled([6, 6], Color32::BLACK);
    let mut padded = ColorImage::filled([10, 10], egui::Color32::TRANSPARENT);
    padded.pixels[48] = egui::Color32::RED;
    let reach = painted_reach(&padded);
    assert_eq!(drag_pad(&base, &padded), 2);
    assert!(!missing_drag_pixels(reach, -2, 0, 6, 6, 2));
    assert!(!missing_drag_pixels(reach, -3, 0, 6, 6, 2));
    assert!(missing_drag_pixels([8, 4, 10, 5], -3, 0, 6, 6, 2));
    assert!(!missing_drag_pixels([8, 4, 10, 5], 3, 0, 6, 6, 2));
    let returned = laid_over(&base, None, &padded, reach, -2, 0, [0, 0, 6, 6]);
    assert_eq!(returned.pixels[16], egui::Color32::RED);
    assert!(clipped_drag([0, 0, 4, 4], 1, 0, 6, 6));
    assert!(!clipped_drag([0, 0, 4, 4], -1, 0, 6, 6));
}

/// Only an unchanged linear transform can reuse the original moving pixels.
#[cfg(not(target_arch = "wasm32"))]
fn release_shift(before: Affine, after: Affine, zoom: f64, reach: [usize; 4], size: (u32, u32), pad: i64) -> Option<(i64, i64)> {
    let [a, b, c, d, x, y] = before.as_coeffs();
    let [e, f, g, h, u, v] = after.as_coeffs();
    if [a, b, c, d] != [e, f, g, h] { return None; }
    let dx = ((u - x) * zoom).round();
    let dy = ((y - v) * zoom).round();
    if !dx.is_finite() || !dy.is_finite() || dx.abs() >= f64::from(size.0) || dy.abs() >= f64::from(size.1) {
        return None;
    }
    let delta = (dx as i64, dy as i64);
    (!missing_drag_pixels(reach, delta.0, delta.1, size.0 as usize, size.1 as usize, pad)).then_some(delta)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn released_drag_uses_final_translation_and_rejects_invalid_sources() {
    let shift = |after, left| release_shift(Affine::translate((2., 3.)), after, 2., [left, 2, 8, 8], (20, 20), 0);
    assert_eq!(shift(Affine::translate((4., 1.)), 1), Some((4, 4)));
    assert_eq!(shift(Affine::translate((4., 1.)), 0), None);
    assert_eq!(shift(Affine::scale(2.), 1), None);
    let reverse = |x| release_shift(Affine::IDENTITY, Affine::translate((x, 60.)),
        1., [0, 0, 1553, 1061], (1241, 749), 156);
    assert_eq!(reverse(-120.), Some((-120, -60)));
    assert_eq!(reverse(-156.), Some((-156, -60)));
    assert_eq!(reverse(-157.), None);
    assert_eq!(shift(Affine::translate((f64::NAN, 0.)), 1), None);
}

#[cfg(not(target_arch = "wasm32"))]
fn device_shift(vt: ViewTransform, tx: f64, ty: f64) -> (i64, i64) {
    ((tx * vt.zoom).round() as i64, (-ty * vt.zoom * vt.stretch_y).round() as i64)
}

/// `reach` moved by `dx`, `dy` and clipped to a `w` by `h` picture.
#[cfg(not(target_arch = "wasm32"))]
fn placed(reach: [usize; 4], dx: i64, dy: i64, w: usize, h: usize) -> [usize; 4] {
    let c = |v: usize, d: i64, max: usize| (v as i64 + d).clamp(0, max as i64) as usize;
    [c(reach[0], dx, w), c(reach[1], dy, h), c(reach[2], dx, w), c(reach[3], dy, h)]
}

/// Where `image` has pixels that are not clear: first column, first row,
/// last column + 1, last row + 1 (all zero when it has none).
#[cfg(not(target_arch = "wasm32"))]
fn painted_reach(image: &ColorImage) -> [usize; 4] {
    let (w, h) = (image.size[0], image.size[1]);
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for y in 0..h {
        let row = &image.pixels[y * w..(y + 1) * w];
        let Some(first) = row.iter().position(|p| p.a() != 0) else {
            continue;
        };
        let last = row.iter().rposition(|p| p.a() != 0).unwrap_or(first);
        x0 = x0.min(first);
        x1 = x1.max(last + 1);
        y0 = y0.min(y);
        y1 = y + 1;
    }
    if x1 <= x0 {
        [0; 4]
    } else {
        [x0, y0, x1, y1]
    }
}

#[cfg(not(target_arch = "wasm32"))]
type DisplayRows = (u32, std::sync::Arc<ColorImage>);

#[cfg(not(target_arch = "wasm32"))]
type PreviewUpdate = ([u32; 2], std::sync::Arc<ColorImage>, bool);

/// Exact display rows shared with the preview queue. Only CPU reuse and
/// the whole-texture fallback need a contiguous picture.
#[cfg(not(target_arch = "wasm32"))]
struct BandedPicture {
    size: [usize; 2],
    bands: Vec<DisplayRows>,
    cpu: Option<ColorImage>,
}

#[cfg(not(target_arch = "wasm32"))]
impl BandedPicture {
    fn new(size: [usize; 2], mut bands: Vec<DisplayRows>) -> Option<Self> {
        let [w, h] = size;
        bands.sort_unstable_by_key(|(y, _)| *y);
        let mut next = 0;
        for (y, part) in &bands {
            let [pw, ph] = part.size;
            if *y as usize != next || pw != w || ph == 0
                || w.checked_mul(ph)? != part.pixels.len()
            {
                return None;
            }
            next = next.checked_add(ph)?;
        }
        (w > 0 && h > 0 && next == h).then_some(Self { size, bands, cpu: None })
    }

    fn assemble(&self) -> Option<ColorImage> {
        let mut pixels = display_pixels(self.size)?;
        for (_, part) in &self.bands {
            pixels.extend_from_slice(&part.pixels);
        }
        Some(ColorImage::new(self.size, pixels))
    }
}


#[cfg(all(test, not(target_arch = "wasm32")))]
fn move_layer_pixels(
    doc: &Document,
    page: PageId,
    opts: &RenderOptions,
    lut: Option<&ProofLut>,
    cancel: &std::sync::atomic::AtomicBool,
) -> Option<ColorImage> {
    use std::sync::atomic::Ordering;
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let pixmap = render_page_cancellable(doc, page, opts, cancel)?;
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    try_to_image(&pixmap, lut)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn cancelled_move_layer_never_supplies_pixels_for_the_next_view() {
    use std::sync::atomic::AtomicBool;
    let doc = Document::new("move", tracedraw_core::geometry::Size::new(20., 20.));
    let page = doc.pages[0].id;
    let opts = RenderOptions { width: 16, height: 16, ..Default::default() };
    assert!(move_layer_pixels(&doc, page, &opts, None, &AtomicBool::new(true)).is_none());
    let active = move_layer_pixels(&doc, page, &opts, None, &AtomicBool::new(false)).unwrap();
    let expected = render_page(&doc, page, &opts).unwrap();
    assert_eq!(active.pixels, try_to_image(&expected, None).unwrap().pixels);
}

#[cfg(not(target_arch = "wasm32"))]
fn disjoint_move_areas(
    opts: &RenderOptions,
    damage: [tracedraw_core::geometry::Rect; 2],
) -> Option<Vec<[u32; 4]>> {
    let w = opts.width as usize;
    let h = opts.height as usize;
    if !damage.iter().all(|r| r.is_finite()) {
        return None;
    }
    let t = opts.view;
    let mut areas: Vec<_> = damage.into_iter().filter_map(|r| {
        let x0 = (t.origin_x + r.x0 * t.zoom - 4.0).floor().clamp(0.0, w as f64) as u32;
        let x1 = (t.origin_x + r.x1 * t.zoom + 4.0).ceil().clamp(0.0, w as f64) as u32;
        let y0 = (t.origin_y - r.y1 * t.zoom * t.stretch_y - 4.0).floor().clamp(0.0, h as f64) as u32;
        let y1 = (t.origin_y - r.y0 * t.zoom * t.stretch_y + 4.0).ceil().clamp(0.0, h as f64) as u32;
        (x0 < x1 && y0 < y1).then_some([x0, y0, x1, y1])
    }).collect();
    if let &[a, b] = areas.as_slice() {
        if let Some([l, t, r, bottom]) = intersect_pan_bounds(a, b) {
            areas.truncate(1);
            // Keep the union disjoint without repainting the corners
            // outside both bounds on a diagonal move.
            areas.extend([
                [b[0], b[1], b[2], t],
                [b[0], bottom, b[2], b[3]],
                [b[0], t, l, bottom],
                [r, t, b[2], bottom],
            ].into_iter().filter(|[x, y, end_x, end_y]| x < end_x && y < end_y));
        }
    }
    Some(areas)
}

#[cfg(not(target_arch = "wasm32"))]
fn move_areas(
    opts: &RenderOptions, damage: [tracedraw_core::geometry::Rect; 2],
) -> Option<Vec<[u32; 4]>> {
    let mut areas = disjoint_move_areas(opts, damage)?;
    let touched = areas.iter()
        .map(|a| u64::from(a[2] - a[0]) * u64::from(a[3] - a[1]))
        .sum::<u64>();
    let pixels = u64::from(opts.width) * u64::from(opts.height);
    if touched > pixels / 4 {
        // A close-up move often exceeds a quarter of the viewport. Render
        // one compact region instead of paying setup for up to five pieces.
        let bounds = areas.iter().copied().reduce(|a, b| [
            a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3]),
        ])?;
        let combined = u64::from(bounds[2] - bounds[0]) * u64::from(bounds[3] - bounds[1]);
        if combined > pixels / 2 {
            if touched <= pixels / 2 { return Some(areas); }
            if edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace",
                    "move patch fallback touched={touched} combined={combined} pixels={pixels}");
            }
            return None;
        }
        areas.clear();
        areas.push(bounds);
    }
    Some(areas)
}

#[cfg(not(target_arch = "wasm32"))]
fn move_patches(
    doc: &Document,
    page: PageId,
    opts: &RenderOptions,
    damage: [tracedraw_core::geometry::Rect; 2],
    lut: Option<&ProofLut>,
    cancel: &std::sync::atomic::AtomicBool,
    prepared: Option<&tracedraw_render::ProgressivePage>,
) -> Option<Vec<MovePatch>> {
    let areas = move_areas(opts, damage)?;
    let mut patches = Vec::with_capacity(areas.len());
    if !areas.is_empty() {
        tracedraw_render::visit_move_tiles(doc, page, opts, &areas, cancel, prepared, |[x, y], patch| {
            patches.push(MovePatch { at: [x as usize, y as usize], pixels: try_to_image(&patch, lut)? });
            Some(())
        })?;
    }
    (!cancel.load(std::sync::atomic::Ordering::Relaxed)).then_some(patches)
}

/// Update the CPU seed on the render thread. The same patches are later
/// uploaded to the original texture, only if it is still the active one.
#[cfg(not(target_arch = "wasm32"))]
fn apply_move_patches(image: &mut ColorImage, patches: &[MovePatch]) -> Option<()> {
    let [w, h] = image.size;
    for patch in patches {
        let [x, y] = patch.at;
        let [pw, ph] = patch.pixels.size;
        if pw == 0 || ph == 0 || x.checked_add(pw)? > w || y.checked_add(ph)? > h
            || patch.pixels.pixels.len() != pw.checked_mul(ph)?
        {
            return None;
        }
        for (row, src) in patch.pixels.pixels.chunks_exact(pw).enumerate() {
            let from = (y + row).checked_mul(w)?.checked_add(x)?;
            image.pixels.get_mut(from..from.checked_add(pw)?)?.copy_from_slice(src);
        }
    }
    Some(())
}

const PAN_PATCH_PIXELS: usize = 8 * 1024 * 1024;

#[cfg(not(target_arch = "wasm32"))]
enum PanPicture {
    Whole(ColorImage),
    ViewportOnly,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
struct PanSchedule {
    visible: Option<[u32; 4]>,
    reserve_direction: egui::Vec2,
    underlay: bool,
}

// An ordinary underlay was rasterized right up to its clipping boundary.
// Once that boundary moves inside the new picture, repaint its antialiased
// fringe together with the exposed strip. The strip renderer adds its own
// effect padding. Keep the two destinations disjoint for translucent pixels.
#[cfg(not(target_arch = "wasm32"))]
fn underlay_interior(start: i64, end: i64, extent: i64) -> Option<(i64, i64)> {
    let first = if start > 0 { start + 2 } else { start };
    let last = if end < extent { end - 2 } else { end };
    (first < last).then_some((first, last))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn underlay_repaints_only_exposed_clip_edges_in_both_directions() {
    assert_eq!(underlay_interior(88, 519, 519), Some((90, 519)));
    assert_eq!(underlay_interior(0, 431, 519), Some((0, 429)));
    assert_eq!(underlay_interior(33, 427, 427), Some((35, 427)));
    assert_eq!(underlay_interior(0, 394, 427), Some((0, 392)));
    assert_eq!(underlay_interior(1, 519, 519), Some((3, 519)));
    assert_eq!(underlay_interior(0, 427, 427), Some((0, 427)));
    assert_eq!(underlay_interior(5, 12, 20), Some((7, 10)));
    assert_eq!(underlay_interior(5, 9, 20), None);
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn pan_picture_phased(
    doc: &Document,
    page: PageId,
    opts: &RenderOptions,
    old: &ColorImage,
    rect: tracedraw_core::geometry::Rect,
    lut: Option<&ProofLut>,
    cancel: &std::sync::atomic::AtomicBool,
    prepared: Option<&tracedraw_render::ProgressivePage>,
    schedule: PanSchedule,
    ready: impl Fn([u32; 2], ColorImage),
    viewport_ready: impl Fn([u32; 4], Option<[u32; 4]>, ColorImage) -> bool,
) -> Option<PanPicture> {
    let [ow, oh] = old.size.map(|n| n as i64);
    let (w, h) = (i64::from(opts.width), i64::from(opts.height));
    let zoom = opts.view.zoom;
    let dx = opts.view.origin_x + rect.x0 * zoom;
    let dy = opts.view.origin_y - rect.y1 * zoom;
    let almost = |a: f64, b: f64| (a - b).abs() < 0.001;
    if !almost(rect.width() * zoom, ow as f64)
        || !almost(rect.height() * zoom, oh as f64)
        || !almost(dx, dx.round()) || !almost(dy, dy.round())
    {
        return None;
    }
    let (dx, dy) = (dx.round() as i64, dy.round() as i64);
    let (l, t, r, b) = (dx.max(0), dy.max(0), dx.saturating_add(ow).min(w), dy.saturating_add(oh).min(h));
    let pixels = w.checked_mul(h)?;
    // A viewport-sized seed can be much smaller than the requested
    // reserve. Never reject its exact visible overlap by sheet area.
    if pixels > PAN_PATCH_PIXELS as i64 || l >= r || t >= b
        || (schedule.visible.is_none() && (r - l) * (b - t) < pixels / 2)
    {
        return None;
    }
    let ((l, r), (t, b)) = if schedule.underlay {
        (underlay_interior(l, r, w)?, underlay_interior(t, b, h)?)
    } else {
        ((l, r), (t, b))
    };
    let areas: Vec<_> = [[0, t, l, b], [r, t, w, b], [0, 0, w, t], [0, b, w, h]]
        .into_iter()
        .filter(|[x0, y0, x1, y1]| x0 < x1 && y0 < y1)
        .map(|rect| rect.map(|n| n as u32))
        .collect();
    let mut out = transparent_picture([w as usize, h as usize])?;
    // Fill the reused center before a cropped viewport can be published.
    for y in t..b {
        let source = ((y - dy) * ow + l - dx) as usize;
        let target = (y * w + l) as usize;
        let len = (r - l) as usize;
        out.pixels.get_mut(target..target + len)?
            .copy_from_slice(old.pixels.get(source..source + len)?);
    }
    paint_pan_areas(doc, page, opts, &areas, Some([l as u32, t as u32, r as u32, b as u32]),
        out, lut, cancel, prepared, schedule, ready, viewport_ready)
}

/// Put missing visible pixels ahead of the margin, without painting any
/// translucent pixel twice. The remainder is the directional reserve.
#[cfg(not(target_arch = "wasm32"))]
struct PanAreas {
    visible: Vec<[u32; 4]>,
    reserve: Vec<[u32; 4]>,
}

#[cfg(not(target_arch = "wasm32"))]
fn intersect_pan_bounds([x, y, r, b]: [u32; 4], [vx, vy, vr, vb]: [u32; 4]) -> Option<[u32; 4]> {
    let [l, t, r, b] = [x.max(vx), y.max(vy), r.min(vr), b.min(vb)];
    (l < r && t < b).then_some([l, t, r, b])
}

#[cfg(not(target_arch = "wasm32"))]
fn prioritize_pan_areas(areas: &[[u32; 4]], viewport: [u32; 4]) -> PanAreas {
    let mut visible = Vec::new();
    let mut reserve = Vec::new();
    for &[x,y,r,b] in areas {
        let Some(hit @ [hx, hy, hr, hb]) = intersect_pan_bounds([x, y, r, b], viewport) else {
            reserve.push([x,y,r,b]);
            continue;
        };
        // Send a small part of a long exposed edge without waiting for
        // the entire edge. Keep the patch count bounded.
        let (wide, length) = if hr - hx >= hb - hy { (true, hr - hx) } else { (false, hb - hy) };
        let step = 192.max(length.div_ceil(4));
        if length > step {
            let first = if wide { [hx, hy, hx + step, hb] } else { [hx, hy, hr, hy + step] };
            let rest = if wide { [hx + step, hy, hr, hb] } else { [hx, hy + step, hr, hb] };
            visible.push(first);
            visible.push(rest);
        } else {
            visible.push(hit);
        }
        reserve.extend([[x,y,r,hy], [x,hb,r,b], [x,hy,hx,hb], [hr,hy,r,hb]]
            .into_iter().filter(|[a,c,d,e]| a < d && c < e));
    }
    PanAreas { visible, reserve }
}

#[cfg(not(target_arch = "wasm32"))]
fn directional_pan_reserve(
    areas: &[[u32; 4]],
    [l, t, r, b]: [u32; 4],
    [w, h]: [u32; 2],
    direction: egui::Vec2,
) -> Vec<[u32; 4]> {
    // Warm the next row or column of world tiles, not the entire sheet.
    const LOOK_AHEAD: u32 = 256;
    let (left, right, x_strip) = if direction.x > 0.0 {
        let edge = r.saturating_add(LOOK_AHEAD).min(w);
        (l, edge, Some([r, t, edge, b]))
    } else if direction.x < 0.0 {
        let edge = l.saturating_sub(LOOK_AHEAD);
        (edge, r, Some([edge, t, l, b]))
    } else {
        (l, r, None)
    };
    let y_strip = if direction.y > 0.0 {
        Some([left, b, right, b.saturating_add(LOOK_AHEAD).min(h)])
    } else if direction.y < 0.0 {
        Some([left, t.saturating_sub(LOOK_AHEAD), right, t])
    } else {
        None
    };
    let strips = if direction.x.abs() >= direction.y.abs() {
        [x_strip, y_strip]
    } else {
        [y_strip, x_strip]
    };
    strips.into_iter().flatten().flat_map(|strip| {
        areas.iter().filter_map(move |&area| intersect_pan_bounds(strip, area))
    }).collect()
}

#[cfg(not(target_arch = "wasm32"))]
fn crop_pan_viewport(image: &ColorImage, [l, t, r, b]: [u32; 4]) -> Option<ColorImage> {
    let [full_w, full_h] = image.size;
    let (l, t, r, b) = (l as usize, t as usize, r as usize, b as usize);
    if l >= r || t >= b || r > full_w || b > full_h {
        return None;
    }
    let size = [r - l, b - t];
    let mut pixels = display_pixels(size)?;
    for row in t..b {
        let start = row * full_w;
        pixels.extend_from_slice(image.pixels.get(start + l..start + r)?);
    }
    Some(ColorImage { size, source_size: egui::vec2(size[0] as f32, size[1] as f32), pixels })
}

#[cfg(not(target_arch = "wasm32"))]
fn pan_viewport_geometry(
    full: &Key,
    area: tracedraw_core::geometry::Rect,
    [l, t, r, b]: [u32; 4],
    ppp: f32,
) -> Option<(Key, tracedraw_core::geometry::Rect)> {
    let (w, h) = full.size;
    if !(ppp.is_finite() && ppp > 0.0) || l >= r || t >= b || r > w || b > h {
        return None;
    }
    let sx = area.width() / f64::from(w);
    let sy = area.height() / f64::from(h);
    if !(sx.is_finite() && sy.is_finite() && sx > 0.0 && sy > 0.0) {
        return None;
    }
    let cropped = tracedraw_core::geometry::Rect::new(
        area.x0 + f64::from(l) * sx,
        area.y1 - f64::from(b) * sy,
        area.x0 + f64::from(r) * sx,
        area.y1 - f64::from(t) * sy,
    );
    let mut key = full.clone();
    key.size = (r - l, b - t);
    key.offset -= egui::vec2(l as f32 / ppp, t as f32 / ppp);
    Some((key, cropped))
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn paint_pan_areas(
    doc: &Document,
    page: PageId,
    opts: &RenderOptions,
    areas: &[[u32; 4]],
    reused: Option<[u32; 4]>,
    mut out: ColorImage,
    lut: Option<&ProofLut>,
    cancel: &std::sync::atomic::AtomicBool,
    prepared: Option<&tracedraw_render::ProgressivePage>,
    schedule: PanSchedule,
    ready: impl Fn([u32; 2], ColorImage),
    viewport_ready: impl Fn([u32; 4], Option<[u32; 4]>, ColorImage) -> bool,
) -> Option<PanPicture> {
    use std::sync::atomic::Ordering;
    let paint = |patches: &[[u32; 4]], target: &mut ColorImage| -> Option<()> {
        let w = target.size[0];
        let paste = |[x, y]: [u32; 2], pixmap: tiny_skia::Pixmap| {
            let patch = try_to_image(&pixmap, lut)?;
            let stride = patch.size[0];
            for (row, source) in patch.pixels.chunks_exact(stride).enumerate() {
                let start = (y as usize + row) * w + x as usize;
                target.pixels.get_mut(start..start + stride)?.copy_from_slice(source);
            }
            ready([x, y], patch);
            Some(())
        };
        match schedule.visible {
            Some(viewport) => tracedraw_render::visit_pan_chunks_in_viewport(
                doc, page, opts, patches, cancel, prepared, viewport, paste,
            ),
            None => tracedraw_render::visit_pan_chunks(doc, page, opts, patches, cancel, prepared, paste),
        }
    };
    if let Some(viewport) = schedule.visible {
        let PanAreas { visible, reserve } = prioritize_pan_areas(areas, viewport);
        if !visible.is_empty() { paint(&visible, &mut out)?; }
        if cancel.load(Ordering::Relaxed) { return None; }
        if let Some(image) = crop_pan_viewport(&out, viewport) {
            let reused = reused.and_then(|old| intersect_pan_bounds(old, viewport));
            if viewport_ready(viewport, reused, image) {
                // The exact viewport is already published. The remainder
                // serves only as a cancellable cache warm-up, never an upload.
                drop(out);
                if schedule.reserve_direction != egui::Vec2::ZERO && !cancel.load(Ordering::Relaxed) {
                    let ahead = directional_pan_reserve(areas, viewport,
                        [opts.width, opts.height], schedule.reserve_direction);
                    if !ahead.is_empty() {
                        let _ = tracedraw_render::visit_pan_chunks_in_viewport(
                            doc, page, opts, &ahead, cancel, prepared, viewport, |_, _| Some(()),
                        );
                    }
                }
                return Some(PanPicture::ViewportOnly);
            }
        }
        // A caller without a viewport receiver still needs a whole picture.
        if !reserve.is_empty() { paint(&reserve, &mut out)?; }
    } else if !areas.is_empty() {
        paint(areas, &mut out)?;
    }
    (!cancel.load(Ordering::Relaxed)).then_some(PanPicture::Whole(out))
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn fresh_pan_picture(
    doc: &Document,
    page: PageId,
    opts: &RenderOptions,
    visible: [u32; 4],
    lut: Option<&ProofLut>,
    cancel: &std::sync::atomic::AtomicBool,
    prepared: Option<&tracedraw_render::ProgressivePage>,
    reserve_direction: egui::Vec2,
    ready: impl Fn([u32; 2], ColorImage),
    viewport_ready: impl Fn([u32; 4], Option<[u32; 4]>, ColorImage) -> bool,
) -> Option<PanPicture> {
    let [w, h] = [opts.width as usize, opts.height as usize];
    if w.checked_mul(h)? > PAN_PATCH_PIXELS {
        return None;
    }
    let out = transparent_picture([w, h])?;
    paint_pan_areas(doc, page, opts, &[[0, 0, opts.width, opts.height]], None, out,
        lut, cancel, prepared, PanSchedule { visible: Some(visible), reserve_direction, underlay: false }, ready, viewport_ready)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[allow(clippy::too_many_arguments)]
fn pan_picture(
    doc: &Document,
    page: PageId,
    opts: &RenderOptions,
    old: &ColorImage,
    rect: tracedraw_core::geometry::Rect,
    lut: Option<&ProofLut>,
    cancel: &std::sync::atomic::AtomicBool,
    prepared: Option<&tracedraw_render::ProgressivePage>,
    visible: Option<[u32; 4]>,
    ready: impl Fn([u32; 2], ColorImage),
) -> Option<ColorImage> {
    match pan_picture_phased(doc, page, opts, old, rect, lut, cancel, prepared,
        PanSchedule { visible, reserve_direction: egui::Vec2::ZERO, underlay: false }, ready, |_, _, _| false)? {
        PanPicture::Whole(image) => Some(image),
        PanPicture::ViewportOnly => None,
    }
}

/// [`Raster::writable_texture`] of these fields, so the rest of the
/// raster stays free to change meanwhile.
fn writable<'a>(
    texture: &'a mut Option<TextureHandle>,
    kept: &Option<Box<FocusStash>>,
) -> Option<&'a mut TextureHandle> {
    let kept = kept.as_ref().map(|k| k.texture.id());
    texture.as_mut().filter(|t| Some(t.id()) != kept)
}

/// What [`Raster::enter_focus`] keeps of the ordinary view's picture.
struct FocusStash {
    key: Key,
    texture: TextureHandle,
    page_rect: tracedraw_core::geometry::Rect,
    picture_page: Option<PageId>,
    shown_fine: bool,
}

#[derive(PartialEq, Clone, Debug)]
struct Key {
    revision: u64,
    page: PageId,
    zoom: f32,
    ppp: f32,
    /// The page origin relative to the canvas: what the render uses. A
    /// canvas that moves (a bar docked elsewhere) without changing size
    /// still needs a new render when the view stays put.
    offset: egui::Vec2,
    size: (u32, u32),
    draft: bool,
    quality: ViewQuality,
    /// The dragged objects as a set: the order the selection was made in
    /// must not invalidate the picture, and the render asks membership.
    preview: Option<(std::collections::HashSet<ShapeId>, [f64; 6])>,
    wireframe: bool,
    simulate_overprints: bool,
    complex_effects: bool,
    proof: bool,
    focus: Option<(Vec<ShapeId>, u32)>,
    /// The Pixels view: the document pixels drawn (dpi, first column, top
    /// row).
    pixels: Option<(u64, i64, i64)>,
}

/// Pixel-affecting display options in effect for this particular picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewQuality {
    transparent_base: bool,
    smooth_bitmaps: bool,
    draft: tracedraw_render::DraftQuality,
}

impl Default for ViewQuality {
    fn default() -> Self {
        Self { transparent_base: false, smooth_bitmaps: true, draft: tracedraw_render::DraftQuality::default() }
    }
}

impl ViewQuality {
    fn current(draft: bool, wireframe: bool, transparent_base: bool) -> Self {
        if wireframe {
            return Self::default();
        }
        Self {
            transparent_base,
            smooth_bitmaps: tracedraw_render::smooth_bitmaps(),
            draft: if draft {
                tracedraw_render::DraftQuality::current()
            } else {
                tracedraw_render::DraftQuality::default()
            },
        }
    }
}

/// The document pixels that cover a screen rectangle: `w` by `h` pixels
/// whose top-left one is column `ix0`, row `iy1` (rows counted up from the
/// page's bottom edge, the row above `iy1` excluded), and where they land
/// on screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PixelWindow {
    pub ix0: i64,
    pub iy1: i64,
    pub w: u32,
    pub h: u32,
    pub screen: Rect,
}

/// Largest side of the Pixels view texture.
const MAX_PIXELS: i64 = 8192;

/// The document pixels at `dpi` behind `rect`, when one of them spans at
/// least one physical screen pixel (`ppp` per point); below that the
/// normal render already shows them.
pub fn pixel_window(view: &View, rect: Rect, dpi: f64, ppp: f32) -> Option<PixelWindow> {
    if !dpi.is_finite() || dpi <= 0.0 || !view.zoom.is_finite() || view.zoom <= 0.0 {
        return None;
    }
    let k = dpi / 25.4;
    if (view.zoom * ppp) as f64 / k < 1.0 {
        return None;
    }
    let tl = view.to_page(rect.left_top());
    let br = view.to_page(rect.right_bottom());
    let ix0 = (tl.x * k).floor() as i64;
    let ix1 = (br.x * k).ceil() as i64;
    let iy0 = (br.y * k).floor() as i64;
    let iy1 = (tl.y * k).ceil() as i64;
    let (w, h) = (ix1 - ix0, iy1 - iy0);
    if w <= 0 || h <= 0 || w > MAX_PIXELS || h > MAX_PIXELS {
        return None;
    }
    let a = view.to_screen(tracedraw_core::geometry::Point::new(
        ix0 as f64 / k,
        iy1 as f64 / k,
    ));
    let b = view.to_screen(tracedraw_core::geometry::Point::new(
        ix1 as f64 / k,
        iy0 as f64 / k,
    ));
    Some(PixelWindow {
        ix0,
        iy1,
        w: w as u32,
        h: h as u32,
        screen: Rect::from_min_max(a, b),
    })
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct EdgeTrace {
    open: Option<u64>,
    last: u64,
    strict_open: Option<u64>,
    strict_first: bool,
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn move_damage_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| !std::env::var_os("TRACEDRAW_MOVE_DAMAGE").is_some_and(|v| v == "0"))
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn translation_damage_with(
    before: &Document, after: &Document, page: PageId, id: ShapeId, transform: Affine, tight: bool,
) -> Option<[tracedraw_core::geometry::Rect; 2]> {
    let [a, b, c, d, x, y] = transform.as_coeffs();
    if [a, b, c, d] != [1.0, 0.0, 0.0, 1.0] || !x.is_finite() || !y.is_finite() {
        return None;
    }
    let old = before.layers_for_page(page).ok()?;
    let new = after.layers_for_page(page).ok()?;
    if old.len() != new.len() {
        return None;
    }
    let mut moved = false;
    for (old, new) in old.into_iter().zip(new) {
        if old.id != new.id || old.shapes.len() != new.shapes.len() {
            return None;
        }
        for (old, new) in old.shapes.iter().zip(&new.shapes) {
            if old.holds_toc() || old.page_number.is_some() && old.id == id {
                return None;
            }
            if old.id != id {
                if old != new { return None; }
                continue;
            }
            if old.wrap_text {
                return None;
            }
            let mut expected = old.clone();
            expected.transform = transform * old.transform;
            if &expected != new { return None; }
            moved = true;
        }
    }
    if !moved {
        return None;
    }
    validated_translation_damage(before, after, id, tight)
}

#[cfg(not(target_arch = "wasm32"))]
fn validated_translation_damage(
    before: &Document, after: &Document, id: ShapeId, tight: bool,
) -> Option<[tracedraw_core::geometry::Rect; 2]> {
    let reach = |doc: &Document| {
        tracedraw_render::moved_reach_with(doc, &[id], Affine::IDENTITY, Affine::IDENTITY, tight)
    };
    Some([reach(before)?, reach(after)?])
}

#[cfg(not(target_arch = "wasm32"))]
fn exact_pan_patches_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| !std::env::var_os("TRACEDRAW_PAN_PATCHES").is_some_and(|v| v == "0"))
}

#[cfg(not(target_arch = "wasm32"))]
fn stroke_preview_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| !std::env::var_os("TRACEDRAW_STROKE_PREVIEW").is_some_and(|v| v == "0"))
}

/// Preview only the exposed part of one canonical tile, not the old picture
/// or the prefetch reserve. The exact pass is responsible for everything.
#[cfg(not(target_arch = "wasm32"))]
fn stroke_preview_area(
    opts: &RenderOptions, [vx, vy, vr, vb]: [u32; 4], old: tracedraw_core::geometry::Rect,
) -> Option<[u32; 4]> {
    let v = opts.view;
    let edge = |p: f64, lo: u32, hi: u32| p.round().clamp(f64::from(lo), f64::from(hi)) as u32;
    let l = edge(v.origin_x + old.x0 * v.zoom, vx, vr);
    let r = edge(v.origin_x + old.x1 * v.zoom, vx, vr);
    let t = edge(v.origin_y - old.y1 * v.zoom, vy, vb);
    let b = edge(v.origin_y - old.y0 * v.zoom, vy, vb);
    let [x, y, r, b] = [[r,t,vr,b], [vx,t,l,b], [vx,b,vr,vb], [vx,vy,vr,t]]
        .into_iter()
        .filter(|[x,y,r,b]| r > x && b > y)
        .max_by_key(|[x,y,r,b]| u64::from(r - x) * u64::from(b - y))?;
    let tile_end = |a: u32, origin: f64| {
        a.saturating_add((256 - (i64::from(a) - origin as i64).rem_euclid(256)) as u32)
    };
    Some([x, y, r.min(tile_end(x, v.origin_x)), b.min(tile_end(y, v.origin_y))])
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn temporary_stroke_preview_only_covers_an_exposed_tile() {
    let opts = RenderOptions { width: 640, height: 480, ..Default::default() };
    let old = tracedraw_core::geometry::Rect::new(0., -480., 400., 0.);
    assert_eq!(stroke_preview_area(&opts, [0, 0, 640, 480], old), Some([400, 0, 512, 256]));
    let covers = tracedraw_core::geometry::Rect::new(0., -480., 640., 0.);
    assert_eq!(stroke_preview_area(&opts, [0, 0, 640, 480], covers), None);
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn edge_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("TRACEDRAW_EDGE_TRACE").is_some())
}

pub(crate) fn fixed_pan_sheet_enabled() -> bool {
    #[cfg(target_arch = "wasm32")]
    return false;
    #[cfg(not(target_arch = "wasm32"))]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var_os("TRACEDRAW_FIXED_PAN_SHEET").is_some_and(|v| v == "1"))
    }
}

pub(crate) fn pan_regions_enabled() -> bool {
    #[cfg(target_arch = "wasm32")]
    return false;
    #[cfg(not(target_arch = "wasm32"))]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| !std::env::var_os("TRACEDRAW_PAN_REGIONS").is_some_and(|v| v == "0"))
    }
}

pub(crate) fn strict_sharp_enabled() -> bool {
    #[cfg(target_arch = "wasm32")]
    return false;
    #[cfg(not(target_arch = "wasm32"))]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| !std::env::var_os("TRACEDRAW_STRICT_SHARP").is_some_and(|v| v == "0"))
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn regions_cover(wanted: Rect, regions: &[(TextureId, Rect)]) -> bool {
    !regions.is_empty() && crate::canvas::outside(wanted, &regions.iter().map(|&(_, at)| at).collect::<Vec<_>>()).is_empty()
}

#[cfg(not(target_arch = "wasm32"))]
fn sharp_region(old: &Key, key: &Key, area: tracedraw_core::geometry::Rect,
    view: &View, ppp: f32, cover: Rect) -> Option<Rect>
{
    let at = exact_placement(old, key, area, view, ppp)?;
    at.contains_rect(cover).then_some(at)
}

#[cfg(not(target_arch = "wasm32"))]
fn exact_placement(old: &Key, key: &Key, area: tracedraw_core::geometry::Rect,
    view: &View, ppp: f32) -> Option<Rect>
{
    let device_zoom = f64::from(view.zoom * ppp);
    let same_sampling = (area.width() * device_zoom - f64::from(old.size.0)).abs() < 0.01
        && (area.height() * device_zoom - f64::from(old.size.1)).abs() < 0.01;
    if old.zoom != view.zoom || old.ppp != ppp || !same_sampling || !old.same_but_view(key, true) {
        return None;
    }
    if key.preview.is_none() && key.focus.is_none() {
        let on_grid = |x: f64| (x - x.round()).abs() < 1e-5;
        if !on_grid(area.x0 * device_zoom) || !on_grid(area.y1 * device_zoom) {
            return None;
        }
    }
    Some(place_on_grid(view, area, old.size, ppp))
}

// Round the camera once. Rounding each projected crop independently breaks
// adjacency at half pixels, especially across the screen origin.
#[cfg(not(target_arch = "wasm32"))]
fn place_on_grid(view: &View, area: tracedraw_core::geometry::Rect, size: (u32, u32), ppp: f32) -> Rect {
    let scale = f64::from(view.zoom * ppp);
    let x = area.x0 * scale;
    let y = area.y1 * scale;
    if (x - x.round()).abs() < 1e-5 && (y - y.round()).abs() < 1e-5 {
        let left = f64::from((view.origin.x * ppp).round()) + x.round();
        let top = f64::from((view.origin.y * ppp).round()) - y.round();
        return Rect::from_min_max(
            egui::pos2(left as f32 / ppp, top as f32 / ppp),
            egui::pos2((left + f64::from(size.0)) as f32 / ppp,
                (top + f64::from(size.1)) as f32 / ppp),
        );
    }
    snap_picture(view.rect_to_screen(area), size, ppp)
}

#[cfg(not(target_arch = "wasm32"))]
fn snap_picture(at: Rect, size: (u32, u32), ppp: f32) -> Rect {
    let min = at.min.to_vec2() * ppp;
    Rect::from_min_max(
        egui::pos2(min.x.round() / ppp, min.y.round() / ppp),
        egui::pos2((min.x.round() + size.0 as f32) / ppp, (min.y.round() + size.1 as f32) / ppp),
    )
}

pub(crate) fn fixed_pan_sheet_rect(
    canvas: Rect,
    ppp: f32,
    max_side: usize,
    margin: u32,
) -> Option<Rect> {
    const MAX_RESERVE: usize = 768;
    if !ppp.is_finite() || ppp <= 0.0 {
        return None;
    }
    let side = max_side.min(3072);
    // Account for Raster::texture adding its own margin after snapping
    // to device pixels. The pad leaves room for outward rounding.
    let margin = margin.min(256) as usize * 2;
    let cap = side.checked_sub(margin + 2)? as f32;
    let [w, h] = [canvas.width() * ppp, canvas.height() * ppp];
    if !(w > 0.0 && h > 0.0 && w <= cap && h <= cap) {
        return None;
    }
    let spare = |size: f32| ((cap - size) * 0.5).floor().min(MAX_RESERVE as f32) as usize;
    let (x, y) = (spare(w), spare(h));
    if x == 0 || y == 0 {
        return None;
    }
    let candidate = |part: usize| {
        let (x, y) = (x * part / MAX_RESERVE, y * part / MAX_RESERVE);
        (canvas.expand2(egui::vec2(x as f32 / ppp, y as f32 / ppp)), x > 0 && y > 0)
    };
    let fits = |rect: Rect| {
        let rect = whole_device_pixels(rect, ppp);
        let w = ((rect.width() * ppp).round().max(1.0) as usize).saturating_add(margin);
        let h = ((rect.height() * ppp).round().max(1.0) as usize).saturating_add(margin);
        w <= side && h <= side && w.saturating_mul(h) <= PAN_PATCH_PIXELS
    };
    let (full, _) = candidate(MAX_RESERVE);
    if fits(full) {
        return Some(full);
    }
    if !fits(canvas) {
        return None;
    }
    // Shrink only the two reserves, never the visible viewport. Keep
    // their proportions so ordinary pans in either axis still reuse it.
    let (mut low, mut high) = (0, MAX_RESERVE);
    while high - low > 1 {
        let mid = (high + low) / 2;
        if fits(candidate(mid).0) {
            low = mid;
        } else {
            high = mid;
        }
    }
    let (rect, has_reserve) = candidate(low);
    has_reserve.then_some(rect)
}

/// Only bake the whole page when it fits the device and the experimental
/// texture budget. The existing bounded sheet remains the fallback.
pub(crate) fn whole_pan_page_rect(
    page: Rect,
    canvas: Rect,
    ppp: f32,
    max_side: usize,
) -> Option<Rect> {
    const MAX_BYTES: f64 = 192.0 * 1024.0 * 1024.0;
    let w = f64::from(page.width() * ppp).ceil() + 2.0;
    let h = f64::from(page.height() * ppp).ceil() + 2.0;
    (page.contains_rect(canvas) && w >= 3.0 && h >= 3.0
        && w <= max_side as f64 && h <= max_side as f64 && w * h * 4.0 <= MAX_BYTES)
        .then_some(page)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn edge_trace_ms() -> u64 {
    static START: std::sync::OnceLock<web_time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(web_time::Instant::now).elapsed().as_millis() as u64
}

impl Raster {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn trace_strict_edge(&mut self, viewport: Rect, exact: &[Rect], had_strip: bool) {
        let ppp = self.requested_picture.as_ref().map_or(1.0, |key| key.ppp);
        let physical = |r: Rect| {
            let point = |p: egui::Pos2| egui::pos2((p.x * ppp - 0.5).ceil(), (p.y * ppp - 0.5).ceil());
            Rect::from_min_max(point(r.min), point(r.max))
        };
        let had_strip = had_strip || self.job.as_ref().filter(|job| !job.cancel.load(std::sync::atomic::Ordering::Relaxed))
            .and_then(Job::uploaded_parts).is_some_and(|parts| {
            parts.iter().any(|p| self.strict_view.is_some_and(|view|
                self.requested_picture.as_ref().and_then(|key| exact_placement(&p.key,key,p.area,&view,ppp))
                    .is_some_and(|at| at.intersect(viewport).is_positive())))
        });
        let viewport = physical(viewport);
        let coverage = exact.iter().copied().map(physical).collect::<Vec<_>>();
        let missing: f32 = crate::canvas::outside(viewport, &coverage).iter()
            .map(|r| r.width() * r.height()).sum::<f32>()
            / (viewport.width() * viewport.height()).max(1.0);
        let now = edge_trace_ms();
        let trace = &mut self.edge_trace;
        if missing > 0.0 && trace.strict_open.is_none() {
            trace.strict_open = Some(now);
            trace.strict_first = false;
            log::info!(target: "tracedraw::edge_trace",
                "strict edge open ms={now} missing={missing:.3} pan={}", self.strict_pan);
        }
        if let Some(open) = trace.strict_open {
            let elapsed = now.saturating_sub(open);
            if had_strip && !trace.strict_first {
                trace.strict_first = true;
                log::info!(target: "tracedraw::edge_trace",
                    "strict first strip submitted ms={now} elapsed_ms={elapsed} missing={missing:.3}");
            }
            if missing == 0.0 {
                trace.strict_open = None;
                log::info!(target: "tracedraw::edge_trace",
                    "strict edge covered ms={now} elapsed_ms={elapsed} had_strip={}", trace.strict_first);
            }
        }
    }

    /// Observe what this canvas frame submits, without changing scheduling.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn trace_canvas_edge(
        &mut self,
        view: &View,
        page: PageId,
        revision: u64,
        viewport: Rect,
        tex: TextureId,
        at: Rect,
        overview: Option<Rect>,
        bands: &[Rect],
    ) {
        let now = edge_trace_ms();
        let approximate_zoom = |z: f32| (z / view.zoom - 1.0).abs() < 0.001;
        let main_sharp = !self.picture_failed && self.key.as_ref().is_some_and(|k| {
            k.page == page && k.revision == revision && approximate_zoom(k.zoom)
                && self.texture.as_ref().is_some_and(|t| t.id() == tex)
        }) || self.levels.iter().any(|l| {
            l.texture.id() == tex && l.key.page == page && l.key.revision == revision
                && approximate_zoom(l.key.zoom)
        });
        let matching_job = self.job.as_ref().is_some_and(|job| {
            job.key.page == page && job.key.revision == revision && approximate_zoom(job.key.zoom)
                && !job.cancel.load(std::sync::atomic::Ordering::Relaxed)
        });
        let job_covers = matching_job && self.job.as_ref().and_then(|j| j.page_rect)
            .is_some_and(|r| view.rect_to_screen(r).contains_rect(viewport.shrink(0.5)));
        let holes = if main_sharp {
            crate::canvas::outside(viewport, &[at])
        } else {
            vec![viewport]
        };
        let remaining = |areas: Vec<Rect>, cover: &[Rect]| -> f32 {
            areas.into_iter().flat_map(|r| crate::canvas::outside(r, cover))
                .map(|r| r.width().max(0.0) * r.height().max(0.0)).sum::<f32>()
                / (viewport.width() * viewport.height()).max(1.0)
        };
        let missing = remaining(holes, if matching_job { bands } else { &[] });
        let fallback = overview.map_or(0.0, |b| {
            remaining(crate::canvas::backdrop_parts(viewport, at, b), bands)
        });
        let trace = &mut self.edge_trace;
        if missing > 0.002 {
            let phase = if trace.open.is_none() {
                trace.open = Some(now);
                "open"
            } else if now.saturating_sub(trace.last) >= 100 {
                "wait"
            } else {
                return;
            };
            trace.last = now;
            log::info!(target: "tracedraw::edge_trace",
                "edge {phase} ms={now} zoom={:.4} missing={:.3} overview={:.3} drawn_job={} active={} useful={matching_job} covers={job_covers} viewport={:?} main={:?}",
                view.zoom, missing, fallback, self.renders, self.job.is_some(), viewport, at);
        } else if let Some(open) = trace.open.take() {
            log::info!(target: "tracedraw::edge_trace",
                "edge sharp ms={now} elapsed_ms={} zoom={:.4} missing={:.3} drawn_job={}",
                now.saturating_sub(open), view.zoom, missing, self.renders);
        }
    }

    /// One move of a fill (or an outline colour) dragged in a colour
    /// picker: the selection's part of the page (`region`, page mm)
    /// rendered anew into the picture shown, which the next moves render
    /// into again. `None` when the render failed: the caller then
    /// renders the whole page as usual.
    #[allow(clippy::too_many_arguments)]
    fn live_frame(
        &mut self,
        doc: &Document,
        page: PageId,
        region: tracedraw_core::geometry::Rect,
        key: &Key,
        vt: ViewTransform,
        screen: Rect,
        preview: Option<Preview>,
    ) -> Option<(TextureId, Rect)> {
        let padding = if !key.wireframe {
            let reach = self.live_colour_reach.filter(|(id, _)| *id == page)
                .map_or_else(|| tracedraw_render::colour_preview_reach(doc, page), |(_, reach)| reach);
            self.live_colour_reach = Some((page, reach));
            if reach.0 && key.complex_effects { return None; }
            tracedraw_render::colour_preview_padding(reach.1, vt.zoom)
        } else {
            0
        };
        // Only cancel once the cropped path is known to be usable. Lenses
        // must leave the whole-frame scheduler in charge of the preview.
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(job) = self.job.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let (w, h) = key.size;
        let Some((x0, y0, rw, rh, sub)) = sub_view(vt, w, h, region) else {
            // The objects lie off the canvas: the picture shown already
            // is the page as it stands.
            self.key = Some(key.clone());
            return Some((self.texture.as_ref()?.id(), screen));
        };
        let (left, top) = (x0.min(padding), y0.min(padding));
        let right = w.saturating_sub(x0 + rw).min(padding);
        let bottom = h.saturating_sub(y0 + rh).min(padding);
        let opts = RenderOptions {
            on_screen: true,
            width: rw + left + right,
            height: rh + top + bottom,
            view: ViewTransform { origin_x: sub.origin_x + f64::from(left),
                origin_y: sub.origin_y + f64::from(top), ..sub },
            preview,
            wireframe: key.wireframe,
            simulate_overprints: key.simulate_overprints,
            complex_effects: key.complex_effects,
            anti_alias: true,
            draft: key.draft,
            draft_quality: Some(key.quality.draft),
            focus: None,
            paper: !key.quality.transparent_base,
            smooth_bitmaps: key.quality.smooth_bitmaps,
            supersample: tracedraw_render::Supersample::Off,
        };
        let lut = key.proof.then(|| {
            self.proof
                .get_or_insert_with(|| std::sync::Arc::new(ProofLut::new()))
                .clone()
        });
        let t = web_time::Instant::now();
        let pixmap = render_page(doc, page, &opts)?;
        let pixmap = if left | top | right | bottom == 0 {
            pixmap
        } else {
            pixmap.clone_rect(tiny_skia::IntRect::from_xywh(left as i32, top as i32, rw, rh)?)?
        };
        let image = try_to_image(&pixmap, lut.as_deref())?;
        self.last_seconds = t.elapsed().as_secs_f64();
        self.renders += 1;
        let texture = writable(&mut self.texture, &self.focus_stash)?;
        texture.set_partial([x0 as usize, y0 as usize], image, CANVAS_FILTER);
        #[cfg(not(target_arch = "wasm32"))]
        { self.pan_pixels = None; }
        self.key = Some(key.clone());
        self.shown_fine = false;
        self.settle = None;
        Some((texture.id(), screen))
    }

    /// The picture of `key` made from the picture shown when `key` only
    /// pans it by whole device pixels at the same zoom ([`Self::pan_reuse`]
    /// on, #5458): the pixels still in view are copied, moved, and only
    /// the rows and columns the pan uncovered are drawn, on the window's
    /// thread. `None` (the usual render follows) unless the picture shown
    /// was kept whole for it, the page draws the same in parts
    /// ([`tracedraw_render::page_redraws_in_parts`]) so the edge meets the
    /// kept pixels exactly, and the edge is at most a quarter of the
    /// picture.
    #[cfg(not(target_arch = "wasm32"))]
    fn pan_from_kept(
        &mut self,
        doc: &Document,
        page: PageId,
        key: &Key,
        vt: ViewTransform,
        ppp: f32,
        screen: Rect,
    ) -> Option<(TextureId, Rect)> {
        if !self.pan_reuse {
            self.option_pan_pixels = None;
            self.pan_ahead = None;
            return None;
        }
        // Do not walk the document to qualify synchronous edge drawing
        // when the main viewport has no completed prefetch to consume.
        if self.main_viewport.is_some() && !self.pan_prefetch && self.pan_ahead.is_none() {
            return None;
        }
        if self.follows_zoom || key.preview.is_some() || key.focus.is_some()
            || self.composite_pan.is_some() || self.picture_failed {
            return None;
        }
        let texture = self.texture.as_ref()?;
        if self.parked_texture_id(texture.id()) || self.sharp_frame_owns(texture.id(), key.zoom)
            || texture.size() != [key.size.0 as usize, key.size.1 as usize] {
            return None;
        }
        let (kept_key, kept) = self.option_pan_pixels.as_ref()?;
        let shown = self.key.as_ref()?;
        if kept_key != shown || !shown.same_but_view(key, false) || shown.zoom != key.zoom {
            return None;
        }
        let (w, h) = key.size;
        let d = (key.offset - shown.offset) * ppp;
        let (dx, dy) = (d.x.round(), d.y.round());
        if (d.x - dx).abs() > 0.01 || (d.y - dy).abs() > 0.01 {
            return None;
        }
        let (dx, dy) = (dx as i64, dy as i64);
        if (dx == 0 && dy == 0) || dx.unsigned_abs() >= u64::from(w) || dy.unsigned_abs() >= u64::from(h) {
            return None;
        }
        let parts = pan_edges(w, h, dx, dy);
        let edge: u64 = parts.iter().map(|&(_, _, pw, ph)| u64::from(pw) * u64::from(ph)).sum();
        if edge * 4 > u64::from(w) * u64::from(h) {
            return None;
        }
        let ok = match self.parts_ok {
            Some((r, p, q, ok)) if r == key.revision && p == key.page && q == key.quality.draft => ok,
            _ => {
                let ok = tracedraw_render::page_redraws_in_parts_with(doc, key.page, key.quality.draft);
                self.parts_ok = Some((key.revision, key.page, key.quality.draft, ok));
                ok
            }
        };
        if !ok || kept.size != [w as usize, h as usize] {
            return None;
        }
        let lut = key.proof.then(|| {
            self.proof
                .get_or_insert_with(|| std::sync::Arc::new(ProofLut::new()))
                .clone()
        });
        // Strips drawn ahead of the pan (#5459) give the edge when one
        // holds it; one drawn for the other way, another zoom or another
        // revision of the drawing is let go (its thread stops).
        let mut ahead_ok = false;
        if let Some(a) = self.pan_ahead.as_mut() {
            a.poll();
            let back = |d: i64, was: i64| d != 0 && was != 0 && d.signum() != was.signum();
            let same = a.key.revision == key.revision
                && a.key.same_but_view(key, false)
                && a.key.zoom == key.zoom;
            if back(dx, a.dir.0) || back(dy, a.dir.1) || !same {
                self.pan_ahead = None;
            } else {
                ahead_ok = true;
            }
        }
        // A cache miss goes through the cancellable pan worker. Never
        // open a PNG or wait for a tile on the main canvas thread.
        if self.main_viewport.is_some() && !ahead_ok {
            if self.pan_prefetch {
                self.start_pan_ahead(page, key, vt, (dx, dy), lut);
            }
            return None;
        }
        let origin = (vt.origin_x, vt.origin_y);
        let from_ahead: Vec<Option<ColorImage>> = parts
            .iter()
            .map(|&(x0, y0, pw, ph)| {
                ahead_ok
                    .then(|| self.pan_ahead.as_ref()?.part(origin, x0, y0, pw, ph))
                    .flatten()
            })
            .collect();
        if self.main_viewport.is_some() && from_ahead.iter().any(Option::is_none) {
            return None;
        }
        let t = web_time::Instant::now();
        let views: Vec<RenderOptions> = parts
            .iter()
            .map(|&(x0, y0, pw, ph)| RenderOptions {
                on_screen: true,
                width: pw,
                height: ph,
                view: ViewTransform {
                    zoom: vt.zoom,
                    origin_x: vt.origin_x - f64::from(x0),
                    origin_y: vt.origin_y - f64::from(y0),
                    stretch_y: vt.stretch_y,
                },
                preview: None,
                wireframe: key.wireframe,
                simulate_overprints: key.simulate_overprints,
                complex_effects: key.complex_effects,
                anti_alias: true,
                draft: key.draft,
                draft_quality: Some(key.quality.draft),
                focus: None,
                paper: !key.quality.transparent_base,
                smooth_bitmaps: key.quality.smooth_bitmaps,
                ..Default::default()
            })
            .collect();
        // The edge drawn as parts of the one view, the page's boxes shared,
        // so what cannot reach a strip, a shadowed polygon included, is
        // passed over (#5460); a strip as large as a picture drawn in bands
        // on all the cores is drawn so, the bands passing over it alike.
        let large = |o: &RenderOptions| u64::from(o.width) * u64::from(o.height) >= PAN_EDGE_IN_BANDS;
        let small: Vec<RenderOptions> = views
            .iter()
            .zip(&from_ahead)
            .filter(|(o, a)| a.is_none() && !large(o))
            .map(|(o, _)| o.clone())
            .collect();
        let mut small = if small.is_empty() {
            Vec::new().into_iter()
        } else {
            tracedraw_render::render_page_parts(doc, page, &small)?.into_iter()
        };
        let mut strips = Vec::with_capacity(parts.len());
        for (part, opts) in from_ahead.into_iter().zip(&views) {
            if let Some(part) = part {
                #[cfg(test)]
                {
                    self.pan_ahead_used += 1;
                }
                strips.push(part);
            } else {
                let pixmap = if large(opts) {
                    render_page(doc, page, opts)?
                } else {
                    small.next()?
                };
                strips.push(try_to_image(&pixmap, lut.as_deref())?);
            }
        }
        // Finish all fallible renders before moving the retained pixels.
        // A queued upload or another owner keeps its original image.
        let texture = self.texture.as_mut()?;
        let (kept_key, pixels) = self.option_pan_pixels.as_mut()?;
        let image = std::sync::Arc::make_mut(pixels);
        shift_pan_overlap(image, dx, dy, &parts);
        for (&(x0, y0, pw, ph), part) in parts.iter().zip(strips) {
            for row in 0..ph as usize {
                let to = (y0 as usize + row) * w as usize + x0 as usize;
                let from = row * pw as usize;
                image.pixels[to..to + pw as usize]
                    .copy_from_slice(&part.pixels[from..from + pw as usize]);
            }
        }
        self.last_seconds = t.elapsed().as_secs_f64();
        self.renders += 1;
        let picture_rect = tracedraw_core::geometry::Rect::new(
            -vt.origin_x / vt.zoom,
            (vt.origin_y - h as f64) / vt.zoom,
            (w as f64 - vt.origin_x) / vt.zoom,
            vt.origin_y / vt.zoom,
        );
        self.pan_texture.upload(texture, image, dx, dy, &parts);
        let id = texture.id();
        *kept_key = key.clone();
        self.pan_pixels = None;
        self.move_seed = None;
        #[cfg(test)]
        {
            self.pan_reused += 1;
        }
        // The visible edge is shown: now, and only now, draw ahead.
        if self.pan_prefetch {
            self.start_pan_ahead(page, key, vt, (dx, dy), lut);
        } else {
            self.pan_ahead = None;
        }
        self.key = Some(key.clone());
        self.page_rect = Some(picture_rect);
        self.shown_fine = false;
        self.settle = None;
        self.zoom_step = None;
        if let Some(job) = self.job.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Some((id, screen))
    }

    /// Draws the strips ahead of a pan of `d` pixels beside the picture
    /// of `key` on a thread (#5459), from the drawing's copy kept for
    /// renders on threads: none is made here, on the window's thread, so
    /// nothing is drawn ahead without one. A strip set drawing ahead of
    /// an earlier step is let go.
    #[cfg(not(target_arch = "wasm32"))]
    fn start_pan_ahead(
        &mut self,
        page: PageId,
        key: &Key,
        vt: ViewTransform,
        d: (i64, i64),
        lut: Option<std::sync::Arc<ProofLut>>,
    ) {
        self.pan_ahead = None;
        let doc = match (&self.snapshot, &self.kept) {
            (Some(doc), _) => doc.clone(),
            (_, Some((r, doc))) if *r == key.revision => doc.clone(),
            _ => return,
        };
        let (w, h) = key.size;
        let parts = pan_ahead_parts(w, h, d.0, d.1);
        if parts.is_empty() {
            return;
        }
        let views: Vec<RenderOptions> = parts
            .iter()
            .map(|&(x0, y0, pw, ph)| RenderOptions {
                on_screen: true,
                width: pw,
                height: ph,
                view: ViewTransform {
                    zoom: vt.zoom,
                    origin_x: vt.origin_x - x0 as f64,
                    origin_y: vt.origin_y - y0 as f64,
                    stretch_y: vt.stretch_y,
                },
                preview: None,
                wireframe: key.wireframe,
                simulate_overprints: key.simulate_overprints,
                complex_effects: key.complex_effects,
                anti_alias: true,
                draft: key.draft,
                draft_quality: Some(key.quality.draft),
                focus: None,
                paper: !key.quality.transparent_base,
                smooth_bitmaps: key.quality.smooth_bitmaps,
                ..Default::default()
            })
            .collect();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = cancel.clone();
        let spawned = std::thread::Builder::new()
            .name("pan-ahead".into())
            .spawn(move || {
                let mut out = Vec::with_capacity(views.len());
                for o in &views {
                    // Let go between strips: a reversal, a newer step or
                    // an edit stops the work before the next one.
                    if stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = tx.send(None);
                        return;
                    }
                    let image = tracedraw_render::render_page_parts(&doc, page, std::slice::from_ref(o))
                        .and_then(|mut v| v.pop())
                        .and_then(|pixmap| try_to_image(&pixmap, lut.as_deref()));
                    match image {
                        Some(image) => out.push(image),
                        None => {
                            let _ = tx.send(None);
                            return;
                        }
                    }
                }
                let _ = tx.send(Some(out));
            });
        if spawned.is_err() {
            return;
        }
        self.pan_ahead = Some(PanAhead {
            key: key.clone(),
            origin: (vt.origin_x, vt.origin_y),
            dir: d,
            parts,
            cancel,
            rx: Some(rx),
            images: None,
        });
    }

    /// The part of the page (page mm, grown by two device pixels) to draw
    /// again into the picture shown for the move just let go, when the
    /// picture shown is the whole page of the drawing before the move
    /// (or a frame of its drag: outside the part redrawn, that is the
    /// same picture), shown the same way as asked now, and only the moved objects
    /// changed, each painting inside its box ([`tracedraw_render::redraw_region`]).
    /// `None` otherwise, and for a part over a quarter of the picture
    /// (drawn on the window's thread, it would hold the window up): the
    /// page is then drawn whole as usual (#4556).
    #[cfg(not(target_arch = "wasm32"))]
    fn moved_region(
        &mut self,
        doc: &Document,
        key: &Key,
        no_window: bool,
        vt: ViewTransform,
    ) -> Option<tracedraw_core::geometry::Rect> {
        let (from, to) = self.move_commit?;
        if key.revision != to {
            if key.revision != from {
                self.move_commit = None;
            }
            return None;
        }
        self.move_commit = None;
        let shown = self.key.as_ref()?;
        let unmoved = Key {
            preview: None,
            // redraw_region rejects pages whose fills change in draft mode.
            draft: key.draft,
            ..shown.clone()
        };
        if self.strict_sharp || self.composite_pan.is_some() || self.picture_failed
            || !no_window
            || key.preview.is_some()
            || key.focus.is_some()
            || self.follows_zoom
            || self.defer
            || self.texture.is_none()
            || shown.revision != from
            || !unmoved.same_but_revision(key)
        {
            return None;
        }
        let (r, before) = self.move_source.as_ref()?;
        if *r != from {
            return None;
        }
        let before = before.upgrade()?;
        let mut region = tracedraw_render::redraw_region_with(&before, doc, key.page, !key.wireframe)?;
        if let Some((ids, transform)) = &shown.preview {
            // The last displayed drag position can lie outside both the
            // start and the final position when the pointer reverses.
            let ids = ids.iter().copied().collect::<Vec<_>>();
            region = region.union(tracedraw_render::moved_reach_with(
                &before, &ids, Affine::IDENTITY, Affine::new(*transform), !key.wireframe,
            )?);
        }
        let grow = 2.0 / vt.zoom.max(1e-9);
        let region = region.inflate(grow, grow);
        let (w, h) = key.size;
        if let Some((_, _, rw, rh, _)) = sub_view(vt, w, h, region) {
            if u64::from(rw) * u64::from(rh) * 4 > u64::from(w) * u64::from(h) {
                return None;
            }
        }
        Some(region)
    }

    /// The part of the page (page mm, grown by two device pixels) a frame
    /// of a live drag changes from the picture shown, and the preview to
    /// draw it with, when the picture shown is of the same drawing shown
    /// the same way with the same objects moved by another transform (or
    /// not moved yet), each moved object paints inside its box, and the
    /// page draws the same in parts ([`tracedraw_render::moved_reach`],
    /// [`tracedraw_render::page_redraws_in_parts`]). `None` otherwise, and
    /// for a part over a sixteenth of the picture or estimated to take
    /// longer than [`DRAG_PART_SECONDS`]: the frame is then drawn whole on
    /// a thread as before (#4483).
    #[cfg(not(target_arch = "wasm32"))]
    fn drag_region(
        &mut self,
        doc: &Document,
        key: &Key,
        no_window: bool,
        vt: ViewTransform,
        preview: Option<&(Vec<ShapeId>, Affine)>,
    ) -> Option<(tracedraw_core::geometry::Rect, Preview)> {
        let (ids, to) = preview?;
        let (set, _) = key.preview.as_ref()?;
        let shown = self.key.as_ref()?;
        if !no_window
            || self.composite_pan.is_some()
            || key.focus.is_some()
            || self.follows_zoom
            || self.defer
            || self.texture.is_none()
            || shown.revision != key.revision
        {
            return None;
        }
        let from = match &shown.preview {
            None => Affine::IDENTITY,
            Some((was, c)) if was == set => Affine::new(*c),
            Some(_) => return None,
        };
        let same_view = Key {
            preview: shown.preview.clone(),
            ..key.clone()
        };
        if same_view != *shown || from == *to {
            return None;
        }
        let ok = match self.parts_ok {
            Some((r, p, q, ok)) if r == key.revision && p == key.page && q == key.quality.draft => ok,
            _ => {
                let ok = tracedraw_render::page_redraws_in_parts_with(doc, key.page, key.quality.draft);
                self.parts_ok = Some((key.revision, key.page, key.quality.draft, ok));
                ok
            }
        };
        if !ok {
            return None;
        }
        let region = tracedraw_render::moved_reach_with(doc, ids, from, *to, !key.wireframe)?;
        let grow = 2.0 / vt.zoom.max(1e-9);
        let region = region.inflate(grow, grow);
        let (w, h) = key.size;
        if let Some((_, _, rw, rh, _)) = sub_view(vt, w, h, region) {
            let px = u64::from(rw) * u64::from(rh);
            if px * 16 > u64::from(w) * u64::from(h)
                || self.part_rate.is_some_and(|r| r * px as f64 > DRAG_PART_SECONDS)
            {
                return None;
            }
        }
        Some((
            region,
            Preview {
                shapes: set.clone(),
                transform: *to,
                // Nothing kept beneath: the part is drawn whole.
                scene: None,
            },
        ))
    }

    /// The [`MoveLayers`] of a move of `ids` (as the set `set`) over the
    /// picture of `key` without the move: started on a thread when new
    /// (or refused), taken from the thread when they are ready.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    fn ensure_move_layers(
        &mut self,
        ctx: &Context,
        doc: &Document,
        page: PageId,
        key: &Key,
        vt: ViewTransform,
        ids: &[ShapeId],
        set: &std::collections::HashSet<ShapeId>,
    ) -> Option<&mut MoveLayers> {
        let base_key = Key {
            preview: None,
            ..key.clone()
        };
        let current = self
            .move_layers
            .as_ref()
            .is_some_and(|l| l.key == base_key && &l.ids == set);
        if !current {
            self.move_layers = None;
            // Whether the move may be shown so is asked on the thread
            // too: on a large drawing the question alone walked it for
            // seconds while the pointer waited (#5832).
            let state = self
                .start_move_layers(ctx, doc, page, key, vt, ids)
                .unwrap_or(MoveLayersState::Refused);
            self.move_layers = Some(Box::new(MoveLayers {
                key: base_key,
                ids: set.clone(),
                state,
                last_move: None,
            }));
        }
        let layers = self.move_layers.as_mut()?;
        if let MoveLayersState::Drawing { rx, .. } = &layers.state {
            match rx.try_recv() {
                Ok(Some((base, moved, upper, reach))) => {
                    layers.state = MoveLayersState::Ready {
                        base: std::sync::Arc::new(base),
                        moved,
                        upper,
                        reach,
                        shown: None,
                        planes: None,
                    };
                }
                Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    layers.state = MoveLayersState::Refused;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        Some(layers)
    }

    /// With the objects drawn only as an outline while they move (Show
    /// objects while transforming off), the [`MoveLayers`] of the move
    /// [`Self::move_hint`] names are drawn while it lasts, and the frame
    /// the move is let go shows them laid together where it put the
    /// objects at once, while the page is drawn anew as usual. A move
    /// close up left the objects where they were for as long as the whole
    /// window took to draw (#5757).
    #[cfg(not(target_arch = "wasm32"))]
    fn move_without_preview(&mut self, ctx: &Context, doc: &Document, page: PageId, key: &Key, no_window: bool, vt: ViewTransform) {
        if key.preview.is_some() {
            return;
        }
        let usable = no_window && key.focus.is_none() && !self.follows_zoom && !self.defer && self.texture.is_some();
        if let Some((ids, to)) = self.move_hint.clone() {
            let [a, b, c, d, tx, ty] = to.as_coeffs();
            let moves_only = (a - 1.0).abs() < 1e-12 && b.abs() < 1e-12 && c.abs() < 1e-12 && (d - 1.0).abs() < 1e-12;
            if !usable || !moves_only || ids.is_empty() {
                return;
            }
            let set = ids.iter().copied().collect();
            if let Some(layers) = self.ensure_move_layers(ctx, doc, page, key, vt, &ids, &set) {
                layers.last_move = Some((tx, ty));
                if matches!(layers.state, MoveLayersState::Drawing { .. }) {
                    ctx.request_repaint_after(std::time::Duration::from_millis(30));
                }
            }
            return;
        }
        // The move let go: the drawing now is the one the move made.
        let Some(layers) = self.move_layers.take() else {
            return;
        };
        let Some((from, to)) = self.move_commit else {
            return;
        };
        let MoveLayersState::Ready { base, moved, upper, reach, .. } = &layers.state else {
            return;
        };
        let Some((tx, ty)) = layers.last_move else {
            return;
        };
        let (w, h) = (key.size.0 as usize, key.size.1 as usize);
        if !usable || key.revision != to || layers.key.revision != from || !layers.key.same_but_revision(key) || base.size != [w, h] {
            return;
        }
        let (dx, dy) = device_shift(vt, tx, ty);
        let pad = moved.margin;
        if missing_drag_pixels(*reach, dx, dy, w, h, pad) { return; }
        let unchanged = self.key.as_ref() == Some(&layers.key);
        if let Some(texture) = self.writable_texture().filter(|t| t.size() == [w, h]) {
            if unchanged {
                for area in move_uploads(placed(*reach, -pad, -pad, w, h), placed(*reach, dx - pad, dy - pad, w, h)) {
                    let image = moved.compose(base, upper.as_ref(), *reach, dx, dy, area);
                    texture.set_partial([area[0], area[1]], image, TextureOptions::LINEAR);
                }
            } else {
                let image = moved.compose(base, upper.as_ref(), *reach, dx, dy, [0, 0, w, h]);
                texture.set(image, TextureOptions::LINEAR);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn finish_direct_move(&mut self) {
        self.released_drag = None;
        // Direct presentation bypasses move_without_preview on release.
        self.move_layers = None;
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn paint_move_planes(&mut self, painter: &egui::Painter, id: TextureId, at: Rect, clip: Rect, view: &View) -> bool {
        let Some(MoveLayersState::Ready { reach, planes: Some(pair), .. }) =
            self.move_layers.as_mut().map(|layers| &mut layers.state) else { return false; };
        if id != pair.background.id() { return false; }
        pair.presented_origin = Some(view.origin);
        pair.screen = at;
        Self::draw_drag_planes(painter, pair, *reach, at, clip)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn draw_drag_planes(painter: &egui::Painter, pair: &DragPlanes, reach: [usize; 4], at: Rect, clip: Rect) -> bool {
        let [w, h] = pair.background.size();
        let [fw, fh] = pair.foreground.size();
        let sx = at.width() / w as f32;
        let sy = at.height() / h as f32;
        let offset = egui::vec2((reach[0] as f32 + (pair.shift.0 - pair.margin) as f32) * sx,
            (reach[1] as f32 + (pair.shift.1 - pair.margin) as f32) * sy);
        let dest = Rect::from_min_size(at.min + offset, egui::vec2(fw as f32 * sx, fh as f32 * sy));
        let painter = painter.with_clip_rect(clip.intersect(at));
        let uv = Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
        painter.image(pair.background.id(), at, uv, egui::Color32::WHITE);
        painter.image(pair.foreground.id(), dest, uv, egui::Color32::WHITE);
        if let Some((upper, [left, top])) = &pair.upper {
            let [uw, uh] = upper.size();
            let origin = at.min + egui::vec2(*left as f32 * sx, *top as f32 * sy);
            let rect = Rect::from_min_size(origin, egui::vec2(uw as f32 * sx, uh as f32 * sy));
            painter.image(upper.id(), rect, uv, egui::Color32::WHITE);
        }
        true
    }

    /// Transfer only handles from a verified translation. The release may
    /// have snapped farther than the last preview; use the committed delta.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn hold_released_drag(&mut self, engine: &tracedraw_core::Engine, eligible: bool) {
        if !eligible || self.released_drag.as_ref().is_some_and(|r| r.key.revision != engine.revision()) {
            self.released_drag = None;
        }
        if !eligible || !self.strict_sharp { return; }
        let Some((from, to)) = self.move_commit else { return };
        let Some(change) = engine.move_change_since(from) else { return };
        let Some(layers) = self.move_layers.as_mut() else { return };
        if from != layers.key.revision || change.revision != to || layers.ids.len() != 1
            || !layers.ids.contains(&change.target) || layers.key.pixels.is_some()
        {
            return;
        }
        let MoveLayersState::Ready { reach, planes: Some(pair), .. } = &layers.state else { return };
        let Some(shift) = release_shift(change.before, change.after,
            f64::from(layers.key.zoom * layers.key.ppp), *reach, layers.key.size, pair.margin) else { return };
        let MoveLayersState::Ready { reach, planes, .. } = &mut layers.state else { return };
        let Some(mut pair) = planes.take() else { return };
        pair.shift = shift;
        let mut key = layers.key.clone();
        key.revision = to;
        if edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace", "move planes retained revision={to} shift={shift:?}");
        }
        self.released_drag = Some(Box::new(ReleasedDrag { key, reach: *reach, planes: pair }));
        self.move_layers = None;
    }

    #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
    pub(crate) fn paint_pending_move(&self, painter: &egui::Painter, page: PageId, view: &View,
        rect: Rect, effects: bool) -> bool {
        let Some(held) = &self.released_drag else { return false };
        let key = &held.key;
        let ppp = painter.ctx().pixels_per_point();
        if key.page != page || key.zoom != view.zoom || key.ppp != ppp
            || held.planes.presented_origin != Some(view.origin) || key.complex_effects != effects
            || key.quality != ViewQuality::current(false, false, self.transparent_base)
            || !held.planes.screen.contains_rect(rect)
        {
            return false;
        }
        Self::draw_drag_planes(painter, &held.planes, held.reach, held.planes.screen, rect)
    }

    /// Composite once, in the same order as the drag, until the exact
    /// picture is ready. Never mix partially opaque strips with this frame.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn paint_released_drag(&mut self, painter: &egui::Painter, rect: Rect, view: &View) -> bool {
        let Some(held) = self.released_drag.as_ref() else { return false };
        if !self.requested_picture.as_ref().is_some_and(|k| {
            k.same_but_view(&held.key, true) && k.zoom == held.key.zoom && k.zoom == view.zoom
        }) || !held.planes.screen.contains_rect(rect)
            || held.planes.presented_origin != Some(view.origin) {
            self.released_drag = None;
            return false;
        }
        Self::draw_drag_planes(painter, &held.planes, held.reach, held.planes.screen, rect)
    }

    /// Preview a translation in device pixels while keeping both stationary
    /// planes fixed. The committed drawing uses the precise page transform.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    fn layered_move_frame(
        &mut self,
        ctx: &Context,
        doc: &Document,
        page: PageId,
        key: &Key,
        no_window: bool,
        vt: ViewTransform,
        screen: Rect,
        preview: Option<&(Vec<ShapeId>, Affine)>,
    ) -> Option<(TextureId, Rect)> {
        let (ids, to) = preview?;
        let (set, _) = key.preview.as_ref()?;
        let [a, b, c, d, tx, ty] = to.as_coeffs();
        let moves_only = (a - 1.0).abs() < 1e-12 && b.abs() < 1e-12 && c.abs() < 1e-12 && (d - 1.0).abs() < 1e-12;
        if !no_window || !moves_only || key.proof || key.focus.is_some() || self.follows_zoom || self.defer {
            return None;
        }
        #[cfg(not(test))]
        let limit = if self.drag_backdrop_enabled {
            curve_budget(retained_texture_budget(ctx))
        } else { 0 };
        #[cfg(test)]
        let limit = 0;
        let shown_key = self.key.clone();
        let source = self.texture.as_ref().map(TextureHandle::id);
        let layers = self.ensure_move_layers(ctx, doc, page, key, vt, ids, set)?;
        layers.last_move = Some((tx, ty));
        let original = shown_key.as_ref() == Some(&layers.key);
        if original && limit > 0 && matches!(layers.state, MoveLayersState::Drawing { .. }) {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
            return source.map(|id| (id, screen));
        }
        let MoveLayersState::Ready { base, moved, upper, reach, shown, planes } = &mut layers.state else {
            return None;
        };
        let (w, h) = (key.size.0 as usize, key.size.1 as usize);
        if base.size != [w, h] {
            return None;
        }
        let (dx, dy) = device_shift(vt, tx, ty);
        let pad = moved.margin;
        if missing_drag_pixels(*reach, dx, dy, w, h, pad) {
            if edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace", "move planes refused clipped source");
            }
            return None;
        }
        use std::sync::atomic::Ordering::Relaxed;
        let device = screen.size() * ctx.pixels_per_point();
        if limit == 0 || DRAG_BYTES.load(Relaxed) > limit || w.max(h) > ctx.input(|i| i.max_texture_side)
            || (device.x - w as f32).abs() > 0.5
            || (device.y - h as f32).abs() > 0.5 {
            *planes = None;
        } else if planes.is_none() {
            let crop_size = moved.image.size;
            let budget = drag_bytes(base.size, [0, 0, crop_size[0], crop_size[1]], upper.as_ref().map_or([0, 0], |u| u.image.size), limit);
            if let Some(bytes) = budget.filter(|_| crop_size[0].max(crop_size[1]) <= ctx.input(|i| i.max_texture_side)) {
                if crop_size == [reach[2] - reach[0], reach[3] - reach[1]] {
                    if DRAG_BYTES.fetch_update(Relaxed, Relaxed, |used| {
                        used.checked_add(bytes).filter(|&sum| sum <= limit)
                    }).is_ok() {
                        *planes = Some(DragPlanes {
                            presented_origin: None,
                            margin: pad,
                            screen,
                            background: ctx.load_texture("Drag base", egui::ImageData::Color(base.clone()), TextureOptions::NEAREST),
                            foreground: ctx.load_texture("Drag object", egui::ImageData::Color(moved.image.clone()), TextureOptions::NEAREST),
                            upper: upper.as_ref().map(|u| (ctx.load_texture("Drag upper", egui::ImageData::Color(u.image.clone()), TextureOptions::NEAREST), u.origin)),
                            shift: (dx, dy), bytes,
                        });
                        if edge_trace_enabled() {
                            log::info!(target: "tracedraw::edge_trace", "move planes GPU ready upper={} bytes={bytes}", upper.is_some());
                        }
                    }
                }
            }
        }
        if planes.is_none() && shown.is_none() && edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace", "move planes CPU fallback limit={limit} used={} device={device:?} base={:?} moved={:?} upper={:?} max_side={}", DRAG_BYTES.load(Relaxed), base.size, moved.image.size, upper.as_ref().map(|u| u.image.size), ctx.input(|i| i.max_texture_side));
        }
        if let Some(pair) = planes {
            if edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace", "move planes GPU shift dx={dx} dy={dy}");
            }
            pair.screen = screen;
            pair.shift = (dx, dy);
            *shown = None;
            let id = pair.background.id();
            if let Some(job) = self.job.take() { job.cancel.store(true, Relaxed); }
            return Some((id, screen));
        }
        let now = placed(*reach, dx - pad, dy - pad, w, h);
        let areas = match shown.as_ref() {
            Some((k, ox, oy)) if shown_key.as_ref() == Some(k) => {
                move_uploads(placed(*reach, *ox - pad, *oy - pad, w, h), now)
            }
            _ if original => move_uploads(placed(*reach, -pad, -pad, w, h), now),
            _ => vec![[0, 0, w, h]],
        };
        let updates: Vec<_> = areas.into_iter().map(|area| {
            (area, moved.compose(base, upper.as_ref(), *reach, dx, dy, area))
        }).collect();
        *shown = Some((key.clone(), dx, dy));
        if let Some(job) = self.job.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let texture = writable(&mut self.texture, &self.focus_stash)?;
        for (area, image) in updates {
            if area == [0, 0, w, h] {
                texture.set(image, CANVAS_FILTER);
            } else {
                texture.set_partial([area[0], area[1]], image, CANVAS_FILTER);
            }
        }
        self.key = Some(key.clone());
        self.shown_fine = false;
        self.settle = None;
        Some((texture.id(), screen))
    }

    /// Validate stacking and render the stationary and moving planes on a
    /// worker. The paint loop only translates the middle texture.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    fn start_move_layers(
        &mut self,
        ctx: &Context,
        doc: &Document,
        page: PageId,
        key: &Key,
        vt: ViewTransform,
        ids: &[ShapeId],
    ) -> Option<MoveLayersState> {
        if key.proof || key.simulate_overprints { return None; }
        // A copy no longer kept is freed on the thread too (#5832).
        let (shared, stale) = match self.snapshot.clone() {
            Some(shared) => (shared, None),
            None => self.copy_of(doc, key.revision),
        };
        let (w, h) = key.size;
        let opts = RenderOptions {
            on_screen: true,
            width: w,
            height: h,
            view: vt,
            preview: None,
            wireframe: key.wireframe,
            simulate_overprints: key.simulate_overprints,
            complex_effects: key.complex_effects,
            anti_alias: true,
            draft: key.draft,
            draft_quality: Some(key.quality.draft),
            focus: None,
            paper: !key.quality.transparent_base,
            smooth_bitmaps: key.quality.smooth_bitmaps,
            ..Default::default()
        };
        let ids = ids.to_vec();
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gives_up = cancel.clone();
        let wake = ctx.clone();
        if edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace", "move planes start ids={} size={w}x{h} shares_source={} owners={}",
                ids.len(), std::ptr::eq(shared.as_ref(), doc), std::sync::Arc::strong_count(&shared));
        }
        let prepared = self.progressive_page.as_ref().filter(|p| p.matches(&shared, page)).cloned();
        #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
        let stationary = self.extreme.as_mut().and_then(|d| d.stationary_task(key, &ids));
        let started = start_worker("canvas-move-layers", move || {
            drop(stale);
            let cancelled = || gives_up.load(std::sync::atomic::Ordering::Relaxed);
            let rendered = tracedraw_render::render_move_snapshot_cropped(
                shared, page, &opts, &ids, &gives_up, prepared,
            );
            let out = rendered.and_then(|(planes, [x, y])| {
                let convert = |pixmap: tiny_skia::Pixmap| {
                    if cancelled() { return None; }
                    try_to_image(&pixmap, None)
                };
                let base = convert(planes.base)?;
                let moved = convert(planes.moved)?;
                let reach = painted_reach(&moved);
                if reach == [0; 4] { return None; }
                let moved = DragCrop::new(&base, moved, reach)?;
                let reach = [reach[0] + x, reach[1] + y, reach[2] + x, reach[3] + y];
                let upper = match planes.upper {
                    // Conservative bounds can leave a completely empty overlay.
                    // Avoid retaining and uploading a viewport of transparent pixels.
                    Some(pixels) if pixels.pixels().iter().any(|p| p.alpha() != 0) => {
                        FixedUpper::crop(convert(pixels)?)
                    }
                    Some(_) => None,
                    None => None,
                };
                (!cancelled()).then_some((base, moved, upper, reach))
            });
            if edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace", "move planes prepared={} cancelled={}", out.is_some(), cancelled());
            }
            #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
            let stationary = stationary.filter(|_| out.is_some());
            if !cancelled() && tx.send(out).is_ok() {
                wake.request_repaint();
                #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
                if let Some(prepare) = stationary {
                    let started = edge_trace_enabled().then(web_time::Instant::now);
                    prepare();
                    if let Some(start) = started {
                        log::info!(target: "tracedraw::edge_trace", "stationary worker us={}", start.elapsed().as_micros());
                    }
                }
            }
        });
        if started.is_err() {
            return None;
        }
        Some(MoveLayersState::Drawing { rx, cancel })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn worker_ready(&self, ctx: &Context) -> bool {
        let Some(until) = self.worker_retry_until else {
            return true;
        };
        let now = ctx.input(|i| i.time);
        if now >= until {
            return true;
        }
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(until - now));
        false
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn worker_failed(&mut self, ctx: &Context, error: std::io::Error) {
        log::warn!("Cannot start a canvas worker: {error}");
        self.worker_retry_until = Some(ctx.input(|i| i.time) + WORKER_RETRY);
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(WORKER_RETRY));
    }

    /// The margin the picture is drawn with: [`Self::margin`] for the
    /// main canvas, none for the Pixels view (`window`) or a page beside
    /// the current one.
    fn margin_for(&self, window: bool) -> u32 {
        if window || self.follows_zoom {
            0
        } else {
            self.margin.min(256)
        }
    }

    /// The colour drag is over: forget the key of the picture shown, and
    /// keep the picture itself, so the next frame renders the whole page
    /// once. The live region covers only what the fast path can prove
    /// the colour changes; a corner of a mitered join, a faint shadow
    /// tail or anything rarer the bounds miss can reach a little past
    /// it, and this draws it as the page stands (#3559).
    pub fn end_live_colour_drag(&mut self) {
        self.live_colour_reach = None;
        self.key = None;
        #[cfg(not(target_arch = "wasm32"))]
        { self.pan_pixels = None; }
    }

    /// Stop unfinished work while keeping the pictures already drawn.
    pub(crate) fn cancel_pending(&mut self) {
        #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
        {
            self.extreme = None;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.job = None;
            self.backdrop_job = None;
            self.rested = None;
            self.pan_regions.clear();
            self.progressive_page = None;
            self.stroke_preview_gate = None;
            if let Some((_, warm)) = self.stroke_preview_warm.take() {
                warm.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            self.move_frame = None;
            self.move_commit_revision = None;
            self.history_handoff = None;
            self.move_damage = None;
        }
    }

    /// Extend the render margin only on the edge being exposed.
    pub(crate) fn pan_render_rect(
        &mut self,
        view: &View,
        viewport: Rect,
        margin: f32,
        reserve: f32,
        now: f64,
    ) -> Rect {
        let previous = self.pan_sample.replace((*view, viewport, now));
        if let Some((before, old_viewport, time)) = previous {
            if before.zoom == view.zoom && old_viewport == viewport && self.zoom_target.is_none() {
                let delta = before.origin - view.origin;
                if delta.length_sq() > 0.0 {
                    let dt = (now - time).clamp(1.0 / 120.0, 0.10);
                    let lead_time = self.last_seconds.clamp(0.05, 0.20);
                    self.pan_lead = delta * (lead_time / dt) as f32;
                }
            } else {
                self.pan_lead = egui::Vec2::ZERO;
            }
        }
        let limit = (reserve - margin).max(0.0);
        self.pan_lead.x = self.pan_lead.x.clamp(-limit, limit);
        self.pan_lead.y = self.pan_lead.y.clamp(-limit, limit);
        let mut rect = viewport.expand(margin);
        rect.min += self.pan_lead.min(egui::Vec2::ZERO);
        rect.max += self.pan_lead.max(egui::Vec2::ZERO);
        rect
    }

    /// Keep the complete normal view visible until the isolated picture arrives.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn focus_entry_pieces(&self, view: &View, viewport: Rect) -> Vec<(TextureId, Rect, Rect)> {
        let Some(normal) = self.focus_session.as_ref().and_then(|s| s.normal.as_ref()) else {
            return Vec::new();
        };
        if let Some(frame) = &normal.sharp_frame {
            return frame.projected(*view, viewport)
                .map(|(id, at)| (id, at, normal.picture_uv(id))).collect();
        }
        normal.shown_meanwhile(view, viewport).map(|(id, at)| (id, at, normal.picture_uv(id)))
            .into_iter().collect()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn sync_group_focus(&mut self, active: bool, drawing: u64, page: PageId, revision: u64) {
        let source = (drawing, page);
        // Page and revision numbers repeat between documents.
        if self.canvas_instance.replace(drawing).is_some_and(|old| old != drawing)
            || self.focus_session.as_ref().is_some_and(|s| s.source != source)
        {
            self.focus_session = None;
            self.invalidate();
            self.texture = None;
            self.page_rect = None;
        }
        if active {
            if let Some(session) = &mut self.focus_session {
                // Release the ordinary textures as soon as an edit makes
                // them obsolete, even when the user stays in the group.
                if session.revision != revision {
                    session.normal = None;
                }
                return;
            }
            self.focus_cover = None;
            self.job = None;
            self.backdrop_job = None;
            // Time spent editing the group is not idle time on the page.
            self.rested = None;
            let mut normal = Box::<Raster>::default();
            std::mem::swap(self, &mut normal);
            self.canvas_instance = Some(drawing);
            self.renders = normal.renders;
            self.backdrops = normal.backdrops;
            self.turns = normal.turns;
            self.focus_session = Some(Box::new(FocusSession {
                source, revision, normal: Some(normal),
            }));
            return;
        }
        let Some(session) = self.focus_session.take() else {
            if self.focus_cover.as_ref().is_some_and(|c| c.source != source || c.revision != revision) {
                self.focus_cover = None;
            }
            return;
        };
        self.cancel_pending();
        let cover = self.key.as_ref().filter(|k| {
            !self.picture_failed && k.page == page && k.focus.is_some()
                && k.preview.is_none() && k.pixels.is_none()
        }).and_then(|key| Some(Box::new(FocusCover {
            source, revision, key: key.clone(), area: self.page_rect?,
            texture: self.texture.as_ref()?.clone(),
        })));
        let valid = session.revision == revision;
        if let Some(mut normal) = session.normal.filter(|_| valid) {
            normal.renders = self.renders;
            normal.backdrops = self.backdrops;
            std::mem::swap(self, &mut normal);
        } else {
            // The old focused image is display-only. A new render must
            // never overwrite it while it still fills gaps between tiles.
            self.invalidate();
            self.texture = None;
            self.page_rect = None;
        }
        self.focus_cover = cover;
    }

    /// A group goes into focus (#6215): the finished picture of the
    /// ordinary view is kept for [`Raster::leave_focus`], then the view is
    /// drawn anew for the focus. Nothing is kept while a render runs, a
    /// pan has the picture shifted, or the view is in focus already.
    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn enter_focus(&mut self) {
        if self.focus_stash.is_none() {
            #[cfg(not(target_arch = "wasm32"))]
            let busy = self.job.is_some()
                || self
                    .texture
                    .as_ref()
                    .is_some_and(|t| self.pan_texture.matches(t.id()));
            #[cfg(target_arch = "wasm32")]
            let busy = false;
            if let (false, Some(key), Some(texture), Some(page_rect)) = (
                busy,
                self.key.clone(),
                self.texture.clone(),
                self.page_rect,
            ) {
                if key.focus.is_none() {
                    self.focus_stash = Some(Box::new(FocusStash {
                        key,
                        texture,
                        page_rect,
                        picture_page: self.picture_page,
                        shown_fine: self.shown_fine,
                    }));
                }
            }
        }
        self.clear_pictures();
    }

    /// Focus left (#6215): the view is drawn anew, but the picture kept by
    /// [`Raster::enter_focus`] comes back with its key, so when the
    /// drawing, the page and the view are what it showed it is shown at
    /// once; else it shows while the new picture is drawn.
    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn leave_focus(&mut self) {
        self.clear_pictures();
        if let Some(kept) = self.focus_stash.take() {
            let FocusStash {
                key,
                texture,
                page_rect,
                picture_page,
                shown_fine,
            } = *kept;
            self.key = Some(key);
            self.texture = Some(texture);
            self.page_rect = Some(page_rect);
            self.picture_page = picture_page;
            self.shown_fine = shown_fine;
        }
    }

    /// The texture shown, to draw into in place: not while it is the
    /// picture kept for the end of focus, which must stay as it is
    /// (#6215); a new texture is made for the focused view instead.
    fn writable_texture(&mut self) -> Option<&mut TextureHandle> {
        writable(&mut self.texture, &self.focus_stash)
    }

    /// Focus left another way (another page shown): the kept picture is
    /// of a view that will not come back.
    pub fn drop_focus_stash(&mut self) {
        self.focus_stash = None;
    }

    /// Drop the cached texture so the next frame re-renders (and the
    /// proofed colours, which the colour settings decide). A picture kept
    /// for the end of focus goes too: what made the picture old (colour
    /// settings, a reload) is not all in its key.
    pub fn invalidate(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        { self.released_drag = None; }
        self.focus_stash = None;
        self.clear_pictures();
    }

    /// The view moves into or out of a focus level: drawn anew, a picture
    /// kept for the end of focus staying (#6215).
    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn refocus(&mut self) {
        self.clear_pictures();
    }

    fn clear_pictures(&mut self) {
        self.key = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.focus_cover = None;
            if let Some(session) = &mut self.focus_session {
                session.normal = None;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.restore_pan_texture();
        #[cfg(not(target_arch = "wasm32"))]
        { self.failed_retry = None; }
        self.live_colour_reach = None;
        self.key = None;
        self.failed_key = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.draft_fills = None;
        }
        self.levels.clear();
        self.proof = None;
        self.settle = None;
        self.zoom_step = None;
        self.cancel_pending();
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.sharp_frame = None;
            self.move_seed = None;
            self.progressive_page = None;
            self.requested_picture = None;
            self.pan_viewport_request = None;
            self.composite_pan = None;
            self.pan_fragments.clear();
            self.backdrop = None;
            self.pan_pixels = None;
            self.drag_backdrop = None;
            self.drag_backdrop_blocked = false;
            self.backdrop_job = None;
            self.move_source = None;
            // Freed on a thread of its own, as a render frees its copy.
            if let Some((_, d)) = self.kept.take() {
                if let Err(error) = start_worker("tracedraw-canvas-release", move || drop(d)) {
                    log::debug!("Cannot start a canvas release worker: {error}");
                }
            }
        }
    }

    /// True once a picture has been rendered.
    pub fn has_picture(&self) -> bool {
        #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
        if self.direct_revision().is_some() {
            return true;
        }
        self.texture.is_some()
    }

    /// How many renders this picture has started.
    /// The part of the page the picture shows, page mm.
    #[cfg(test)]
    pub fn shown_part(&self) -> Option<tracedraw_core::geometry::Rect> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(frame) = &self.composite_pan {
            return Some(frame.area);
        }
        self.page_rect
    }

    pub fn render_count(&self) -> u64 {
        self.renders
    }

    /// True while a picture is on its way: a render running on its
    /// thread, or a moved view waiting to rest before it is rendered.
    #[cfg(any(test, not(target_arch = "wasm32")))]
    pub(crate) fn drawing(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        if self.job.is_some() {
            return true;
        }
        self.settle.is_some()
    }

    /// True when the picture shown was rendered at `zoom`: false while it
    /// is shown scaled after a zoom, until the new one comes (#5346).
    pub fn picture_at_zoom(&self, zoom: f32) -> bool {
        #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
        if let Some(shown) = self.extreme.as_ref().and_then(|d| d.shown_zoom) {
            return shown == zoom;
        }
        self.texture.is_some() && self.key.as_ref().is_some_and(|k| k.zoom == zoom)
    }

    /// Zoom of the visible picture, including a sharp resident mosaic.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn pending_trace(&self) -> String {
        format!("renders={} settle={:?} job={:?} front={:?} requested={:?} pan={:?} viewport={:?} area={:?} awaiting={} strict={}",
            self.render_count(), self.settle, self.job.as_ref().map(|job| (&job.key, job.pan_viewport_ready, job.cancel.load(std::sync::atomic::Ordering::Relaxed))),
            self.key, self.requested_picture, self.pan_viewport_request, self.main_viewport, self.page_rect, self.awaiting_page, self.strict_sharp)
    }

    #[cfg(test)]
    pub fn picture_zoom(&self) -> Option<f32> {
        #[cfg(not(target_arch = "wasm32"))]
        if self.strict_sharp {
            if let Some(request) = self.pan_viewport_request.as_ref()
                .filter(|request| Some(*request) == self.requested_picture.as_ref())
            {
                return Some(request.zoom);
            }
        }
        self.texture.as_ref()?;
        self.key.as_ref().map(|k| k.zoom)
    }

    /// Every picture after the first drawn on its thread, each waiting
    /// for `hold` before it draws, as a slow page would, for tests.
    #[cfg(test)]
    pub fn hold_renders(&mut self, hold: std::sync::Arc<std::sync::Mutex<()>>) {
        self.threaded = true;
        self.hold = Some(hold);
    }

    /// Whether the texture being painted depicts this drag position.
    pub fn shows_transform(
        &self,
        texture: TextureId,
        page: PageId,
        revision: u64,
        ids: &[ShapeId],
        transform: Affine,
    ) -> bool {
        let Some(key) = self.key.as_ref().filter(|key| {
            !self.picture_failed
                && key.page == page
                && key.revision == revision
                && self.texture.as_ref().is_some_and(|t| t.id() == texture)
        }) else {
            return false;
        };
        key.preview.as_ref().is_some_and(|(shown, affine)| {
            !ids.is_empty()
                && shown.len() == ids.len()
                && ids.iter().all(|id| shown.contains(id))
                && *affine == transform.as_coeffs()
        })
    }

    /// The drawing revision of the picture currently held in `texture`.
    pub fn shown_revision(&self) -> Option<u64> {
        #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
        if let Some(revision) = self.direct_revision() {
            return Some(revision);
        }
        self.texture.as_ref()?;
        self.key.as_ref().map(|k| k.revision)
    }

    /// Keep the pre-drag picture even if auto-scroll changes the view.
    /// The live curve overlay draws the geometry being edited.
    pub(crate) fn node_drag_picture(&self, page: PageId, revision: u64, view: &View) -> Option<(TextureId, Rect)> {
        let key = self.key.as_ref()?;
        if key.page != page || key.revision != revision || key.preview.is_some() || key.pixels.is_some() {
            return None;
        }
        Some((self.texture.as_ref()?.id(), view.rect_to_screen(self.page_rect?)))
    }

    /// True when `texture` already holds an up-to-date plain render of `page`
    /// at `revision` for `(view, rect, ppp, complex_effects)` with no job in
    /// flight, so [`Raster::texture`] will return it without reading `doc`.
    pub fn has_exact_plain_picture(
        &self,
        revision: u64,
        page: PageId,
        view: &View,
        rect: Rect,
        ppp: f32,
        complex_effects: bool,
    ) -> bool {
        if self.texture.is_none() {
            return false;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.job.is_some() {
            return false;
        }
        let m = self.margin_for(false);
        let w = (rect.width() * ppp).round().max(1.0) as u32 + 2 * m;
        let h = (rect.height() * ppp).round().max(1.0) as u32 + 2 * m;
        let draft = !self.strict_sharp && self.shown_fine
            && self.key.as_ref().is_some_and(|key| key.draft);
        let want = Key {
            revision,
            page,
            zoom: view.zoom,
            ppp,
            offset: view.origin - rect.min,
            size: (w, h),
            draft,
            quality: ViewQuality::current(draft, false, self.transparent_base),
            preview: None,
            wireframe: false,
            simulate_overprints: false,
            complex_effects,
            proof: false,
            focus: None,
            pixels: None,
        };
        self.key.as_ref() == Some(&want)
    }

    /// True when `Raster` already holds a plain render of `page` at `revision`
    /// covering `rect` for `(view, ppp, complex_effects)` with no job in flight,
    /// including wider desktop sheets (`pan_render_rect` / `fixed_sheet`).
    pub fn covers_plain_picture(
        &self,
        revision: u64,
        page: PageId,
        view: &View,
        rect: Rect,
        ppp: f32,
        complex_effects: bool,
    ) -> bool {
        if self.has_exact_plain_picture(revision, page, view, rect, ppp, complex_effects) {
            return true;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.picture_failed || self.job.is_some() {
                return false;
            }
            let draft = !self.strict_sharp
                && self.shown_fine
                && self.key.as_ref().is_some_and(|key| key.draft);
            let want = Key {
                revision,
                page,
                zoom: view.zoom,
                ppp,
                offset: view.origin - rect.min,
                size: (1, 1),
                draft,
                quality: ViewQuality::current(draft, false, self.transparent_base),
                preview: None,
                wireframe: false,
                simulate_overprints: false,
                complex_effects,
                proof: false,
                focus: None,
                pixels: None,
            };
            if let (Some(old), Some(area), Some(_)) = (&self.key, self.page_rect, &self.texture) {
                if sharp_region(old, &want, area, view, ppp, rect).is_some() {
                    return true;
                }
            }
            if self.strict_sharp && self.ready_exact_pan(&want, view, ppp, rect).is_some() {
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub fn texture(
        &mut self,
        ctx: &Context,
        doc: &Document,
        page: PageId,
        view: &View,
        rect: Rect,
        preview: Option<(Vec<ShapeId>, Affine)>,
        revision: u64,
        wireframe: bool,
        simulate_overprints: bool,
        complex_effects: bool,
        proof: bool,
        focus: Option<(Vec<ShapeId>, f32)>,
        pixel_dpi: Option<f64>,
    ) -> Option<(TextureId, Rect)> {
        #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
        {
            self.waiting_for_turn = false;
        }
        // A texture from another page cannot stand in for the requested
        // one. Quick pages replace it immediately, slow pages leave paper.
        let turned_page = self.picture_page.replace(page).is_some_and(|old| old != page);
        #[cfg(not(target_arch = "wasm32"))]
        let quick_page_turn = if turned_page {
            #[cfg(test)]
            let slow = self.always_slow || self.last_seconds > PAGE_TURN_AT_ONCE;
            #[cfg(not(test))]
            let slow = self.last_seconds > PAGE_TURN_AT_ONCE;
            self.awaiting_page = slow;
            !slow
        } else {
            false
        };
        if turned_page {
            self.invalidate();
            self.texture = None;
            self.page_rect = None;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !self.drag_backdrop_enabled || preview.is_none() {
            self.drag_backdrop = None;
            self.drag_backdrop_blocked = false;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.strict_sharp {
            if let Some((_, token)) = self.stroke_preview_warm.take() {
                token.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        #[cfg(all(not(test), not(target_arch = "wasm32")))]
        if self.extreme_underlay || self.retention_budget != RetentionBudget::Separate
            || !self.levels.is_empty()
            || !self.pan_regions.is_empty()
            || !self.pan_fragments.is_empty()
        {
            let budget = retained_texture_budget(ctx);
            if budget != self.retention_budget {
                if edge_trace_enabled() {
                    log::info!(target: "tracedraw::edge_trace",
                        "texture retention ms={} from={:?} to={budget:?}", edge_trace_ms(), self.retention_budget);
                }
                self.retention_budget = budget;
                self.trim_retained_textures();
            }
        }
        let ppp = ctx.pixels_per_point();
        // The first picture has no overlap to protect. Start on the visible
        // device grid, including for effects that require a whole surface.
        #[cfg(not(target_arch = "wasm32"))]
        let cold_viewport = self.main_viewport.filter(|_| self.texture.is_none()
            && self.snapshot.is_some() && !quick_page_turn
            && ((self.strict_sharp && exact_pan_patches_enabled()) || self.extreme_underlay
                || self.opening_preview.is_some())
            && preview.is_none() && focus.is_none()
            && pixel_dpi.is_none());
        #[cfg(target_arch = "wasm32")]
        let cold_viewport: Option<Rect> = None;
        let rect = whole_device_pixels(cold_viewport.unwrap_or(rect), ppp);
        // The picture is drawn for the view the wheel's glide lands at,
        // not for the view on its way to it: one render a turn, not one
        // for a zoom the glide has already passed. The Pixels view is
        // drawn at one render pixel per document pixel, and where it is
        // drawn is the view; no aim there.
        let zoom_target = self.zoom_target.take();
        let key_view = if pixel_dpi.is_some() {
            *view
        } else {
            zoom_target.unwrap_or(*view)
        };
        let window = pixel_dpi.and_then(|dpi| pixel_window(&key_view, rect, dpi, ppp));
        // The picture reaches `margin` device pixels past the canvas on
        // every side, so a short pan shows sharp pixels instead of the
        // small backdrop at the edge it uncovers (#4291).
        let m = if cold_viewport.is_some() { 0 } else { self.margin_for(window.is_some()) };
        // Move the existing reserve towards newly exposed pixels. Keep
        // the key, render transform and displayed rectangle on one grid.
        #[cfg(not(target_arch = "wasm32"))]
        let rect = if self.extreme_underlay && self.pan_reuse && !self.fixed_pan_sheet
            && self.main_viewport.is_some() && m > 0 && zoom_target.is_none()
            && preview.is_none() && focus.is_none() && pixel_dpi.is_none()
            && self.key.as_ref().is_some_and(|old| old.page == page && old.revision == revision
                && old.zoom == view.zoom && old.ppp == ppp && !old.draft)
        {
            let lead = self.pan_sample.map_or(egui::Vec2::ZERO, |(last, area, _)| {
                if last.zoom != view.zoom || area != rect {
                    return egui::Vec2::ZERO;
                }
                let delta = last.origin - view.origin;
                if delta == egui::Vec2::ZERO { self.pan_lead } else { delta }
            });
            self.pan_lead = lead;
            self.pan_sample = Some((*view, rect, ctx.input(|i| i.time)));
            rect.translate(underlay_pan_shift(lead, m, ppp))
        } else {
            if self.extreme_underlay && !self.fixed_pan_sheet {
                self.pan_sample = None;
                self.pan_lead = egui::Vec2::ZERO;
            }
            rect
        };
        let (w, h) = match window {
            Some(win) => (win.w, win.h),
            None => (
                (rect.width() * ppp).round().max(1.0) as u32 + 2 * m,
                (rect.height() * ppp).round().max(1.0) as u32 + 2 * m,
            ),
        };
        let screen = window.map_or(rect, |win| win.screen).expand(m as f32 / ppp);
        let draft = preview.is_some() && !self.strict_sharp;
        #[cfg(not(target_arch = "wasm32"))]
        let draft = draft || (cold_viewport.is_none() && !self.strict_sharp && preview.is_none() && pixel_dpi.is_none()
            && focus.is_none() && !wireframe && !self.fixed_pan_sheet && !self.follows_zoom
            && !self.defer && self.page_has_draft_fills(doc, page, revision));
        let mut key = Key {
            revision,
            page,
            zoom: key_view.zoom,
            ppp,
            offset: key_view.origin - rect.min,
            size: (w, h),
            draft,
            quality: ViewQuality::current(draft, wireframe, self.transparent_base),
            preview: preview
                .as_ref()
                .map(|(s, t)| (s.iter().copied().collect(), t.as_coeffs())),
            wireframe,
            simulate_overprints,
            complex_effects,
            proof,
            focus: focus
                .as_ref()
                .map(|(ids, v)| (ids.clone(), (v * 1000.0) as u32)),
            pixels: window
                .zip(pixel_dpi)
                .map(|(win, dpi)| ((dpi * 1000.0).round() as u64, win.ix0, win.iy1)),
        };
        // An existing fine picture also satisfies a stationary draft request.
        // Keep its real quality in the key, even if a draft setting now
        // makes the scheduler choose a different initial render.
        if key.draft && key.preview.is_none() {
            let fine = key.clone().with_draft(false);
            if self.key.as_ref() == Some(&fine)
                || self.levels.iter().any(|level| level.key.matches_view(&fine))
            {
                key = fine;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !self.pan_reuse || self.live_region.is_some() || !self.key.as_ref().is_some_and(|old|
            old.zoom == key.zoom && old.same_but_view(&key, false)) {
            self.restore_pan_texture();
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(job) = self.job.as_ref().filter(|job| {
            job.key.quality != ViewQuality::current(job.key.draft, job.key.wireframe, self.transparent_base)
        }) {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let mut vt = match (window, pixel_dpi) {
            // One render pixel per document pixel, the window's top-left
            // one at the corner.
            (Some(win), Some(dpi)) => ViewTransform {
                zoom: dpi / 25.4,
                origin_x: -(win.ix0 as f64),
                origin_y: win.iy1 as f64,
                stretch_y: 1.0,
            },
            _ => ViewTransform {
                zoom: (key_view.zoom * ppp) as f64,
                origin_x: ((key_view.origin.x - rect.min.x) * ppp) as f64 + f64::from(m),
                origin_y: ((key_view.origin.y - rect.min.y) * ppp) as f64 + f64::from(m),
                stretch_y: 1.0,
            },
        };
        // Pans keep the document on one physical-pixel lattice. Subpixel
        // changes in the pointer do not invalidate all the painted pixels.
        if self.main_viewport.is_some() && window.is_none()
            && (preview.is_none() || self.strict_sharp)
            && focus.is_none() && pixel_dpi.is_none()
        {
            vt.origin_x = vt.origin_x.round();
            vt.origin_y = vt.origin_y.round();
        }
        // Prefer a retained three-plane composition to recalculating move
        // damage on every pointer event. Keep the previous frame sharp
        // while the worker prepares an eligible selection.
        #[cfg(not(target_arch = "wasm32"))]
        if self.drag_backdrop_enabled && preview.is_some() {
            let fine = key.clone().with_draft(false);
            if let Some(frame) = self.layered_move_frame(ctx, doc, page, &fine, window.is_none(), vt, screen, preview.as_ref()) {
                self.requested_picture = Some(fine);
                return Some(frame);
            }
            // Keep the exact retained scene and the moving outline until
            // all planes arrive. A second CPU render here would compete
            // with the worker on every pointer sample.
            #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
            if self.strict_sharp && self.exact_drag_source(page, revision, view, ppp)
                && self.move_layers.as_ref().is_some_and(|layers| {
                    matches!(layers.state, MoveLayersState::Drawing { .. })
                        && layers.key.revision == revision && layers.key.page == page
                })
            {
                self.requested_picture = Some(fine);
                ctx.request_repaint_after(std::time::Duration::from_millis(16));
                return None;
            }
        }
        // A fill or an outline colour dragged in a colour picker changes
        // only the selection's look: the part of the page it covers is
        // rendered anew into the picture shown, the rest of which still
        // is the page as it stands (each move only takes the move before
        // back and colours the same objects again, #3559). Skipped while
        // the picture shown is of another view or drawing state: the
        // usual render brings it up to date first.
        // A frame of a live drag: only the part of the page the moved
        // objects covered in the frame shown and the part they cover now
        // are drawn again, into the picture shown, with everything above
        // and beneath them in paint order (#4483). A small object dragged
        // over a large page drew the whole page at every frame.
        #[cfg(not(target_arch = "wasm32"))]
        let drag = {
            // Redraw a small move at the existing texture's quality. A full
            // drag frame on a worker still uses the regular preview quality.
            if preview.is_some() && self.key.as_ref().is_some_and(|shown| !shown.draft) {
                key = key.with_draft(false);
            }
            let patch_view = self.page_rect.map_or(vt, |area| ViewTransform {
                origin_x: -area.x0 * vt.zoom,
                origin_y: area.y1 * vt.zoom,
                ..vt
            });
            let part = if self.main_viewport.is_none() {
                self.drag_region(doc, &key, window.is_none(), patch_view, preview.as_ref())
            } else { None };
            if preview.is_some() && part.is_none() && self.key.as_ref() != Some(&key) {
                key = key.with_draft(draft);
            }
            // A nested focus can change without changing the document
            // revision. Discard the previous group's queued bands before polling.
            if self.job.as_ref().is_some_and(|job| job.key.focus != key.focus) {
                self.job = None;
                self.progressive_page = None;
                self.rested = None;
            }
            self.requested_picture = Some(key.clone());
            part.map(|(region, pv)| (region, pv, patch_view))
        };
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((region, pv, vt)) = drag {
            if let Some(job) = self.job.take() {
                job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            let px = sub_view(vt, w, h, region).map_or(0, |(_, _, rw, rh, _)| u64::from(rw) * u64::from(rh));
            if let Some(out) = self.live_frame(doc, page, region, &key, vt, screen, Some(pv)) {
                self.part_rate = (px > 0).then(|| self.last_seconds / px as f64);
                return Some(out);
            }
        }
        // A frame of a move of plain objects too large on screen for
        // that: the page without them with them laid over it where the
        // drag takes them, both drawn once for the whole drag (#5757).
        #[cfg(not(target_arch = "wasm32"))]
        if !self.drag_backdrop_enabled {
            if let Some(out) = self.layered_move_frame(ctx, doc, page, &key, window.is_none(), vt, screen, preview.as_ref()) {
                return Some(out);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.move_without_preview(ctx, doc, page, &key, window.is_none(), vt);
        // A move just let go: only the part of the page the moved
        // objects left and the part they reach now are drawn again, into
        // the picture of the drawing before the move, when nothing else
        // changed (#4556). A small object dropped on a large page had the
        // whole page drawn again.
        #[cfg(not(target_arch = "wasm32"))]
        let moved = {
            let region = if self.main_viewport.is_none() {
                self.moved_region(doc, &key, window.is_none(), vt)
            } else { None };
            self.move_source = self.snapshot.as_ref()
                .filter(|shared| !self.strict_sharp && window.is_none() && std::ptr::eq(shared.as_ref(), doc))
                .map(|shared| (key.revision, std::sync::Arc::downgrade(shared)));
            region
        };
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(region) = moved {
            if let Some(job) = self.job.take() {
                job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            // Kept pictures of other zooms show the drawing before it.
            self.levels.clear();
            if let Some(out) = self.live_frame(doc, page, region, &key, vt, screen, None) {
                return Some(out);
            }
        }
        let live = self.live_region.filter(|r| {
            (cfg!(target_arch = "wasm32") || self.main_viewport.is_none())
                && !self.strict_sharp && window.is_none()
                && key.preview.is_none()
                && key.focus.is_none()
                && !self.follows_zoom
                && !self.defer
                && r.is_finite()
                && self.texture.is_some()
                && self
                    .key
                    .as_ref()
                    .is_some_and(|k| k.same_but_revision(&key))
        });
        if let Some(region) = live {
            if let Some(out) = self.live_frame(doc, page, region, &key, vt, screen, None) {
                return Some(out);
            }
        }
        // Rested only while the picture stays the one asked for.
        #[cfg(not(target_arch = "wasm32"))]
        let rested = self.rested.take();
        #[cfg(not(target_arch = "wasm32"))]
        let fixed_view = self.main_viewport.filter(|_| self.fixed_pan_sheet
            && key.preview.is_none() && key.focus.is_none() && zoom_target.is_none());
        #[cfg(not(target_arch = "wasm32"))]
        let (fixed_ahead, pan_reversed) = fixed_view.map_or((None, false), |viewport| {
            let now = ctx.input(|i| i.time);
            let previous = self.pan_sample.replace((*view, viewport, now));
            let Some((before, previous_viewport, time)) = previous else {
                return (Some(viewport), false);
            };
            if before.zoom != view.zoom || previous_viewport != viewport || now - time > 0.25 {
                self.fixed_pan_direction = egui::Vec2::ZERO;
                return (Some(viewport), false);
            }
            let delta = before.origin - view.origin;
            let margin = (rect.size() - viewport.size()) * 0.25;
            let step = |d: f32, m: f32| if d.abs() * ppp >= 0.5 {
                d.signum() * m.clamp(0.0, 320.0 / ppp)
            } else { 0.0 };
            let direction = egui::vec2(step(delta.x, margin.x), step(delta.y, margin.y));
            let mut reversed = false;
            if direction != egui::Vec2::ZERO {
                let previous = std::mem::replace(&mut self.fixed_pan_direction, direction);
                reversed = previous.x * direction.x < 0.0 || previous.y * direction.y < 0.0;
            }
            (Some(viewport.translate(direction)), reversed)
        });
        #[cfg(not(target_arch = "wasm32"))]
        let fixed_picture = |raster: &Self, cover: Rect, requested: &Key| {
            let (old, area, tex) = (raster.key.as_ref()?, raster.page_rect?, raster.texture.as_ref()?);
            if raster.picture_failed {
                return None;
            }
            sharp_region(old, requested, area, view, ppp, cover).map(|at| (tex.id(), at))
        };
        #[cfg(not(target_arch = "wasm32"))]
        if self.extreme_underlay && !self.awaiting_page && !self.picture_failed
            && zoom_target.is_none() && !key.draft && self.composite_pan.is_none()
        {
            if let Some(picture) = self.main_viewport.and_then(|viewport| {
                self.resident_underlay(&key, view, ppp, viewport)
            }) {
                // The texture already covers this pan at device resolution.
                // A worker for a previous camera must not replace it later.
                if let Some(job) = self.job.take() {
                    job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                self.settle = None;
                self.zoom_step = None;
                self.rested = rested.or_else(|| Some(ctx.input(|i| i.time)));
                return Some(picture);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !self.awaiting_page && self.strict_sharp && key.preview.is_none()
            && key.focus.is_none() && window.is_none()
        {
            if let Some(picture) = self.main_viewport.and_then(|viewport|
                self.ready_exact_pan(&key, &key_view, ppp, viewport).or_else(||
                    self.adopt_uploaded_pan(&key, &key_view, ppp, viewport)))
            {
                // An unchanged mosaic can bypass strict_frame on this pass.
                self.focus_cover = None;
                // A returning wheel targets its landing grid even while the
                // display is still gliding. Do not consume stale upload messages.
                let warming = self.job.as_ref().is_some_and(|job|
                    job.key == key && job.pan_viewport_ready.is_some() && !pan_reversed);
                if warming {
                    self.poll_job(ctx);
                } else if let Some(mut job) = self.job.take() {
                    job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    self.retain_pan_parts(&mut job);
                }
                if self.pan_viewport_request.as_ref() != Some(&key) {
                    if edge_trace_enabled() {
                        log::info!(target: "tracedraw::edge_trace",
                            "pan viewport already resident ms={} zoom={:.4}", edge_trace_ms(), key.zoom);
                    }
                    self.pan_viewport_request = Some(key.clone());
                }
                self.settle = None;
                self.zoom_step = None;
                self.rested = rested.or_else(|| Some(ctx.input(|i| i.time)));
                return Some(picture);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(viewport) = fixed_view.filter(|_| self.cache_pan_regions && !self.strict_sharp) {
            if fixed_picture(self, viewport, &key).is_none() {
                if let Some((i, at)) = self.pan_regions.iter().enumerate().rev().find_map(|(i, region)| {
                    sharp_region(&region.key, &key, region.page_rect, view, ppp, viewport)
                        .map(|at| (i, at))
                }) {
                    let region = self.pan_regions.remove(i);
                    if let Some(job) = &self.job {
                        job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    self.restore_pan_texture();
                    self.stash_pan_region(&key);
                    self.trim_retained_textures();
                    let id = region.texture.id();
                    self.texture = Some(region.texture);
                    self.key = Some(region.key);
                    self.page_rect = Some(region.page_rect);
                    // The CPU seed belongs to the previous texture, not
                    // the retained region restored here.
                    self.pan_pixels = None;
                    self.picture_failed = false;
                    self.rested = rested.or_else(|| Some(ctx.input(|i| i.time)));
                    return Some((id, at));
                }
            }
        }
        // A render on its thread: taken when ready; while it runs for the
        // view asked for (or the drawing changes faster than it draws), the
        // last picture shows, moved into place.
        // While there is nothing to show but the paper, do not adopt
        // even a completed picture if the requested view has changed.
        #[cfg(not(target_arch = "wasm32"))]
        if self.awaiting_page {
            if let Some(job) = self.job.as_ref().filter(|job| job.key != key) {
                job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(job) = &self.job {
            // A completed pan may be queued just as the gesture reverses.
            // Protect an exact front before polling even the viewport-only
            // message, which precedes the optional offscreen reserve.
            if self.main_viewport.is_some() && self.texture.is_some()
                && !self.picture_failed && self.key.as_ref() == Some(&key)
                && key.preview.is_none() && key.focus.is_none()
                && job.key != key && job.key.same_but_view(&key, true)
            {
                job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if job.key.preview.is_some() && key.preview.is_none() {
                job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if job.key.ppp != key.ppp || job.key.proof != key.proof
                || job.key.simulate_overprints != key.simulate_overprints
                || job.key.wireframe != key.wireframe || job.key.complex_effects != key.complex_effects
            {
                job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(old_viewport) = job.pan_viewport_ready {
                let new_scale = zoom_distance(job.key.zoom, key.zoom) > 1.0 + 1e-6;
                if job.key.same_but_view(&key, true)
                    && (new_scale || (zoom_target.is_none() && job.key.zoom == key.zoom
                        && (pan_reversed || self.main_viewport.is_some_and(|wanted| {
                            !view.rect_to_screen(old_viewport).expand(0.5 / ppp).contains_rect(wanted)
                        }))))
                {
                    // The viewport is safe in its own texture. A reserve
                    // for the previous visible area must not block this one.
                    if !job.cancel.swap(true, std::sync::atomic::Ordering::Relaxed) && edge_trace_enabled() {
                        log::info!(target: "tracedraw::edge_trace", "pan reserve cancelled ms={}", edge_trace_ms());
                    }
                }
            }
            if self.extreme_underlay && self.underlay_overview && job.key != key
                && self.texture.is_some() && !self.picture_failed
                && (self.last_seconds >= FINE_REST || self.retention_budget < RetentionBudget::Separate)
                && job.key.same_but_view(&key, true)
                && self.main_viewport.zip(job.page_rect).is_some_and(|(viewport, area)| {
                    stale_underlay(job.key.zoom, key.zoom, key_view.rect_to_screen(area), viewport)
                })
                && !job.cancel.swap(true, std::sync::atomic::Ordering::Relaxed)
                && edge_trace_enabled()
            {
                log::info!(target: "tracedraw::edge_trace",
                    "stale underlay cancelled ms={} old_zoom={} zoom={}", edge_trace_ms(), job.key.zoom, key.zoom);
            }
            if self.strict_sharp && exact_pan_patches_enabled() && zoom_target.is_none()
                && job.key.zoom == key.zoom && job.key.same_but_view(&key, true)
                && self.main_viewport.is_some_and(|v| {
                    job.page_rect.is_some_and(|area| !view.rect_to_screen(area).contains(v.center()))
                })
            {
                job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(viewport) = fixed_view {
                if (pan_reversed || fixed_picture(self, viewport, &key).is_some())
                    && job.key.zoom == key.zoom && job.key.same_but_view(&key, false)
                    && job.page_rect.is_some_and(|area| !view.rect_to_screen(area).contains_rect(viewport))
                {
                    // A reversal can make the pending sheet worse than the current one.
                    job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            // Mark stale results before polling, including a result that
            // arrived since the document changed.
            if !self.follows_zoom && job.key.revision != key.revision {
                let now = ctx.input(|i| i.time);
                let since = match self.revision_since {
                    Some((rev, t)) if rev == key.revision => t,
                    _ => {
                        self.revision_since = Some((key.revision, now));
                        now
                    }
                };
                let due = since + REVISION_REST;
                if now >= due {
                    job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(due - now));
                }
            } else if self.zooms_at_once(&job.key, &key)
                && job.key.same_but_view(&key, true)
            {
                // Cancellation ignores the backing size. Exact reuse does not.
                let now = ctx.input(|i| i.time);
                // Keep the turn through a wheel burst. Once the wheel
                // settles, stop rendering the zoom the view has left.
                let due = match &self.settle {
                    Some((k, due)) if *k == key => *due,
                    _ => {
                        let gap = self.zoom_step.map_or(0.0, |t| (now - t).max(0.0));
                        self.zoom_step = Some(now);
                        now + (gap * ZOOM_SETTLE_PACE).clamp(ZOOM_SETTLE_MIN, SETTLE_SECONDS)
                    }
                };
                if now < due {
                    self.settle = Some((key.clone(), due));
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(due - now));
                } else {
                    job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            if self.poll_job(ctx) {
                return self.main_viewport.and_then(|wanted| self.ready_exact_pan(&key, view, ppp, wanted))
                    .or_else(|| fixed_view.and_then(|viewport| fixed_picture(self, viewport, &key)))
                    .or_else(|| self.shown_meanwhile(view, screen));
            }
            if key.draft && key.preview.is_none() {
                let fine = key.clone().with_draft(false);
                if self.key.as_ref() == Some(&fine) {
                    // A fine result may have arrived after this frame chose
                    // its initial draft key. Do not restore the parked draft
                    // over the result we have just accepted.
                    key = fine;
                    self.requested_picture = Some(key.clone());
                }
            }
            // A finished worker may have made a mosaic exact on this poll.
            // Its primary texture alone can cover only one of its pieces.
            if window.is_none() && key.preview.is_none() && key.focus.is_none() && !self.awaiting_page {
                if let Some(picture) = self.main_viewport.and_then(|wanted|
                    self.ready_exact_pan(&key, &key_view, ppp, wanted))
                {
                    return Some(picture);
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !self.awaiting_page && self.pan_viewport_request.as_ref() == Some(&key) {
            if let Some(picture) = self.main_viewport.and_then(|viewport| fixed_picture(self, viewport, &key)) {
                self.rested = rested.or_else(|| Some(ctx.input(|i| i.time)));
                return Some(picture);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let fixed_prefetch = if let Some(viewport) = fixed_view {
            if let Some(picture) = fixed_picture(self, viewport, &key) {
                if fixed_ahead.is_some_and(|ahead| picture.1.contains_rect(ahead)) {
                    self.rested = rested.or_else(|| Some(ctx.input(|i| i.time)));
                    return Some(picture);
                }
                true
            } else { false }
        } else { false };
        #[cfg(target_arch = "wasm32")]
        let fixed_prefetch = false;
        // Back at a zoom the view showed: its kept picture at once, no
        // render (#3894).
        if window.is_none()
            && !self.follows_zoom
            && !(self.strict_sharp && self.main_viewport.is_some())
            && self.key.as_ref() != Some(&key)
            && self.back_to_level(&key)
        {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(job) = self.job.take() {
                job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.failed_retry.as_ref().is_some_and(|(old, _)| old != &key)
        {
            self.failed_retry = None;
        }
        if self.failed_key.as_ref() == Some(&key) {
            #[cfg(not(target_arch = "wasm32"))]
            {
                if self.main_viewport.is_none() {
                    return self.shown_meanwhile(view, screen);
                }
                // A transient allocation or I/O miss gets one delayed retry.
                let now = ctx.input(|i| i.time);
                let (_, due) = self.failed_retry.get_or_insert_with(|| (key.clone(), now + 0.1));
                if now < *due {
                    if due.is_finite() {
                        ctx.request_repaint_after(std::time::Duration::from_secs_f64(*due - now));
                    }
                    return self.shown_meanwhile(view, screen);
                }
                *due = f64::INFINITY;
                self.failed_key = None;
            }
            #[cfg(target_arch = "wasm32")]
            return None;
        }
        // The picture asked for is shown, drawn quickly (large procedural
        // fills on a coarser grid): once the view has rested a moment it
        // is drawn once more at full quality, on a thread, the quick one
        // showing until then (#4902). Pictures of a moving view, of a
        // drag and of the pages beside the current one stay quick.
        #[cfg(not(target_arch = "wasm32"))]
        let mut fine_pass = self.awaiting_page;
        #[cfg(not(target_arch = "wasm32"))]
        if self.key.as_ref() == Some(&key)
            && self.texture.is_some()
            && !self.shown_fine
            && key.draft
            && self.job.is_none()
            && window.is_none()
            && !self.follows_zoom
            && !self.defer
            && key.preview.is_none()
            && key.focus.is_none()
            && zoom_target.is_none()
            && self.page_has_draft_fills(doc, page, revision)
        {
            let now = ctx.input(|i| i.time);
            let since = rested.unwrap_or(now);
            if now - since >= FINE_REST {
                fine_pass = true;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(FINE_REST - (now - since)));
            }
        }
        #[cfg(target_arch = "wasm32")]
        let fine_pass = false;
        if self.key.as_ref() == Some(&key) && !fine_pass {
            if let Some(t) = &self.texture {
                self.settle = None;
                self.zoom_step = None;
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.rested = rested.or_else(|| Some(ctx.input(|i| i.time)));
                }
                // The picture of the view the glide lands at, shown while
                // the view is still on its way to it: placed by the view
                // the canvas shows, filling the window exactly once the
                // view has landed on it.
                let carried = zoom_target.is_some()
                    && (key_view.zoom != view.zoom || key_view.origin != view.origin);
                let at = if carried {
                    self.page_rect.map_or(screen, |r| view.rect_to_screen(r))
                } else {
                    screen
                };
                return Some((t.id(), at));
            }
        }
        // The view moved (pan, scroll, zoom) and nothing else changed:
        // show the last render moved into place until the view rests. A
        // pan shows the old picture as sharp as it was; a zoom scales it,
        // blurry, so the main canvas renders the new zoom at once on a
        // thread. One render at a time: one still running for an earlier
        // step of the zoom keeps its turn (waited for above); once the
        // turn is free, the zoom the view is at goes next, without
        // waiting for the wheel to rest (with the turn idle, the wait
        // would only keep the next picture from ever coming); and a
        // render running when the wheel has stopped, for a zoom the view
        // has left, is asked to give up (above), the settled zoom going
        // next.
        let mut zoom_now = false;
        if window.is_none() && !fine_pass {
            if let (Some(old), Some(t), Some(page_rect)) =
                (self.key.as_ref(), self.texture.as_ref(), self.page_rect)
            {
                // A mosaic's primary tile can be smaller than the new backing.
                let moved = old.same_but_view(&key,
                    self.follows_zoom || (self.light_zoom && old.zoom != key.zoom));
                zoom_now = moved && self.zooms_at_once(old, &key);
                // A return through already painted scales used to launch a
                // full CPU job per notch. Exact hits above stay immediate.
                // Keep the normal zoom priority if the wheel stops here.
                #[cfg(not(target_arch = "wasm32"))]
                if self.extreme_underlay && self.underlay_overview
                    && self.zooms_at_once(old, &key) && old.same_but_view(&key, true)
                    && !self.picture_failed && self.composite_pan.is_none()
                    && self.pan_fragments.is_empty() && zoom_target.is_none()
                    && !key.draft && key.preview.is_none() && key.focus.is_none()
                    && self.main_viewport.is_some()
                    && self.levels.iter().any(|level| {
                        between_underlay_scales(old.zoom, key.zoom, level.key.zoom)
                            && level.key.same_but_view(&key, true)
                            && level.other_textures().next().is_none()
                    })
                {
                    let now = ctx.input(|i| i.time);
                    let due = match &self.settle {
                        Some((k, due)) if *k == key => *due,
                        _ => now + SETTLE_SECONDS + ZOOM_SETTLE_MIN,
                    };
                    if now < due {
                        let viewport = self.main_viewport.unwrap_or(screen);
                        if let Some(frame) = self.shown_meanwhile(view, viewport)
                            .filter(|(_, at)| at.contains_rect(viewport))
                        {
                            self.settle = Some((key, due));
                            ctx.request_repaint_after(std::time::Duration::from_secs_f64(due - now));
                            return Some(frame);
                        }
                    }
                }
                // Start refreshing while sharp pixels still cover the canvas.
                let uncovered_pan = old.zoom == key.zoom
                    && key_view.zoom == view.zoom
                    && !self.follows_zoom
                    && self.main_viewport.is_some_and(|viewport| {
                        let ahead = viewport.union(viewport.translate(self.pan_lead * 0.5));
                        !view.rect_to_screen(page_rect).contains_rect(ahead)
                    });
                if moved && !zoom_now && !uncovered_pan && !fixed_prefetch {
                    let now = ctx.input(|i| i.time);
                    let due = match &self.settle {
                        Some((k, due)) if *k == key => *due,
                        _ => {
                            now + if self.light_zoom && old.zoom != key.zoom {
                                LIGHT_SETTLE_SECONDS
                            } else {
                                SETTLE_SECONDS
                            }
                        }
                    };
                    if now < due {
                        self.settle = Some((key, due));
                        ctx.request_repaint_after(std::time::Duration::from_secs_f64(due - now));
                        return Some((t.id(), view.rect_to_screen(page_rect)));
                    }
                }
            }
        }
        // The browser draws on its one thread: never set there; the
        // native queue uses this flag to prioritise the current page.
        #[cfg(target_arch = "wasm32")]
        let _ = zoom_now;
        // A pan rested at the zoom shown: the pixels still in view are
        // kept, moved by whole device pixels, and only the edge the pan
        // uncovered is drawn (#5458).
        #[cfg(not(target_arch = "wasm32"))]
        if window.is_none() && !fine_pass && !zoom_now && !self.defer {
            if let Some(out) = self.pan_from_kept(doc, page, &key, vt, ppp, screen) {
                return Some(out);
            }
        }
        if self.defer {
            ctx.request_repaint();
            let t = self.texture.as_ref()?;
            let page_rect = self.page_rect?;
            return Some((t.id(), view.rect_to_screen(page_rect)));
        }
        self.settle = None;
        self.zoom_step = None;
        if fine_pass {
            key = key.with_draft(false);
        }
        let opts = RenderOptions {
            on_screen: true,
            width: w,
            height: h,
            view: vt,
            preview: preview.map(|(shapes, transform)| Preview {
                shapes: shapes.into_iter().collect(),
                transform,
                // One revision of the drawing: the frames of a drag
                // keep what lies beneath the moved objects (#4482).
                scene: Some(revision),
            }),
            wireframe,
            simulate_overprints,
            complex_effects,
            anti_alias: true,
            draft: key.draft,
            draft_quality: Some(key.quality.draft),
            focus,
            paper: !key.quality.transparent_base,
            smooth_bitmaps: key.quality.smooth_bitmaps,
            ..Default::default()
        };
        let lut = proof.then(|| {
            self.proof
                .get_or_insert_with(|| std::sync::Arc::new(ProofLut::new()))
                .clone()
        });
        let picture_rect = tracedraw_core::geometry::Rect::new(
            -vt.origin_x / vt.zoom,
            (vt.origin_y - h as f64) / vt.zoom,
            (w as f64 - vt.origin_x) / vt.zoom,
            vt.origin_y / vt.zoom,
        );
        let page_rect = window.is_none().then_some(picture_rect);
        // Pixel view keeps individual pixels distinct at every zoom.
        let filter = if window.is_some() {
            TextureOptions::NEAREST
        } else {
            CANVAS_FILTER
        };
        // With a picture to show meanwhile, the page is drawn on a
        // thread of its own, the window answering all along: every
        // change and every step of the Pixels view too, not only a page
        // that drew slowly, which a quick page that a change made slow
        // (and every edit of a page just under that) held the frame for
        // (#3440). A page beside the current one always was: many of
        // them come due in the same moment, once a zoom rests (#903).
        #[cfg(test)]
        if self.always_slow {
            self.last_seconds = 1.0;
        }
        #[cfg(test)]
        let threaded = self.threaded
            || (window.is_none()
                && (self.last_seconds > SLOW_RENDER || self.follows_zoom || zoom_now));
        #[cfg(not(test))]
        let threaded = true;
        // Even a quick page turn or a temporary document can miss the
        // tile cache. The main canvas and both GPU lower layers always
        // submit the first picture through the same worker as later views.
        #[cfg(not(target_arch = "wasm32"))]
        if self.main_viewport.is_some() || self.awaiting_page || (threaded && self.texture.is_some()) {
            if !self.worker_ready(ctx) {
                return fixed_view.and_then(|viewport| fixed_picture(self, viewport, &key))
                    .or_else(|| self.shown_meanwhile(view, screen));
            }
            // The Pixels view's picture shows where its document pixels
            // now are while the next one is drawn.
            let page_rect = Some(picture_rect);
            // Another page's job (or a stale one) is running: the last
            // picture shows meanwhile, and the job holding the turn
            // repaints when it ends. A page beside the current one
            // yields to it.
            let trace_layer = if self.bitmap_detail {
                "bitmap"
            } else if self.extreme_underlay {
                "underlay"
            } else {
                "page"
            };
            let turns = self.turns.unwrap_or_else(program_turns);
            // The bitmap is submitted first. Its matching transparent
            // plane need not wait for I/O. Never overlap document copies,
            // editing previews, oversized views or critical memory pressure.
            let plane = if self.extreme_underlay && !self.follows_zoom
                && self.snapshot.is_some() && self.retention_budget != RetentionBudget::Critical
                && key.preview.is_none() && key.focus.is_none() && !key.draft
                && u64::from(key.size.0) * u64::from(key.size.1) <= 4096 * 2160
            {
                let target = SplitView {
                    page, revision, zoom: key_view.zoom, ppp, origin: key_view.origin, viewport: rect,
                };
                if self.bitmap_detail {
                    Plane::Bitmap(target)
                } else if self.transparent_base {
                    Plane::Marks(target)
                } else {
                    Plane::Single
                }
            } else {
                Plane::Single
            };
            let Some(turn) = turns.request_plane(!self.follows_zoom, zoom_now, plane) else {
                #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
                {
                    self.waiting_for_turn = true;
                }
                if edge_trace_enabled() {
                    log::info!(target: "tracedraw::edge_trace",
                        "render wait ms={} job={} zoom={:.4} current={} zoom_now={zoom_now} layer={trace_layer}",
                        edge_trace_ms(), self.renders + 1, key.zoom, !self.follows_zoom);
                }
                if let Some(wait) = turns.retry_after(!self.follows_zoom) {
                    ctx.request_repaint_after(wait);
                }
                return fixed_view.and_then(|viewport| fixed_picture(self, viewport, &key))
                    .or_else(|| self.shown_meanwhile(view, screen));
            };
            if turn.1 && edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace",
                    "render companion ms={} revision={revision} zoom={} layer={trace_layer}",
                    edge_trace_ms(), key.zoom);
            }
            let (doc, stale) = match self.snapshot.clone() {
                Some(shared) => (shared, None),
                None => self.copy_of(doc, key.revision),
            };
            let drag_backdrop = if self.drag_backdrop_enabled && !self.drag_backdrop_blocked
                && opts.preview.is_some() && opts.focus.is_none() && window.is_none()
            {
                if self.drag_backdrop.as_ref().is_some_and(|cache| !cache.matches(&doc, page, &opts)) {
                    // Do not pay to fill a new cache at every autoscroll step.
                    self.drag_backdrop = None;
                    self.drag_backdrop_blocked = true;
                    None
                } else {
                    Some(self.drag_backdrop.get_or_insert_with(|| {
                        std::sync::Arc::new(tracedraw_render::DragBackdrop::new(doc.clone(), page, &opts))
                    }).clone())
                }
            } else {
                None
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let wake = ctx.clone();
            #[cfg(test)]
            let hold = self.hold.clone();
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            if self.follows_zoom {
                turns.state().neighbour = Some(std::sync::Arc::downgrade(&cancel));
            }
            let gives_up = cancel.clone();
            // Reveal finished rows only when zooming the same drawing. A
            // changed revision must replace the picture in one piece (#3562).
            let zoom_bands = self.key.as_ref().is_some_and(|old| {
                self.zooms_at_once(old, &key) && old.same_but_view(&key, true)
            });
            let settled_scale_pan = zoom_target.is_none() && self.strict_view.is_some_and(|old|
                old.zoom == view.zoom && (old.origin != view.origin || self.strict_pan));
            let auto_preview = cold_viewport.is_none()
                && !self.strict_sharp && self.stroke_preview_allowed && !opts.wireframe
                && self.main_viewport.is_some() && window.is_none()
                && opts.preview.is_none() && opts.focus.is_none() && stroke_preview_enabled()
                && {
                    if !self.stroke_preview_gate.is_some_and(|(rev, p, _)| rev == key.revision && p == page) {
                        let heavy = tracedraw_render::ProgressivePage::qualifies_for_stroke_preview(&doc, page);
                        self.stroke_preview_gate = Some((key.revision, page, heavy));
                    }
                    self.stroke_preview_gate.is_some_and(|(_, _, qualifies)| qualifies)
                };
            let strict_exact = self.strict_sharp && exact_pan_patches_enabled();
            // Land the strict zoom on the same world-tile rasterization as
            // its following pan. Ordinary bands stay an incompatible seed.
            let canonical_zoom = strict_exact && self.key.as_ref().is_some_and(|old|
                old.zoom != key.zoom && old.same_but_view(&key, true));
            let quality_landing = strict_exact && self.key.as_ref().is_some_and(|old|
                !old.draft && !key.draft && old.quality != key.quality
                    && old.same_cache_family(&key, true));
            let progressive_pan = (strict_exact || auto_preview
                || (cold_viewport.is_some() && !self.extreme_underlay))
                && self.main_viewport.is_some()
                && window.is_none() && opts.preview.is_none() && opts.focus.is_none()
                && (cold_viewport.is_some() || quality_landing || self.key.as_ref().is_some_and(|old|
                    old.same_but_view(&key, true)
                    && (canonical_zoom || settled_scale_pan
                        || (old.zoom == key.zoom && !zoom_now && !zoom_bands))));
            let progressive_zoom = zoom_bands && !progressive_pan;
            let priority = self.main_viewport.filter(|_| progressive_pan).map(|v| {
                let placed = place_on_grid(&key_view, picture_rect, (w, h), ppp);
                let x = |p: f32| ((p - placed.min.x) * ppp).clamp(0.0, w as f32);
                let y = |p: f32| ((p - placed.min.y) * ppp).clamp(0.0, h as f32);
                [x(v.left()).floor() as u32, y(v.top()).floor() as u32,
                 x(v.right()).ceil() as u32, y(v.bottom()).ceil() as u32]
            });
            if self.progressive_page.as_ref().is_some_and(|p| !p.matches(&doc, page)) {
                self.progressive_page = None;
            }
            // A direct GPU underlay uses ordinary bands and translated strips.
            // Keep the geometry of the immutable snapshot across all three paths.
            let shared_underlay = self.extreme_underlay && !progressive_pan && !auto_preview
                && window.is_none() && opts.preview.is_none() && opts.focus.is_none();
            #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
            let underlay_seed = self.underlay_seed.clone().filter(|_| shared_underlay && lut.is_none())
                .and_then(|mut seed| {
                    let matches = seed.matches(&key, picture_rect);
                    if edge_trace_enabled() {
                        log::info!(target: "tracedraw::edge_trace",
                            "underlay source revision={} matches={matches}", key.revision);
                    }
                    matches.then_some(seed)
                });
            let prepared = ((shared_underlay || progressive_zoom || progressive_pan || auto_preview)
                && opts.preview.is_none() && opts.focus.is_none())
                .then(|| self.progressive_page.get_or_insert_with(|| {
                    let prepared = if !shared_underlay && (exact_pan_patches_enabled() || auto_preview) {
                        tracedraw_render::ProgressivePage::new_stable_pan_with_geometry(
                            doc.clone(), page, self.stable_pan_geometry.clone(),
                        )
                    } else {
                        tracedraw_render::ProgressivePage::new(doc.clone(), page)
                    };
                    std::sync::Arc::new(prepared)
                }).clone());
            let (bands_tx, bands) = if cold_viewport.is_some() || (!fine_pass && (progressive_zoom || progressive_pan)) {
                let (tx, rx) = std::sync::mpsc::sync_channel(PREVIEW_QUEUE_SLOTS);
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            let trace_id = self.renders + 1;
            let trace_zoom = key.zoom;
            let trace_revision = key.revision;
            let first_row = if let Some([_, top, _, bottom]) = priority {
                top + (bottom - top) / 2
            } else if self.strict_sharp {
                ctx.input(|i| i.pointer.hover_pos())
                    .map(|p| key_view.to_page(p))
                    .map_or(h / 2, |p| (vt.origin_y - p.y * vt.zoom).clamp(0.0, f64::from(h)) as u32)
            } else {
                h / 2
            };
            let reuse = if (auto_preview || (!self.strict_sharp && !self.fixed_pan_sheet)
                || (self.strict_sharp && exact_pan_patches_enabled() && !zoom_now && !progressive_zoom))
                && !self.picture_failed && self.main_viewport.is_some()
                && key.preview.is_none() && key.focus.is_none() && window.is_none()
            {
                self.composite_pan.as_ref().filter(|frame| progressive_pan
                    && frame.key.zoom == key.zoom && frame.key.same_but_view(&key, true))
                    .and_then(|frame| Some((frame.pixels.clone()?, frame.area)))
                    .or_else(|| self.key.as_ref().zip(self.page_rect).and_then(|(old, rect)| {
                        (old.zoom == key.zoom && old.same_but_view(&key, true))
                            .then(|| self.pan_pixels.as_ref().filter(|(_, stable)| *stable == progressive_pan)
                                .map(|(image, _)| (image.clone(), rect)))
                            .flatten()
                    }))
            } else {
                None
            };
            let damage = self.move_damage.take().filter(|_| !progressive_pan);
            let mosaic_move = damage.and_then(|(revision, damage)| {
                (revision == key.revision && !zoom_now).then_some(())?;
                self.mosaic_move_for(&key, &key_view, ppp).map(|frame| (frame, damage))
            });
            let move_reuse = damage.filter(|_| mosaic_move.is_none()).and_then(|(revision, damage)| {
                if revision != key.revision || zoom_now {
                    return None;
                }
                let base = self.move_base_for(&key, &key_view, ppp, picture_rect)?;
                let (_, pixels) = self.move_seed.take()?;
                // The pan seed often owns the same backing. Release our
                // own alias so the worker can update the seed in place.
                if self.pan_pixels.as_ref().is_some_and(|(pan, _)| std::sync::Arc::ptr_eq(pan, &pixels)) {
                    self.pan_pixels = None;
                }
                Some((base, pixels, damage))
            });
            if edge_trace_enabled() && (damage.is_some() || self.move_commit_revision == Some(key.revision)) {
                log::info!(target: "tracedraw::edge_trace",
                    "move plan revision={} damage={} zooming={zoom_now} progressive_pan={progressive_pan} mosaic={} flat={}",
                    key.revision, damage.is_some(), mosaic_move.is_some(), move_reuse.is_some());
            }
            let moving = ctx.input(|i| (i.pointer.any_down() && i.pointer.delta() != egui::Vec2::ZERO)
                || i.smooth_scroll_delta != egui::Vec2::ZERO);
            let approx_area = if auto_preview && progressive_pan && zoom_target.is_none() && moving
                && self.key.as_ref().is_some_and(|old| old.offset != key.offset)
            {
                priority.zip(self.page_rect).and_then(|(visible, old)| stroke_preview_area(&opts, visible, old))
            } else { None };
            // Warming is tied to the immutable page, not to pixels from this job.
            let warm_key = (key.revision, page, opts.view.zoom.to_bits());
            if self.stroke_preview_warm.as_ref().is_some_and(|(old, _)| *old != warm_key || !auto_preview) {
                if let Some((_, token)) = self.stroke_preview_warm.take() {
                    token.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            let warm = prepared.as_ref().filter(|_| auto_preview).map(|p| {
                let (_, token) = self.stroke_preview_warm.get_or_insert_with(|| (warm_key, Default::default()));
                (p.clone(), token.clone())
            });
            let reserve_direction = if fixed_view.is_some() { self.fixed_pan_direction } else { self.pan_lead };
            let pan_plan = priority.filter(|_| strict_exact && move_reuse.is_none()).map(|bounds| {
                pan_parts::Plan::new(self, &key, &opts, bounds)
            });
            let pan_parts = pan_plan.as_ref().map(|plan| plan.pieces.clone());
            let canvas_pixels = u64::from(w) * u64::from(h);
            let keep_band_pixels = self.wants_option_pan_seed(page_rect)
                || self.wants_move_seed(&key, page_rect, canvas_pixels)
                || self.wants_pan_seed(&key, page_rect, canvas_pixels, false);
            if let Err(error) = start_worker("tracedraw-canvas", move || {
                #[cfg(test)]
                let _held = hold.as_ref().map(|m| m.lock());
                let t = web_time::Instant::now();
                if edge_trace_enabled() {
                    log::info!(target: "tracedraw::edge_trace",
                        "render start ms={} job={trace_id} revision={trace_revision} zoom={trace_zoom:.4} area={picture_rect:?} progressive={progressive_zoom} layer={trace_layer}",
                        edge_trace_ms());
                }
                let viewport_ready = |bounds, reused, image| {
                    if gives_up.load(std::sync::atomic::Ordering::Relaxed) { return false; }
                    let sent = tx.send(Some((JobPicture::PanViewport { image, bounds, reused, ppp },
                        t.elapsed().as_secs_f64(), true))).is_ok();
                    if sent {
                        if edge_trace_enabled() {
                            log::info!(target: "tracedraw::edge_trace",
                                "pan viewport computed ms={} job={trace_id} bounds={bounds:?} reused={reused:?}", edge_trace_ms());
                        }
                        wake.request_repaint();
                    }
                    sent
                };
                if progressive_pan && edge_trace_enabled() {
                    log::info!(target: "tracedraw::edge_trace",
                        "exact grid job={trace_id} zoom_landing={canonical_zoom} viewport={priority:?}");
                }
                let reserve_direction = if !canonical_zoom && zoom_target.is_none() {
                    reserve_direction
                } else { egui::Vec2::ZERO };
                if let (Some(area), Some(prepared), Some(tx)) = (approx_area, prepared.as_deref(), bands_tx.as_ref()) {
                    let _ = tracedraw_render::visit_stroke_preview(
                        &doc, page, &opts, area, &gives_up, prepared,
                        |at, p| {
                            if queue_preview(tx, at, try_to_image(&p, lut.as_deref())?, true) {
                                wake.request_repaint();
                            }
                            Some(())
                        },
                    );
                }
                let streamed = pan_plan.is_some();
                let reused = pan_plan.and_then(|plan| plan.paint(
                    &doc, page, &opts, prepared.as_deref(), lut.as_deref(), &gives_up, reserve_direction,
                    canonical_zoom,
                    |at, pixels| {
                        let size = pixels.size;
                        if bands_tx.as_ref().is_some_and(|tx| queue_preview(tx, at, pixels, false)) {
                            if edge_trace_enabled() {
                                log::info!(target: "tracedraw::edge_trace",
                                    "exact patch queued ms={} job={trace_id} pos={at:?} size={size:?}", edge_trace_ms());
                            }
                            wake.request_repaint();
                        }
                    }, &viewport_ready,
                )).or_else(|| reuse.filter(|_| !streamed).and_then(|(pixels, rect)| {
                    let patch = |at, rows: ColorImage| {
                        if let Some(tx) = bands_tx.as_ref().filter(|_| progressive_pan) {
                            let [width, height] = rows.size;
                            if queue_preview(tx, at, rows, false) {
                                if edge_trace_enabled() {
                                    log::info!(target: "tracedraw::edge_trace",
                                        "pan patch ms={} job={trace_id} pos={at:?} size={}x{}",
                                        edge_trace_ms(), width, height);
                                }
                                wake.request_repaint();
                            }
                        }
                    };
                    pan_picture_phased(&doc, page, &opts, &pixels, rect, lut.as_deref(), &gives_up,
                        prepared.as_deref(), PanSchedule { visible: priority, reserve_direction, underlay: shared_underlay },
                        patch, &viewport_ready)
                }));
                let moved = move_reuse.and_then(|(base, mut pixels, damage)| {
                    let mut patch_opts = opts.clone();
                    (patch_opts.width, patch_opts.height) = base.key.size;
                    if base.rect != picture_rect {
                        patch_opts.view.origin_x = -base.rect.x0 * patch_opts.view.zoom;
                        patch_opts.view.origin_y = base.rect.y1 * patch_opts.view.zoom;
                    }
                    let stable = base.stable_pan
                        .then(|| tracedraw_render::ProgressivePage::new_stable_pan(doc.clone(), page));
                    let patches = move_patches(
                        &doc, page, &patch_opts, damage, lut.as_deref(), &gives_up, stable.as_ref(),
                    )?;
                    if !patches.is_empty() {
                        apply_move_patches(std::sync::Arc::make_mut(&mut pixels), &patches)?;
                    }
                    Some(JobPicture::Moved(MovedPicture { base, pixels, patches }))
                }).or_else(|| {
                    let (frame, damage) = mosaic_move?;
                    frame.paint(doc.clone(), page, &opts, damage, lut.as_deref(), &gives_up)
                        .map(JobPicture::MovedParts)
                });
                #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
                let moved = moved.or_else(|| {
                    let seed = underlay_seed?;
                    let patched = seed.patch(&doc, &opts, prepared.as_deref(), &gives_up);
                    if edge_trace_enabled() {
                        log::info!(target: "tracedraw::edge_trace",
                            "underlay patch job={trace_id} revision={trace_revision} reused={}", patched.is_some());
                    }
                    patched.map(JobPicture::Whole)
                });
                let from_move = moved.is_some();
                let from_patches = reused.is_some();
                // When a jump leaves no reusable pixels, the visible
                // rectangle still wins over the reserve around it.
                let reused = reused.or_else(|| {
                    if streamed { return None; }
                    let priority = priority?;
                    fresh_pan_picture(&doc, page, &opts, priority, lut.as_deref(),
                        &gives_up, prepared.as_deref(), reserve_direction, |at, pixels| {
                            if bands_tx.as_ref().is_some_and(|sender| queue_preview(sender, at, pixels, false)) {
                                if edge_trace_enabled() {
                                    log::info!(target: "tracedraw::edge_trace",
                                        "fresh pan patch ms={} job={trace_id} pos={at:?}", edge_trace_ms());
                                }
                                wake.request_repaint();
                            }
                        }, &viewport_ready)
                });
                // Fallback pictures can look right but are not on the
                // stable grid. Never retain their pixels for a stable pan.
                let stable_picture = progressive_pan && reused.is_some();
                // Do not add ordinary raster bands to a partially
                // published stable picture after a tile render failed.
                let image = moved.or_else(|| reused.map(|picture| match picture {
                    PanPicture::Whole(image) => JobPicture::Whole(image),
                    PanPicture::ViewportOnly => JobPicture::PanViewportOnly,
                }).or_else(|| match bands_tx.as_ref().filter(|_| !progressive_pan) {
                    Some(bands_tx) => {
                        let band_wake = wake.clone();
                        let lut = lut.as_deref();
                        let first_sent = std::sync::atomic::AtomicBool::new(false);
                        let assembled = std::sync::Mutex::new(Vec::new());
                        let band = |y0: u32, rows: &tiny_skia::Pixmap| {
                            let trace = edge_trace_enabled();
                            let delivery = trace.then(web_time::Instant::now);
                            let mut sent = 0;
                            visit_display_rows(y0, rows, lut, first_row, &gives_up, |y, part| {
                                if queue_preview(bands_tx, [0, y], part.clone(), false) {
                                    sent += 1;
                                    if trace && !first_sent.swap(true, std::sync::atomic::Ordering::Relaxed) {
                                        log::info!(target: "tracedraw::edge_trace",
                                            "first band ms={} job={trace_id} row={y}", edge_trace_ms());
                                    }
                                    band_wake.request_repaint();
                                }
                                assembled.lock().ok()?.push((y, part));
                                Some(())
                            })?;
                            if let Some(delivery) = delivery {
                                log::info!(target: "tracedraw::edge_trace",
                                    "band delivery job={trace_id} row={y0} display_us={} queued={sent}",
                                    delivery.elapsed().as_micros());
                            }
                            Some(())
                        };
                        match visit_progressive_page(
                            &doc, page, &opts, &gives_up, first_row, &band, prepared.as_deref(), edge_trace_enabled(),
                            |stats| if edge_trace_enabled() {
                                log::info!(target: "tracedraw::edge_trace",
                                    "prepare job={trace_id} geometry_us={} candidates_us={} reused_bounds={}",
                                    stats.geometry.as_micros(), stats.candidates.as_micros(), stats.reused_bounds);
                                let c = stats.stats;
                                log::info!(target: "tracedraw::edge_trace",
                                    "candidates job={trace_id} bands={} entries={} lists_discarded={} shadow_always={} shadow_base_outside={} symbol_always={} symbol_base_outside={}",
                                    c.bands, c.candidate_entries, c.lists_discarded, c.shadow_always,
                                    c.shadow_base_outside, c.symbol_always, c.symbol_base_outside);
                            },
                        )? {
                            tracedraw_render::ProgressivePaint::Whole(pm) => try_to_image(&pm, lut).map(JobPicture::Whole),
                            tracedraw_render::ProgressivePaint::Bands => {
                                let mut picture = BandedPicture::new(
                                    [w as usize, h as usize], assembled.into_inner().ok()?,
                                )?;
                                if keep_band_pixels && !gives_up.load(std::sync::atomic::Ordering::Relaxed) {
                                    picture.cpu = picture.assemble();
                                }
                                Some(JobPicture::Banded(picture))
                            }
                        }
                    }
                    None => match drag_backdrop {
                        Some(cache) => cache.render(&opts, &gives_up),
                        None if shared_underlay => prepared.as_deref()?.render_underlay(&opts, &gives_up),
                        None => render_page_cancellable(&doc, page, &opts, &gives_up),
                    }.and_then(|pm| try_to_image(&pm, lut.as_deref())).map(JobPicture::Whole),
                }));
                if edge_trace_enabled() {
                    log::info!(target: "tracedraw::edge_trace",
                        "render end ms={} job={trace_id} revision={trace_revision} ready={} pan_patches={from_patches} move_patches={from_move} layer={trace_layer}", edge_trace_ms(), image.is_some());
                }
                // Keep the completion notification, but release stale pixels
                // here instead of retaining them until the next UI poll.
                let image = image.filter(|_| !gives_up.load(std::sync::atomic::Ordering::Relaxed));
                let complete = image.is_some();
                // The UI can commit a transform immediately after receiving
                // pixels. Release the worker's document before publishing.
                drop(doc);
                let _ = tx.send(image.map(|i| (i, t.elapsed().as_secs_f64(), stable_picture)));
                drop(stale);
                drop(turn);
                wake.request_repaint();
                if let Some((p, token)) = warm.filter(|_| complete) {
                    p.warm_stroke_preview(opts.view.zoom, &token);
                }
            }) {
                self.worker_failed(ctx, error);
                return fixed_view.and_then(|viewport| fixed_picture(self, viewport, &key))
                    .or_else(|| self.shown_meanwhile(view, screen));
            }
            self.worker_retry_until = None;
            self.renders += 1;
            self.job = Some(Job {
                pan_parts,
                key: key.clone(),
                page_rect,
                rx,
                cancel,
                bands,
                incoming: None,
                arrived: Vec::new(),
                approximate: None,
                pan_viewport_ready: None,
                size: (w, h),
                filter,
                fine: fine_pass,
            });
            return fixed_view.and_then(|viewport| fixed_picture(self, viewport, &key))
                .or_else(|| self.shown_meanwhile(view, screen));
        }
        let t = web_time::Instant::now();
        self.renders += 1;
        let Some(image) = render_page(doc, page, &opts)
            .and_then(|pixmap| try_to_image(&pixmap, lut.as_deref()))
        else {
            self.failed_key = Some(key);
            #[cfg(not(target_arch = "wasm32"))]
            return self.shown_meanwhile(view, screen);
            #[cfg(target_arch = "wasm32")]
            return None;
        };
        self.last_seconds = t.elapsed().as_secs_f64();
        self.take_picture(ctx, image, filter, key, page_rect);
        self.shown_fine = fine_pass;
        self.texture.as_ref().map(|t| (t.id(), screen))
    }

    /// The whole page drawn small, for the parts of the canvas the page's
    /// picture does not reach while the view moves (#2048). The picture
    /// covers the canvas only, the part of the page on screen when it was
    /// rendered: zoomed out, or panned, it is shown scaled or shifted into
    /// place until the new one is ready, and the rest of the page showed
    /// as blank paper meanwhile, a white flash on a dark design at every
    /// zoom step. The backdrop is `area` (page mm: the page and what is drawn
    /// beside it, see `App::backdrop_area`) fitted into
    /// the canvas `rect`, at most [`BACKDROP_MAX`] pixels a side: one more
    /// texture no larger than the picture's own, whatever the zoom.
    ///
    /// It is drawn on one thread of its own (not in bands on every core
    /// as a picture somebody waits for is), once per change of the
    /// drawing, after the picture has been the one asked for during
    /// [`BACKDROP_REST`] seconds (so never while the drawing changes or
    /// the view moves) and once the pointer is still with no button or
    /// key held: the drawing is copied for the thread in that frame,
    /// which on a large drawing takes a frame's time nobody then sees.
    /// It takes no render turn: a zoom that starts meanwhile renders at
    /// once all the same. Returns the backdrop of
    /// the drawing as it is now and where it shows on screen, or `None`
    /// while there is none (a backdrop of an earlier state is never
    /// shown: it would bring back what was deleted).
    ///
    /// Call it after [`Raster::texture`], every frame.
    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    pub fn backdrop(
        &mut self,
        ctx: &Context,
        doc: &Document,
        page: PageId,
        area: tracedraw_core::geometry::Rect,
        view: &View,
        rect: Rect,
        revision: u64,
        wireframe: bool,
        simulate_overprints: bool,
        complex_effects: bool,
        proof: bool,
    ) -> Option<(TextureId, Rect)> {
        let quality = ViewQuality::current(true, wireframe, self.transparent_base);
        if self.backdrop_job.as_ref().is_some_and(|job| job.key.quality != quality) {
            self.backdrop_job = None;
        }
        // The one on its thread: taken when ready.
        if let Some(job) = &self.backdrop_job {
            match job.rx.try_recv() {
                Ok(image) => {
                    let job = self.backdrop_job.take()?;
                    if let Some(image) = image {
                        let texture = match self.backdrop.take() {
                            Some(mut b) => {
                                b.texture.set(image, TextureOptions::LINEAR);
                                b.texture
                            }
                            None => {
                                ctx.load_texture("page backdrop", image, TextureOptions::LINEAR)
                            }
                        };
                        self.backdrop = Some(Backdrop {
                            texture,
                            key: job.key.clone(),
                            page_rect: job.page_rect,
                        });
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.backdrop_job = None,
            }
        }
        let ppp = ctx.pixels_per_point();
        let (aw, ah) = (area.width(), area.height());
        if !(aw.is_finite() && ah.is_finite() && aw > 0.0 && ah > 0.0) {
            return None;
        }
        // The page fitted into the canvas, as Zoom To Page shows it.
        let scale = ((rect.width() * ppp) as f64 / aw)
            .min((rect.height() * ppp) as f64 / ah)
            .min(BACKDROP_MAX / aw.max(ah));
        if !(scale.is_finite() && scale > 0.0) {
            return None;
        }
        let w = (aw * scale).ceil().max(1.0) as u32;
        let h = (ah * scale).ceil().max(1.0) as u32;
        let q = |v: f64| (v * 1000.0).round() as i64;
        let key = BackKey {
            revision,
            page,
            area: [q(area.x0), q(area.y0), q(area.x1), q(area.y1)],
            size: (w, h),
            wireframe,
            simulate_overprints,
            complex_effects,
            proof,
            quality,
        };
        let now = ctx.input(|i| i.time);
        // Background tile uploads may continue after the visible view settles.
        // Count stable camera time independently of the upload queue.
        let resident_since = if self.strict_sharp {
            let since = self.backdrop_view.filter(|(rev, p, z, at, _)| {
                *rev == revision && *p == page && *z == view.zoom && *at == view.origin
            }).map_or(now, |v| v.4);
            self.backdrop_view = Some((revision, page, view.zoom, view.origin, since));
            Some(since)
        } else {
            self.backdrop_view = None;
            None
        };
        let have = self.backdrop.as_ref().is_some_and(|b| b.key == key);
        if !have && self.backdrop_job.is_none() && self.worker_ready(ctx) {
            let now = ctx.input(|i| i.time);
            // Not in a frame the hand is moving in: the copy of the
            // drawing made below may take that frame's time. (The
            // pointer's speed reads still for the first frames of a
            // move, so a move in this very frame counts too.)
            let idle = ctx.input(|i| {
                (i.pointer.hover_pos().is_none() || (i.pointer.is_still()
                    && i.pointer.time_since_last_movement() > 0.0))
                    && !i.pointer.any_down()
                    && i.keys_down.is_empty()
            });
            match resident_since.or(self.rested) {
                Some(since) if now - since >= BACKDROP_REST && !idle => {
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(BACKDROP_IDLE));
                }
                Some(since) if now - since >= BACKDROP_REST => {
                    let opts = RenderOptions {
                        on_screen: true,
                        width: w,
                        height: h,
                        view: ViewTransform {
                            zoom: scale,
                            origin_x: -area.x0 * scale,
                            origin_y: area.y1 * scale,
                            stretch_y: 1.0,
                        },
                        preview: None,
                        wireframe,
                        simulate_overprints,
                        complex_effects,
                        anti_alias: true,
                        draft: true,
                        draft_quality: Some(key.quality.draft),
                        focus: None,
                        paper: !key.quality.transparent_base,
                        smooth_bitmaps: key.quality.smooth_bitmaps,
                        ..Default::default()
                    };
                    let page_rect = tracedraw_core::geometry::Rect::new(
                        area.x0,
                        area.y1 - h as f64 / scale,
                        area.x0 + w as f64 / scale,
                        area.y1,
                    );
                    let lut = proof.then(|| {
                        self.proof
                            .get_or_insert_with(|| std::sync::Arc::new(ProofLut::new()))
                            .clone()
                    });
                    // The drawing shared by the caller, or the copy a
                    // zoom's renders share: made here, at rest, it is
                    // there for the first step of the next zoom.
                    let (doc, stale) = match self.snapshot.clone() {
                        Some(shared) => (shared, None),
                        None => self.copy_of(doc, revision),
                    };
                    let (tx, rx) = std::sync::mpsc::channel();
                    let wake = ctx.clone();
                    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let gives_up = cancel.clone();
                    if let Err(error) = start_worker("tracedraw-backdrop", move || {
                        let image =
                            render_page_on_one_thread_cancellable(&doc, page, &opts, &gives_up)
                                .and_then(|pm| try_to_image(&pm, lut.as_deref()));
                        let _ = tx.send(image);
                        drop(doc);
                        drop(stale);
                        wake.request_repaint();
                    }) {
                        self.worker_failed(ctx, error);
                        return None;
                    }
                    self.worker_retry_until = None;
                    self.backdrops += 1;
                    self.backdrop_job = Some(BackJob {
                        key,
                        page_rect,
                        rx,
                        cancel,
                    });
                    return None;
                }
                Some(since) => {
                    let wait = (BACKDROP_REST - (now - since)).max(0.0);
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
                }
                None => {}
            }
        }
        let b = self.backdrop.as_ref().filter(|b| b.key == key)?;
        Some((b.texture.id(), view.rect_to_screen(b.page_rect)))
    }

    /// True once the backdrop of the drawing at `revision` is there.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub fn has_backdrop(&self, revision: u64) -> bool {
        self.backdrop
            .as_ref()
            .is_some_and(|b| b.key.revision == revision)
    }

    /// True while a backdrop is being drawn on its thread, for tests.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub fn backdrop_drawing(&self) -> bool {
        self.backdrop_job.is_some()
    }

    /// The backdrop's texture, for tests.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub fn backdrop_texture(&self) -> Option<TextureId> {
        self.backdrop.as_ref().map(|b| b.texture.id())
    }

    /// The drawing at `revision` for a render on a thread: the copy kept
    /// from the last render on a thread when it is of the same revision,
    /// or a new copy, kept for the next renders of the same drawing (the
    /// steps of a zoom, every picture of a drag). Also the copy no longer
    /// kept, for the render's thread to free (freeing a large drawing
    /// takes time the window's thread does not have). A drag on a large
    /// drawing copied all of it again for every picture of the drag, on
    /// the window's thread, so the object stalled before it followed the
    /// pointer (#2522).
    #[cfg(not(target_arch = "wasm32"))]
    fn copy_of(
        &mut self,
        doc: &Document,
        revision: u64,
    ) -> (std::sync::Arc<Document>, Option<std::sync::Arc<Document>>) {
        match &self.kept {
            Some((r, d)) if *r == revision => (d.clone(), None),
            _ => {
                let d = std::sync::Arc::new(doc.clone());
                let keep = Some((revision, d.clone()));
                let stale = std::mem::replace(&mut self.kept, keep);
                (d, stale.map(|(_, d)| d))
            }
        }
    }

    /// The copy of the drawing kept for renders on a thread, with its
    /// revision, for other pictures of the same drawing to share.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn kept_copy(&self) -> Option<(u64, std::sync::Arc<Document>)> {
        self.kept.clone()
    }

    /// True when the view asked for (`new`) differs from the picture's
    /// (`old`) by its zoom and the picture is the main canvas's: rendered
    /// at once on a thread instead of shown scaled until the view rests.
    /// The pages beside the current one in the Multipage View keep waiting
    /// (many come due at once, #903), as does every zoom with Light zoom
    /// on, and the browser has no threads.
    fn zooms_at_once(&self, old: &Key, new: &Key) -> bool {
        cfg!(not(target_arch = "wasm32"))
            && !self.follows_zoom
            && !self.light_zoom
            && old.zoom != new.zoom
    }

    /// The bands of the picture being drawn on its thread that are done,
    /// on a see-through texture, and where it shows on screen: drawn
    /// over the last picture (shown scaled or moved into place
    /// meanwhile), so the window sharpens a band at a time instead of
    /// all at once at the end (#2389). `None` while no band has come, or
    /// for a render that gave up. With it, the parts of the screen the
    /// bands cover: the last picture must not show under them, or a
    /// see-through object there is drawn twice, darker, until the whole
    /// picture comes (#3639).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn incoming(&self, view: &View, ppp: f32) -> Option<(TextureId, Rect, Vec<Rect>)> {
        let job = self.job.as_ref()?;
        let requested = self.requested_picture.as_ref()?;
        if job.cancel.load(std::sync::atomic::Ordering::Relaxed)
            || job.key.zoom != view.zoom || !job.key.same_but_view(requested, true)
        {
            return None;
        }
        let tex = job.incoming.as_ref()?.id();
        let at = exact_placement(&job.key, self.requested_picture.as_ref()?, job.page_rect?, view, ppp)?;
        let (w,h) = job.size;
        let rows = job.arrived.iter().filter_map(|&[x,y,r,b]|
            (x == 0 && r == w).then_some((y,b))).collect::<Vec<_>>();
        let mut covered = band_rects(at, h, &rows);
        covered.extend(job.arrived.iter().filter(|&&[x, _, r, _]| x != 0 || r != w)
            .chain(job.approximate.iter().filter(|_| self.stroke_preview_allowed && !self.strict_sharp)).map(|&[x,y,r,b]| {
            let point = |x: u32, y: u32| egui::pos2(
                at.left() + at.width() * x as f32 / w as f32,
                at.top() + at.height() * y as f32 / h as f32,
            );
            Rect::from_min_max(point(x,y), point(r,b))
        }));
        Some((tex, at, covered))
    }

    /// Draw only populated areas of older zoom textures, below the exact
    /// regions and above the last complete frame.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn zoom_band_fallbacks(&self, view: View) -> impl Iterator<Item = (TextureId, Rect, Rect)> + '_ {
        let compatible = |key: &Key| {
            self.strict_sharp && !self.strict_pan && key.preview.is_none()
                && self.requested_picture.as_ref().is_some_and(|wanted| key.same_but_view(wanted, true))
        };
        let active = self.job.as_ref().filter(|job| job.key.zoom != view.zoom && compatible(&job.key))
            .and_then(|job| Some((job.incoming.as_ref()?.id(), job.page_rect?, job.size, job.arrived.as_slice())));
        let retained = self.zoom_bands.as_ref().filter(|bands| compatible(&bands.key))
            .map(|bands| (bands.texture.id(), bands.area, bands.key.size, bands.arrived.as_slice()));
        let partials = self.job.iter().filter_map(|job| job.pan_parts.as_ref()).flatten()
            .chain(self.pan_fragments.iter())
            .filter(move |part| part.key.zoom != view.zoom && compatible(&part.key))
            .map(move |part| {
                let at = view.rect_to_screen(part.area);
                (part.texture.id(), at, at)
            });
        active.into_iter().chain(retained).flat_map(move |(texture, area, (w, h), arrived)| {
            let at = view.rect_to_screen(area);
            let point = move |x, y| egui::pos2(
                at.left() + at.width() * x as f32 / w as f32,
                at.top() + at.height() * y as f32 / h as f32,
            );
            arrived.iter().rev().take(ZOOM_BAND_LIMIT).map(move |&[x, y, r, b]| {
                (texture, at, Rect::from_min_max(point(x, y), point(r, b)))
            })
        }).chain(partials)
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn strict_regions(&self, view: &View, ppp: f32, wanted: Rect) -> Vec<(TextureId, Rect)> {
        let Some(key) = self.requested_picture.as_ref() else { return Vec::new() };
        self.exact_regions(key, view, ppp, wanted, None)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn exact_regions(&self, key: &Key, view: &View, ppp: f32, wanted: Rect,
        mut fallback: Option<&mut Vec<(TextureId, Rect)>>) -> Vec<(TextureId, Rect)> {
        let locate = |old: &Key, page, texture: &TextureHandle| {
            let at = exact_placement(old, key, page, view, ppp)?;
            at.intersect(wanted).is_positive().then_some((texture.id(), at))
        };
        let mut regions = Vec::new();
        if let Some(frame) = &self.composite_pan {
            regions.extend(frame.pieces.iter().filter_map(|piece| locate(&piece.key, piece.area, &piece.texture)));
            if regions_cover(wanted, &regions) {
                return regions;
            }
        }
        // Ordinary full-surface rendering can use a different paint boundary.
        // A whole texture is self-consistent. Partial areas may join an exact
        // mosaic only when painted by the same world-tile renderer.
        let mut partial = |region, stable, exact: &mut Vec<_>| {
            if stable {
                exact.push(region);
            } else if let Some(fallback) = fallback.as_deref_mut() {
                fallback.push(region);
            }
        };
        if !self.picture_failed {
            if let (Some(old), Some(page), Some(texture)) = (&self.key, self.page_rect, &self.texture) {
                if let Some(current) = locate(old, page, texture) {
                    if current.1.contains_rect(wanted) {
                        return vec![current];
                    }
                    partial(current, self.pan_pixels.as_ref().is_some_and(|(_, stable)| *stable), &mut regions);
                }
            }
        }
        for level in self.pan_regions.iter().rev().chain(self.levels.iter().rev()) {
            if let Some(region) = locate(&level.key, level.page_rect, &level.texture) {
                if region.1.contains_rect(wanted) {
                    return vec![region];
                }
                partial(region, level.stable_grid, &mut regions);
            }
            regions.extend(level.other_textures().filter_map(|(key, area, texture)| locate(key, area, texture)));
        }
        regions.extend(self.pan_fragments.iter().filter_map(|p| locate(&p.key, p.area, &p.texture)));
        regions
    }

    /// Keep the previous picture while a new page picture renders during
    /// typing. When available, the text overlay covers the old letters.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn text_edit_backdrop(&self, view: &View) -> Option<(TextureId, Rect)> {
        let old = self.key.as_ref()?;
        let wanted = self.requested_picture.as_ref()?;
        if self.picture_failed || old.revision == wanted.revision {
            return None;
        }
        let mut compatible = wanted.clone();
        compatible.revision = old.revision;
        if !old.same_but_view(&compatible, true) {
            return None;
        }
        Some((self.texture.as_ref()?.id(), view.rect_to_screen(self.page_rect?)))
    }

    /// After strict_frame, a complete new picture has already replaced sharp_frame.
    /// While waiting, only hold a single coherent scale covering the whole viewport.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn pending_zoom_frame(&self, view: &View, ppp: f32, wanted: Rect) -> Option<Vec<(TextureId, Rect)>> {
        let frame = self.sharp_frame.as_ref()?;
        let key = self.requested_picture.as_ref()?;
        let job = self.job.as_ref()?;
        if self.strict_pan || self.live_region.is_some() || self.picture_failed
            || key.preview.is_some() || key.focus.is_some() || self.move_frame.is_some()
            || frame.view.zoom == view.zoom || frame.view.zoom == key.zoom
            || frame.ppp != ppp || frame.viewport != wanted || !frame.key.same_but_view(key, true)
            || job.key.zoom != key.zoom || !job.key.same_but_view(key, true)
            || job.pan_viewport_ready.is_some() || job.cancel.load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        let projected: Vec<_> = frame.projected(*view, wanted).collect();
        regions_cover(wanted, &projected).then_some(projected)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn zoom_out_exposes_paper(&self, view: &View) -> bool {
        !self.strict_pan && self.sharp_frame.as_ref().is_some_and(|old| view.zoom < old.view.zoom)
    }

    /// Exact regions and compatible cached pictures behind them. The compositor
    /// normally prefers exact regions and finished bands over the fallback.
    #[cfg(not(target_arch = "wasm32"))]
    fn closer_zoom_picture(&self, key: &Key, view: &View, wanted: Rect) -> Option<(TextureId, Rect)> {
        if self.strict_pan || self.levels.is_empty() || view.zoom <= 0.0 {
            return None;
        }
        let distance = |zoom: f32| zoom_distance(zoom, view.zoom);
        // Incompatible or partial frames must not veto a covering texture.
        let mut best_zoom = self.sharp_frame.as_ref()
            .filter(|f| f.key.same_but_view(key, true) && f.ppp == key.ppp)
            .map_or(0.0, |f| f.view.zoom);
        if let Some(current) = self.key.as_ref().filter(|k| !self.picture_failed
            && k.same_but_view(key, true)
            && self.page_rect.is_some_and(|area| view.rect_to_screen(area).contains_rect(wanted)))
        {
            if better_zoom(current.zoom, best_zoom, view.zoom) {
                best_zoom = current.zoom;
            }
        }
        let best = distance(best_zoom);
        if best <= 1.0 {
            return None;
        }
        let mut picture = None;
        for level in self.levels.iter().rev() {
            if !better_zoom(level.key.zoom, best_zoom, view.zoom) || !level.key.same_but_view(key, true)
                || !level.pieces.is_empty() || !level.display_pieces.is_empty()
            {
                continue;
            }
            let at = view.rect_to_screen(level.page_rect);
            if at.contains_rect(wanted) {
                best_zoom = level.key.zoom;
                picture = Some((level.texture.id(), at));
            }
        }
        picture
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn strict_frame(&mut self, view: &View, ppp: f32, wanted: Rect) -> (Vec<(TextureId, Rect)>, Vec<(TextureId, Rect)>) {
        let Some(key) = self.requested_picture.as_ref() else { return (Vec::new(), Vec::new()) };
        let mut ordinary = Vec::new();
        let mut regions = self.exact_regions(key, view, ppp, wanted, Some(&mut ordinary));
        if let Some(parts) = self.job.as_ref().filter(|job| !job.cancel.load(std::sync::atomic::Ordering::Relaxed))
            .and_then(Job::uploaded_parts) {
            regions.extend(parts.iter().filter_map(|piece| {
                let at = exact_placement(&piece.key, key, piece.area, view, ppp)?;
                at.intersect(wanted).is_positive().then_some((piece.texture.id(), at))
            }));
        }
        let live_move = key.preview.is_some();
        if self.zoom_bands.as_ref().is_some_and(|bands| !bands.key.same_but_view(key, true)) {
            self.zoom_bands = None;
        }
        if let Some(previous) = self.strict_view.replace(*view) {
            if previous.zoom != view.zoom {
                self.strict_pan = false;
                self.edge_trace.strict_open = None;
            } else if previous.origin != view.origin {
                if !self.strict_pan {
                    self.edge_trace.strict_open = None;
                }
                self.strict_pan = true;
            }
        }
        // Keep the committed frame separately, so returning to zero drag
        // distance can show it again without waiting for another render.
        if live_move && self.move_frame.is_none() {
            self.move_frame = self.sharp_frame.as_ref()
                .filter(|frame| frame.key.revision == key.revision).cloned();
        }
        // A worker can finish while the pointer is already farther along.
        // Show that complete position with the outline at the current pointer.
        if live_move && !self.picture_failed {
            if let (Some(old), Some(area), Some(texture)) = (&self.key, self.page_rect, &self.texture) {
                if old.preview.as_ref().zip(key.preview.as_ref()).is_some_and(|(a, b)| a.0 == b.0)
                    && self.move_frame.as_ref().is_none_or(|frame| frame.key != *old)
                {
                    let mut compatible = old.clone();
                    compatible.preview.clone_from(&key.preview);
                    if let Some(at) = sharp_region(&compatible, key, area, view, ppp, wanted) {
                        self.move_frame = Some(SharpFrame {
                            key: old.clone(), viewport: wanted, ppp, view: *view,
                            textures: vec![(texture.clone(), at)],
                        });
                    }
                }
            }
        }
        if !live_move && self.sharp_frame.as_ref().is_some_and(|f|
            !f.key.same_but_view(key, true))
        {
            self.sharp_frame = None;
        }
        let complete = !regions.is_empty()
            && crate::canvas::outside(wanted, &regions.iter().map(|&(_, at)| at).collect::<Vec<_>>()).is_empty();
        if complete {
            self.released_drag = None;
            self.focus_cover = None;
            self.zoom_bands = None;
            if edge_trace_enabled() && self.move_commit_revision == Some(key.revision) {
                log::info!(target: "tracedraw::edge_trace",
                    "move exact frame submitted ms={} revision={}", edge_trace_ms(), key.revision);
            }
            self.move_commit_revision = None;
            self.history_handoff = None;
            self.move_damage = None;
            let textures = regions.iter().filter_map(|&(id, at)| {
                self.composite_pan.iter().flat_map(|r| r.pieces.iter().map(|p| &p.texture))
                    .chain(self.pan_fragments.iter().map(|p| &p.texture))
                    .chain(self.job.iter().filter_map(|job| job.pan_parts.as_ref()).flatten().map(|p| &p.texture))
                    .chain(self.texture.iter()).chain(self.pan_regions.iter().map(|r| &r.texture))
                    .chain(self.levels.iter().map(|r| &r.texture))
                    .chain(self.levels.iter().flat_map(|r| r.other_textures().map(|(_, _, t)| t)))
                    .find(|t| t.id() == id).map(|t| (t.clone(), at))
            }).collect();
            let frame = SharpFrame {
                key: key.clone(), viewport: wanted, ppp, view: *view, textures,
            };
            if live_move {
                self.move_frame = Some(frame);
            } else {
                self.move_frame = None;
                self.sharp_frame = Some(frame);
            }
        } else if let Some(frame) = &self.move_frame {
            if frame.key.page == key.page && frame.key.pixels == key.pixels
                && ((live_move && frame.key.revision == key.revision)
                    || self.move_commit_revision == Some(key.revision)
                    || self.history_handoff == Some(key.revision))
                && frame.key.wireframe == key.wireframe
                && frame.key.simulate_overprints == key.simulate_overprints
                && frame.key.complex_effects == key.complex_effects && frame.key.proof == key.proof
                && frame.key.quality == key.quality
                && frame.key.focus == key.focus
            {
                // The camera may move between release and completion.
                // A reprojection never counts as exact coverage.
                let fallback = if frame.viewport == wanted && frame.ppp == ppp
                    && frame.view.zoom == view.zoom && frame.view.origin == view.origin
                {
                    frame.textures.iter().map(|(t, at)| (t.id(), *at)).collect()
                } else {
                    frame.projected(*view, wanted).collect()
                };
                return (if live_move { Vec::new() } else { regions }, fallback);
            }
            self.move_frame = None;
        }
        if !complete && !live_move {
            // Once a same-scale pan starts, keep matching pixels available
            // without projecting old zoom levels into newly exposed strips.
            // Keep exact pieces first. A closer whole view can fill all residual
            // gaps without joining scaled pictures at a different pixel phase.
            if let Some(near) = self.closer_zoom_picture(key, view, wanted) {
                ordinary.push(near);
                return (regions, ordinary);
            }
            let usable_scale = |zoom: f32| !self.strict_pan || zoom == view.zoom;
            if let Some(frame) = self.sharp_frame.as_ref().filter(|f| usable_scale(f.view.zoom)) {
                ordinary.extend(frame.projected(*view, wanted));
            }
            // A zoom-out can reveal pixels outside the last picture. Use
            // older, wider pictures of this drawing in the remaining gaps.
            // These never count as exact coverage or trigger texture uploads.
            let mut append = |old: &Key, area, texture: &TextureHandle| {
                if usable_scale(old.zoom) && old.same_but_view(key, true) {
                    let at = Self::align_piece(old, view.rect_to_screen(area), view, ppp);
                    if at.intersect(wanted).is_positive() && !ordinary.contains(&(texture.id(), at)) {
                        ordinary.push((texture.id(), at));
                    }
                }
            };
            if !self.picture_failed {
                if let (Some(old), Some(area), Some(texture)) =
                    (&self.key, self.page_rect, &self.texture)
                {
                    append(old, area, texture);
                }
            }
            for level in self.levels.iter().rev() {
                append(&level.key, level.page_rect, &level.texture);
                for (key, area, texture) in level.other_textures() {
                    append(key, area, texture);
                }
            }
        }
        if !complete && !live_move {
            if let Some(c) = &self.focus_cover {
                if c.revision == key.revision && c.key.page == key.page && key.focus.is_none()
                    && c.key.zoom == key.zoom && c.key.ppp == key.ppp
                    && c.key.proof == key.proof && c.key.wireframe == key.wireframe
                    && c.key.complex_effects == key.complex_effects
                    && c.key.simulate_overprints == key.simulate_overprints
                {
                    ordinary.push((c.texture.id(), Self::align_piece(&c.key, view.rect_to_screen(c.area), view, ppp)));
                }
            }
        }
        // A pan immediately after a zoom can have no matching-scale
        // texture yet. Project the last complete compatible frame into
        // holes only. Never record this projection as exact coverage.
        if !complete && !live_move && self.strict_pan && self.main_viewport.is_some()
            && key.focus.is_none() && self.live_region.is_none()
        {
            if let Some(frame) = self.sharp_frame.as_ref().filter(|frame|
                frame.view.zoom != view.zoom && frame.ppp == ppp && frame.key.same_but_view(key, true))
            {
                ordinary.extend(frame.projected(*view, wanted));
            }
        }
        if complete { ordinary.clear(); }
        (regions, ordinary)
    }

    /// A fast release or outline-only move may never show a drag texture.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn retain_before_move_commit(&mut self, revision: u64) {
        if !self.move_frame.as_ref().is_some_and(|frame| frame.key.revision == revision) {
            // A second release can arrive before the first has an exact
            // frame. Keep the visible fallback until a newer one exists.
            if let Some(frame) = self.sharp_frame.as_ref().filter(|frame| frame.key.revision == revision) {
                self.move_frame = Some(frame.clone());
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn retain_across_history(&mut self, before: u64, after: u64) {
        self.retain_before_move_commit(before);
        self.history_handoff = self.move_frame.as_ref().map(|_| after);
        self.move_commit_revision = None;
        self.move_damage = None;
        if let Some(job) = self.job.as_ref().filter(|job| job.key.revision != after) {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn has_move_seed(&self, page: PageId, revision: u64) -> bool {
        // A committed pan may keep only disjoint pieces. The command
        // must still capture the old document for mosaic_move_for.
        let matches = |key: &Key| key.page == page && key.revision == revision;
        self.move_seed.as_ref().is_some_and(|(key, _)| matches(key))
            || (self.strict_sharp && !self.picture_failed && move_damage_enabled()
                && self.composite_pan.as_ref().is_some_and(|frame| {
                    matches(&frame.key) && !frame.pieces.is_empty()
                        && self.wants_move_seed(&frame.key, Some(frame.area),
                            u64::from(frame.key.size.0) * u64::from(frame.key.size.1))
                }))
    }

    /// The last picture, where its part of the page now is on screen
    /// (while a new one is drawn on its thread).
    #[cfg(not(target_arch = "wasm32"))]
    fn shown_meanwhile(&self, view: &View, screen: Rect) -> Option<(TextureId, Rect)> {
        let t = self.texture.as_ref()?;
        // A kept picture of a zoom nearer the view's, covering what the
        // window shows, is sharper than the last one scaled (#3894).
        if let (Some(cur), Some(cur_rect)) = (self.key.as_ref(), self.page_rect) {
            if !self.levels.is_empty() && !self.follows_zoom {
                let a = view.to_page(screen.left_top());
                let b = view.to_page(screen.right_bottom());
                let visible = tracedraw_core::geometry::Rect::new(
                    a.x.min(b.x),
                    a.y.min(b.y),
                    a.x.max(b.x),
                    a.y.max(b.y),
                );
                let target = self.requested_picture.as_ref().unwrap_or(cur);
                let pictures = std::iter::once((cur.zoom, cur_rect)).chain(
                    self.levels.iter().map(|level| {
                        // Preserve indices, but never show a different revision,
                        // proof mode or a fragment as a complete picture.
                        let usable = level.key.same_but_view(target, true)
                            && level.other_textures().next().is_none();
                        (if usable { level.key.zoom } else { 0.0 }, level.page_rect)
                    }),
                );
                if let Some(i) = nearest_level(pictures, view.zoom, visible).filter(|i| *i > 0) {
                    let l = self.levels.get(i - 1)?;
                    return Some((l.texture.id(), view.rect_to_screen(l.page_rect)));
                }
            }
        }
        Some((
            t.id(),
            match (self.key.as_ref(), self.page_rect) {
                (Some(cur), Some(r)) => Self::align_piece(cur, view.rect_to_screen(r), view, cur.ppp),
                (None, Some(r)) => view.rect_to_screen(r),
                (_, None) => screen,
            },
        ))
    }

    /// Draw a same-scale cached picture one texel per device pixel.
    /// A fractional pan otherwise interpolates neighbouring texels.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn align_pan_picture(&self, tex: TextureId, at: Rect, view: &View, ppp: f32) -> Rect {
        let key = if self.texture.as_ref().is_some_and(|t| t.id() == tex) {
            self.key.as_ref()
        } else {
            self.levels.iter().find(|level| level.texture.id() == tex).map(|level| &level.key)
        };
        let Some(key) = key else {
            return at;
        };
        Self::align_piece(key, at, view, ppp)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn restore_pan_texture(&mut self) {
        if let (Some(texture), Some((_, image))) = (&mut self.texture, &self.option_pan_pixels) {
            if self.pan_texture.matches(texture.id()) {
                texture.set(image.clone(), CANVAS_FILTER);
            }
        }
        self.pan_texture = Default::default();
    }

    pub(crate) fn picture_uv(&self, id: TextureId) -> Rect {
        #[cfg(not(target_arch = "wasm32"))]
        if self.pan_texture.matches(id) {
            return self.pan_texture.uv();
        }
        let _ = id;
        Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn align_piece(key: &Key, at: Rect, view: &View, ppp: f32) -> Rect {
        let size = key.size;
        if key.zoom == view.zoom && key.pixels.is_none()
            && (at.width() * ppp - size.0 as f32).abs() < 0.01
            && (at.height() * ppp - size.1 as f32).abs() < 0.01
        {
            snap_picture(at, size, ppp)
        } else {
            at
        }
    }

    /// An ordinary canvas fallback can be a frame assembled from resident
    /// textures. Paint its other pieces before filling holes from its primary.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn paint_other_pieces<'a>(
        &self, primary: TextureId, view: &View, ppp: f32, viewport: Rect,
        covered: &'a [Rect], mut paint: impl FnMut(TextureId, Rect, Rect),
    ) -> std::borrow::Cow<'a, [Rect]> {
        let active = self.composite_pan.as_ref()
            .filter(|_| self.texture.as_ref().is_some_and(|t| t.id() == primary));
        let parked = self.levels.iter().find(|l| l.texture.id() == primary);
        let pieces = active.into_iter().flat_map(|frame| &frame.pieces)
            .map(|p| (&p.key, p.area, &p.texture))
            .chain(parked.into_iter().flat_map(Level::other_textures));
        let mut covered = std::borrow::Cow::Borrowed(covered);
        for (key, area, texture) in pieces.filter(|(_, _, texture)| texture.id() != primary) {
            let at = exact_placement(key, key, area, view, ppp)
                .unwrap_or_else(|| Self::align_piece(key, view.rect_to_screen(area), view, ppp));
            let visible = at.intersect(viewport);
            if visible.is_positive() {
                for clip in crate::canvas::outside(visible, &covered) {
                    paint(texture.id(), at, clip);
                }
                covered.to_mut().push(visible);
            }
        }
        covered
    }

    /// Keep the exact-scale overlap when a cached level fills the exposed edge.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn sharp_overlap(
        &self,
        view: &View,
        screen: Rect,
        fallback: TextureId,
        page: PageId,
        revision: u64,
    ) -> Option<(TextureId, Rect)> {
        let current = self.key.as_ref()?;
        let tex = self.texture.as_ref()?.id();
        if tex == fallback
            || current.zoom != view.zoom
            || current.page != page
            || current.revision != revision
            || self.picture_failed
            || self.follows_zoom
        {
            return None;
        }
        let level = self.levels.iter().find(|level| level.texture.id() == fallback)?;
        if level.key.zoom >= current.zoom || !current.same_but_view(&level.key, false) {
            return None;
        }
        let at = view.rect_to_screen(self.page_rect?);
        at.intersect(screen).is_positive().then_some((tex, at))
    }

    /// Take `image`, the picture of `key`: the picture it replaces is
    /// kept as a level when it is of another zoom of the drawing as it
    /// stands. Its backing size can differ, but a return still needs an
    /// exact match in `back_to_level` (#3894).
    fn take_picture(
        &mut self,
        ctx: &Context,
        image: ColorImage,
        filter: TextureOptions,
        key: Key,
        page_rect: Option<tracedraw_core::geometry::Rect>,
    ) {
        self.accept_picture(ctx, image, filter, key, page_rect, None, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_picture(
        &mut self,
        ctx: &Context,
        image: ColorImage,
        filter: TextureOptions,
        key: Key,
        page_rect: Option<tracedraw_core::geometry::Rect>,
        incoming: Option<TextureHandle>,
        stable_pan: bool,
    ) {
        self.accept_display_picture(
            ctx, Some(std::sync::Arc::new(image)), filter, key, page_rect, incoming, stable_pan,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_display_picture(
        &mut self,
        ctx: &Context,
        image: Option<std::sync::Arc<ColorImage>>,
        filter: TextureOptions,
        key: Key,
        page_rect: Option<tracedraw_core::geometry::Rect>,
        incoming: Option<TextureHandle>,
        stable_pan: bool,
    ) {
        if image.is_none() && incoming.is_none() {
            return;
        }
        #[cfg(target_arch = "wasm32")]
        let _ = stable_pan;
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.extreme_underlay {
                // Keep the old complete texture before a same-scale worker
                // result can overwrite it. A wrapped texture needs its UVs.
                self.park_underlay_pan(&key, page_rect);
            }
            if self.cache_pan_regions && self.fixed_pan_sheet {
                self.restore_pan_texture();
            } else {
                self.pan_texture = Default::default();
            }
            self.option_pan_pixels = image.as_ref().filter(|_| self.wants_option_pan_seed(page_rect))
                .map(|image| (key.clone(), image.clone()));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.park_composite(&key);
            self.composite_pan = None;
            if self.cache_pan_regions && self.fixed_pan_sheet && page_rect.is_some() {
                self.stash_pan_region(&key);
            } else if !self.extreme_underlay {
                self.pan_regions.clear();
            }
        }
        // A compact wheel target can replace a wider stationary picture.
        // Keep it for a later exact-size lookup, not only for this target size.
        let keep = cfg!(not(target_arch = "wasm32"))
            && !self.picture_failed
            && !self.follows_zoom
            && page_rect.is_some()
            && self
                .key
                .as_ref()
                .is_some_and(|old| old.same_cache_family(&key, true)
                    && (old.zoom != key.zoom || old.draft != key.draft || old.quality != key.quality));
        if keep && self.texture.is_some() {
            if let (Some(old), Some(k), Some(r)) =
                (self.texture.take(), self.key.take(), self.page_rect)
            {
                self.park_whole_picture(k, old, r);
            }
        }
        if let Some(incoming) = incoming {
            self.texture = Some(incoming);
        } else if let Some(image) = &image {
            if self.texture.as_ref().is_some_and(|t|
                self.sharp_frame_owns(t.id(), key.zoom) || self.parked_texture_id(t.id()))
            {
                self.texture = Some(ctx.load_texture("page", image.clone(), filter));
            } else if let Some(t) = self.writable_texture() {
                t.set(image.clone(), filter);
            } else {
                self.texture = Some(ctx.load_texture("page", image.clone(), filter));
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(image) = &image {
            self.keep_cpu_picture(image, &key, page_rect, stable_pan);
        } else {
            self.move_seed = None;
            self.pan_pixels = None;
        }
        self.finish_picture(key, page_rect);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn ready_exact_pan(&self, key: &Key, view: &View, ppp: f32, wanted: Rect) -> Option<(TextureId, Rect)> {
        if !self.strict_sharp {
            return None;
        }
        if !self.picture_failed {
            if let (Some(old), Some(area), Some(texture)) = (&self.key, self.page_rect, &self.texture) {
                if let Some(at) = sharp_region(old, key, area, view, ppp, wanted) {
                    return Some((texture.id(), at));
                }
            }
        }
        if self.requested_picture.as_ref() == Some(key) {
            if let Some(&(id, at, _)) = self.cached_mosaic(view, ppp, wanted).and_then(|clips| clips.first()) {
                return Some((id, at));
            }
        }
        let regions = self.exact_regions(key, view, ppp, wanted, None);
        let first = regions.first().copied()?;
        (first.1.contains_rect(wanted) || regions_cover(wanted, &regions)).then_some(first)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn cacheable_mosaic(&self, view: &View, ppp: f32, wanted: Rect) -> bool {
        self.job.is_none() && self.requested_picture.as_ref().is_some_and(|key|
            key.preview.is_none() && key.focus.is_none() && self.composite_pan.as_ref().is_some_and(|frame|
                sharp_region(&frame.key, key, frame.area, view, ppp, wanted).is_some()))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn cached_mosaic(&self, view: &View, ppp: f32, wanted: Rect) -> Option<&[(TextureId, Rect, Rect)]> {
        if !self.cacheable_mosaic(view, ppp, wanted) || self.move_frame.is_some() || self.move_commit_revision.is_some() {
            return None;
        }
        let previous = self.strict_view?;
        let sharp = self.sharp_frame.as_ref()?;
        let painted = self.composite_pan.as_ref()?.painted.as_ref()?;
        (previous.zoom == view.zoom && previous.origin == view.origin && sharp.viewport == wanted
            && Some(&sharp.key) == self.requested_picture.as_ref() && painted.viewport == wanted
            && painted.view.zoom == view.zoom && painted.view.origin == view.origin).then_some(&painted.clips)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn remember_mosaic_clips(&mut self, view: View, viewport: Rect, clips: Vec<(TextureId, Rect, Rect)>) {
        if let Some(frame) = &mut self.composite_pan {
            frame.painted = Some(PaintedMosaic { view, viewport, clips });
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    fn accept_pan_viewport_shared(
        &mut self,
        ctx: &Context,
        image: ColorImage,
        filter: TextureOptions,
        key: &Key,
        area: tracedraw_core::geometry::Rect,
        [l, t, r, b]: [u32; 4],
        ppp: f32,
    ) -> Result<(), ColorImage> {
        let (w, h) = key.size;
        if !self.strict_sharp || l >= r || t >= b || r > w || b > h {
            return Err(image);
        }
        let compatible = |old: &Key| old.zoom == key.zoom && old.same_but_view(key, true);
        let mut pieces: Vec<PanPiece> = if let Some(frame) =
            self.composite_pan.as_ref().filter(|frame| compatible(&frame.key))
        {
            frame.pieces.clone()
        } else if let (Some(old), Some(base_area), Some(texture), Some((pixels, true))) =
            (&self.key, self.page_rect, &self.texture, &self.pan_pixels)
        {
            if !compatible(old) || self.picture_failed {
                return Err(image);
            }
            vec![PanPiece { key: old.clone(), area: base_area, texture: texture.clone(), pixels: pixels.clone() }]
        } else {
            return Err(image);
        };

        // Verify the reused rectangle really is covered by compatible
        // resident textures. Coordinates are relative to this crop.
        let (sx, sy) = (f64::from(w) / area.width(), f64::from(h) / area.height());
        let rect = |l, t, r, b| Rect::from_min_max(egui::pos2(l, t), egui::pos2(r, b));
        let reused = rect(l as f32, t as f32, r as f32, b as f32);
        let mut coverage = Vec::new();
        pieces.retain(|piece| {
            if !compatible(&piece.key) { return false; }
            let x = |p: f64| (((p - area.x0) * sx).round()) as f32;
            let y = |p: f64| (((area.y1 - p) * sy).round()) as f32;
            let at = rect(x(piece.area.x0), y(piece.area.y1), x(piece.area.x1), y(piece.area.y0));
            let hit = at.intersect(reused);
            if !hit.is_positive() || crate::canvas::outside(hit, &coverage).is_empty() {
                return false;
            }
            coverage.push(hit);
            true
        });
        if !crate::canvas::outside(reused, &coverage).is_empty() {
            return Err(image);
        }

        let edges = [[0,0,w,t], [0,b,w,h], [0,t,l,b], [r,t,w,b]];
        let mut updates = Vec::new();
        let mut bytes = pieces.iter().fold(0_u64, |sum, p| {
            let (w,h) = p.key.size;
            sum.saturating_add(u64::from(w) * u64::from(h) * 4)
        });
        for edge in edges.into_iter().filter(|[l,t,r,b]| l < r && t < b) {
            let Some((edge_key, edge_area)) = pan_viewport_geometry(key, area, edge, ppp) else {
                return Err(image);
            };
            let Some(pixels) = crop_pan_viewport(&image, edge) else {
                return Err(image);
            };
            bytes = bytes.saturating_add(pixels.pixels.len() as u64 * 4);
            updates.push((edge_key, edge_area, pixels));
        }
        // Limit retained textures under repeated, tiny diagonal pans.
        // Fall back to one exact picture rather than silently dropping
        // a contributing strip and showing an uncovered seam.
        if pieces.len() + updates.len() > 24 || bytes > KEPT_TEXTURE_BYTES / 2 {
            return Err(image);
        }
        let uploaded: usize = updates.iter().map(|(_, _, p)| p.pixels.len()).sum();
        for (key, area, pixels) in updates {
            let pixels = std::sync::Arc::new(pixels);
            let texture = ctx.load_texture("pan edge", pixels.clone(), filter);
            pieces.push(PanPiece { key, area, texture, pixels });
        }
        if edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace",
                "pan composite uploaded_pixels={uploaded} reused_pixels={} textures={}",
                u64::from(r-l) * u64::from(b-t), pieces.len());
        }
        self.composite_pan = Some(CompositePan { key: key.clone(), area, pixels: Some(std::sync::Arc::new(image)), pieces, painted: None });
        self.failed_key = None;
        self.awaiting_page = false;
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn keep_cpu_picture(
        &mut self,
        image: &std::sync::Arc<ColorImage>,
        key: &Key,
        page_rect: Option<tracedraw_core::geometry::Rect>,
        stable_pan: bool,
    ) {
        let pixels = image.pixels.len() as u64;
        self.move_seed = self.wants_move_seed(key, page_rect, pixels)
            .then(|| (key.clone(), image.clone()));
        self.pan_pixels = self.wants_pan_seed(key, page_rect, pixels, stable_pan)
            .then(|| (image.clone(), stable_pan));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn wants_option_pan_seed(&self, page_rect: Option<tracedraw_core::geometry::Rect>) -> bool {
        self.pan_reuse && page_rect.is_some() && !self.follows_zoom
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn wants_move_seed(&self, key: &Key, page_rect: Option<tracedraw_core::geometry::Rect>, pixels: u64) -> bool {
        move_damage_enabled() && self.main_viewport.is_some()
            && key.preview.is_none() && key.focus.is_none() && page_rect.is_some()
            && !key.draft && !key.wireframe && key.pixels.is_none()
            && pixels <= 8 * 1024 * 1024
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn wants_pan_seed(
        &self, key: &Key, page_rect: Option<tracedraw_core::geometry::Rect>, pixels: u64,
        stable_pan: bool,
    ) -> bool {
        (!self.fixed_pan_sheet || stable_pan || (self.strict_sharp && exact_pan_patches_enabled()))
            && self.main_viewport.is_some()
            && page_rect.is_some()
            && key.preview.is_none()
            && key.focus.is_none()
            && pixels <= PAN_PATCH_PIXELS as u64
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn move_base_for(
        &self,
        request: &Key,
        view: &View,
        ppp: f32,
        full_area: tracedraw_core::geometry::Rect,
    ) -> Option<MoveBase> {
        let (old, pixels) = self.move_seed.as_ref()?;
        let texture = self.texture.as_ref()?;
        let rect = self.page_rect?;
        let stable_pan = self.pan_pixels.as_ref().is_some_and(|(pan, stable)|
            *stable && std::sync::Arc::ptr_eq(pan, pixels));
        if self.picture_failed || self.key.as_ref() != Some(old)
            || old.revision.checked_add(1) != Some(request.revision)
            || self.sharp_frame_owns(texture.id(), request.zoom)
            || pixels.size != [old.size.0 as usize, old.size.1 as usize] || texture.size() != pixels.size
        {
            return None;
        }
        let mut updated = old.clone();
        updated.revision = request.revision;
        if updated != *request || rect != full_area {
            let wanted = self.main_viewport?;
            if !stable_pan || !exact_placement(&updated, request, rect, view, ppp)?.contains_rect(wanted) {
                return None;
            }
        }
        Some(MoveBase { key: old.clone(), texture: texture.id(), rect, stable_pan })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn accept_moved_picture(
        &mut self,
        picture: MovedPicture,
        filter: TextureOptions,
        request: Key,
    ) -> bool {
        let MovedPicture { base, pixels, patches } = picture;
        if self.picture_failed || self.key.as_ref() != Some(&base.key)
            || self.requested_picture.as_ref() != Some(&request)
            || self.page_rect != Some(base.rect)
            || self.sharp_frame_owns(base.texture, request.zoom)
            || pixels.size != [base.key.size.0 as usize, base.key.size.1 as usize]
        {
            return false;
        }
        let Some(texture) = self.texture.as_mut().filter(|t|
            t.id() == base.texture && t.size() == pixels.size)
        else {
            return false;
        };
        for patch in patches {
            texture.set_partial(patch.at, patch.pixels, filter);
        }
        let mut key = base.key;
        key.revision = request.revision;
        let page_rect = Some(base.rect);
        self.composite_pan = None;
        self.keep_cpu_picture(&pixels, &key, page_rect, base.stable_pan);
        // An earlier revision cannot supply unchanged pan pixels.
        self.pan_regions.retain(|level| level.key.zoom == key.zoom && level.key.same_but_view(&key, true));
        self.finish_picture(key, page_rect);
        true
    }

    fn finish_picture(&mut self, key: Key, page_rect: Option<tracedraw_core::geometry::Rect>) {
        #[cfg(not(target_arch = "wasm32"))]
        { self.awaiting_page = false; }
        self.levels.retain(|l| l.key.same_cache_family(&key, true)
            && (self.strict_sharp || l.key.zoom != key.zoom
                || l.key.draft != key.draft || l.key.quality != key.quality));
        self.trim_retained_textures();
        // A cancelled worker or an incompatible preview must not consume
        // the only previous underlay. Release it on accepted replacement.
        #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
        if self.extreme_underlay && key.preview.is_none() && key.focus.is_none() && !key.draft {
            self.underlay_seed = None;
        }
        self.key = Some(key);
        self.failed_key = None;
        self.picture_failed = false;
        self.page_rect = page_rect;
    }

    /// Whether the picture shown is a whole render of `page` at
    /// `revision` with exactly `ids` moved by `t`: the live drag preview
    /// has caught up with the drag (#4475). A render still on its way, a
    /// picture of an earlier position or one that failed is not.
    pub fn shows_preview(&self, page: PageId, revision: u64, ids: &[ShapeId], t: Affine) -> bool {
        self.texture.is_some()
            && self.key.as_ref().is_some_and(|k| {
                k.page == page
                    && k.revision == revision
                    && k.preview.as_ref().is_some_and(|(set, c)| {
                        *c == t.as_coeffs() && set.len() == ids.len() && ids.iter().all(|i| set.contains(i))
                    })
            })
    }

    fn sharp_frame_owns(&self, _id: TextureId, _new_zoom: f32) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.sharp_frame.as_ref().is_some_and(|f|
            f.view.zoom != _new_zoom && f.textures.iter().any(|(t, _)| t.id() == _id));
        #[cfg(target_arch = "wasm32")]
        false
    }

    fn parked_texture(
        &mut self,
        key: Key,
        texture: TextureHandle,
        page_rect: tracedraw_core::geometry::Rect,
    ) -> Level {
        let [w, h] = texture.size();
        let bytes = (w as u64).saturating_mul(h as u64).saturating_mul(4);
        Level {
            key,
            texture,
            page_rect,
            bytes,
            #[cfg(not(target_arch = "wasm32"))]
            pieces: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            display_pieces: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            pixels: None,
            #[cfg(not(target_arch = "wasm32"))]
            committed_viewport: false,
            #[cfg(not(target_arch = "wasm32"))]
            stable_grid: false,
            #[cfg(not(target_arch = "wasm32"))]
            parked_at: {
                self.retention_clock = self.retention_clock.saturating_add(1);
                self.retention_clock
            },
        }
    }

    fn parked_texture_id(&self, id: TextureId) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        if self.pan_fragments.iter().any(|p| p.texture.id() == id) { return true; }
        self.levels.iter().any(|l| l.texture.id() == id || {
            #[cfg(not(target_arch = "wasm32"))]
            { l.other_textures().any(|(_, _, texture)| texture.id() == id) }
            #[cfg(target_arch = "wasm32")]
            { false }
        })
    }

    // Keep one complete picture per exact view. A mosaic with the same
    // primary key can cover other regions and must remain independent.
    fn park_whole_picture(&mut self, key: Key, texture: TextureHandle, area: tracedraw_core::geometry::Rect) {
        if self.parked_texture_id(texture.id()) {
            return;
        }
        self.levels.retain(|old| {
            #[cfg(not(target_arch = "wasm32"))]
            if old.committed_viewport || old.other_textures().next().is_some() {
                return true;
            }
            old.page_rect != area || old.key != key
        });
        let entry = self.parked_front_texture(key, texture, area);
        self.levels.push(entry);
    }

    fn parked_front_texture(&mut self, key: Key, texture: TextureHandle, rect: tracedraw_core::geometry::Rect) -> Level {
        let level = self.parked_texture(key, texture, rect);
        #[cfg(not(target_arch = "wasm32"))]
        let level = {
            let mut level = level;
            if let Some((pixels, true)) = &self.pan_pixels {
                level.bytes += pixels.pixels.len() as u64 * 4;
                level.stable_grid = true;
                level.pixels = Some(pixels.clone());
            }
            level
        };
        level
    }

    /// Keep the texture handles of a completed viewport at a previous zoom.
    /// A fragmented viewport counts as one parked level, with all its bytes.
    #[cfg(not(target_arch = "wasm32"))]
    fn park_composite(&mut self, next: &Key) {
        if !self.composite_pan.as_ref()
            .is_some_and(|f| f.key.same_cache_family(next, true)
                && (f.key.zoom != next.zoom || f.key.quality != next.quality || f.key.draft != next.draft))
        {
            return;
        }
        let Some(frame) = self.composite_pan.take() else { return };
        let mut pieces = frame.pieces;
        if let Some(piece) = pieces.pop() {
            let mut level = self.parked_texture(piece.key, piece.texture, piece.area);
            level.bytes += piece.pixels.pixels.len() as u64 * 4;
            level.pixels = Some(piece.pixels);
            level.bytes += pieces.iter().map(|p| p.texture.byte_size() as u64 + p.pixels.pixels.len() as u64 * 4).sum::<u64>();
            level.pieces = pieces;
            level.stable_grid = true;
            level.committed_viewport = true;
            self.levels.push(level);
            self.trim_retained_textures();
        }
    }

    fn trim_retained_textures(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let max_bytes = match self.retention_budget {
                RetentionBudget::Separate => {
                    trim_kept_levels(&mut self.levels, ZOOM_PICTURES_KEPT, KEPT_TEXTURE_BYTES);
                    trim_kept_levels(&mut self.pan_regions, PAN_PICTURES_KEPT, KEPT_TEXTURE_BYTES);
                    return;
                }
                RetentionBudget::Critical => {
                    self.zoom_bands = None;
                    self.pan_fragments.clear();
                    const LIMIT: u64 = KEPT_TEXTURE_BYTES / 2;
                    let complete = |level: &Level| {
                        !level.key.draft && level.key.preview.is_none() && level.key.focus.is_none()
                            && level.other_textures().next().is_none()
                            && level.texture.size() == [level.key.size.0 as usize, level.key.size.1 as usize]
                    };
                    self.levels.retain(|level| level.committed_viewport || complete(level));
                    self.pan_regions.retain(complete);
                    for level in self.levels.iter_mut().chain(&mut self.pan_regions) {
                        level.discard_cpu_pixels();
                    }
                    // Reserve one return in each direction before keeping a
                    // second zoom. Never charge the two stores independently.
                    self.levels.retain(|level| level.bytes <= LIMIT);
                    let zoom = self.levels.last().map_or(0, |level| level.bytes);
                    let pan = self.pan_regions.last().map_or(0, |level| level.bytes);
                    let reserve = if pan <= LIMIT - zoom { pan } else { 0 };
                    let count = if self.extreme_underlay { 2 } else { 1 };
                    trim_kept_levels(&mut self.levels, count, LIMIT - reserve);
                    if self.extreme_underlay {
                        self.trim_underlay_pan(LIMIT);
                    } else {
                        trim_kept_levels(&mut self.pan_regions, 1, LIMIT - zoom);
                    }
                    return;
                }
                RetentionBudget::Reduced => KEPT_TEXTURE_BYTES / 2,
                RetentionBudget::Shared => KEPT_TEXTURE_BYTES * 2,
            };
            let mut bytes: u128 = self.levels.iter().chain(&self.pan_regions)
                .map(|level| u128::from(level.bytes))
                .sum();
            // Drop optional pan seeds before zoom seeds. Do this before
            // computing the space left for pan textures in the underlay.
            release_optional_pixels(
                self.pan_regions.iter_mut().chain(self.levels.iter_mut()),
                &mut bytes,
                max_bytes,
            );
            if self.extreme_underlay {
                self.trim_underlay_pan(max_bytes);
                bytes = self.levels.iter().chain(&self.pan_regions)
                    .map(|level| u128::from(level.bytes))
                    .sum();
            }
            while bytes > u128::from(max_bytes)
                || self.levels.len() + self.pan_regions.len() > ZOOM_PICTURES_KEPT + PAN_PICTURES_KEPT
            {
                let oldest = match (self.levels.first(), self.pan_regions.first()) {
                    (Some(zoom), Some(pan)) if zoom.parked_at <= pan.parked_at => &mut self.levels,
                    (_, Some(_)) => &mut self.pan_regions,
                    (Some(_), None) => &mut self.levels,
                    (None, None) => break,
                };
                bytes -= u128::from(oldest.remove(0).bytes);
            }
        }
        #[cfg(target_arch = "wasm32")]
        trim_kept_levels(&mut self.levels, ZOOM_PICTURES_KEPT, KEPT_TEXTURE_BYTES);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn stash_pan_region(&mut self, key: &Key) {
        let compatible = |old: &Key| old.zoom == key.zoom && old.same_cache_family(key, true);
        self.pan_regions.retain(|level| compatible(&level.key));
        if self.picture_failed || !self.key.as_ref().is_some_and(compatible) {
            return;
        }
        if let (Some(texture), Some(key), Some(page_rect)) =
            (self.texture.take(), self.key.take(), self.page_rect)
        {
            self.pan_regions.retain(|region| region.page_rect != page_rect
                || region.key.quality != key.quality || region.key.draft != key.draft);
            let level = self.parked_front_texture(key, texture, page_rect);
            self.pan_regions.push(level);
        }
    }

    /// Let go of the pictures kept of other zooms, as when the view has
    /// shown no other (tests of the wait for a new picture).
    #[cfg(test)]
    pub fn forget_kept_zooms(&mut self) {
        self.levels.clear();
        #[cfg(not(target_arch = "wasm32"))]
        {
            // A first visit must not inherit fragments of the fitted page.
            // Keep the currently shown picture and its same-scale pieces.
            let zoom = self.requested_picture.as_ref().map(|key| key.zoom);
            self.pan_regions.retain(|r| Some(r.key.zoom) == zoom);
            self.pan_fragments.retain(|r| Some(r.key.zoom) == zoom);
            if self.zoom_bands.as_ref().is_some_and(|b| Some(b.key.zoom) != zoom) {
                self.zoom_bands = None;
            }
        }
    }

    /// Keep both endpoints when a multi-step pan visits an intermediate texture. Never
    /// retain a partial mosaic, a ring with shifted UVs or a draft as a
    /// complete viewport. The ordinary fixed-sheet cache is not active here.
    #[cfg(not(target_arch = "wasm32"))]
    fn park_underlay_pan(&mut self, next: &Key, next_area: Option<tracedraw_core::geometry::Rect>) {
        const MAX_PAN_BYTES: usize = 16 << 20;
        self.pan_regions.retain(|entry| {
            entry.key.zoom == next.zoom && entry.key.same_but_view(next, true)
                && Some(entry.page_rect) != next_area
        });
        let (Some(old), Some(texture), Some(area)) = (&self.key, &self.texture, self.page_rect) else {
            return;
        };
        if self.picture_failed || self.composite_pan.is_some() || self.pan_texture.matches(texture.id())
            || next_area.is_none() || Some(area) == next_area || old.draft
            || old.zoom != next.zoom || !old.same_but_view(next, true)
            || texture.size() != [old.size.0 as usize, old.size.1 as usize]
            || texture.byte_size() > MAX_PAN_BYTES
        {
            return;
        }
        if let (Some(key), Some(texture)) = (self.key.take(), self.texture.take()) {
            let parked = self.parked_texture(key, texture, area);
            self.pan_regions.retain(|entry| entry.page_rect != area);
            // Keep the immediate predecessor and the other end of a short
            // pan. FIFO otherwise evicts the turnaround on the way back,
            // forcing a full redraw of the same pixels after a zoom cycle.
            if let ([older, newer], Some(target)) = (self.pan_regions.as_slice(), next_area) {
                if prefer_pan_endpoint(older.page_rect, newer.page_rect, target) {
                    self.pan_regions.remove(1);
                }
            }
            self.pan_regions.push(parked);
            if self.retention_budget == RetentionBudget::Critical {
                self.trim_retained_textures();
            } else {
                self.trim_underlay_pan(KEPT_TEXTURE_BYTES);
            }
        }
    }

    /// Zoom returns have priority over the optional pan return, including
    /// when pressure drops the shared budget just before the next frame.
    #[cfg(not(target_arch = "wasm32"))]
    fn trim_underlay_pan(&mut self, budget: u64) {
        let available = self.levels.iter().fold(budget, |left, level| left.saturating_sub(level.bytes));
        let slots = (ZOOM_PICTURES_KEPT + PAN_PICTURES_KEPT).saturating_sub(self.levels.len());
        trim_kept_levels(&mut self.pan_regions, slots.min(2), available.min(16 << 20));
    }

    /// A pan can land inside the margin of a previous zoom. Require the
    /// same device grid and full coverage, without stretching the texture
    /// or claiming it was rendered at the new origin.
    #[cfg(not(target_arch = "wasm32"))]
    fn resident_underlay(&mut self, key: &Key, view: &View, ppp: f32, viewport: Rect) -> Option<(TextureId, Rect)> {
        if let (Some(old), Some(area), Some(texture)) = (&self.key, self.page_rect, &self.texture) {
            if let Some(at) = sharp_region(old, key, area, view, ppp, viewport) {
                return Some((texture.id(), at));
            }
        }
        let pan = if self.key.as_ref().is_some_and(|old| old.zoom == key.zoom) {
            self.pan_regions.iter().enumerate().rev().find_map(|(index, level)| {
                sharp_region(&level.key, key, level.page_rect, view, ppp, viewport)
                    .map(|at| (index, at))
            })
        } else {
            None
        };
        if let Some((index, at)) = pan {
            let level = self.pan_regions.remove(index);
            self.park_underlay_pan(&level.key, Some(level.page_rect));
            // An oversized or wrapped outgoing pan is not a zoom level.
            self.key = None;
            self.texture = None;
            self.restore_level(level);
            if edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace",
                    "underlay pan resident ms={} zoom={:.4}", edge_trace_ms(), key.zoom);
            }
            return Some((self.texture.as_ref()?.id(), at));
        }
        let (index, at) = self.levels.iter().enumerate().rev().find_map(|(i, level)| {
            if level.other_textures().next().is_some() {
                return None;
            }
            sharp_region(&level.key, key, level.page_rect, view, ppp, viewport).map(|at| (i, at))
        })?;
        let level = self.levels.remove(index);
        self.restore_level(level);
        Some((self.texture.as_ref()?.id(), at))
    }

    /// A kept picture of exactly the view asked for (the view came back
    /// to a zoom it showed): made the picture shown, the one it replaces
    /// kept in its place (#3894). True when there was one.
    fn back_to_level(&mut self, key: &Key) -> bool {
        let Some(i) = self.levels.iter().rposition(|l| {
            #[cfg(not(target_arch = "wasm32"))]
            if l.other_textures().next().is_some() {
                // A fragment cannot restore the whole view on its own.
                return false;
            }
            l.key.matches_view(key)
        }) else {
            return false;
        };
        let mut level = self.levels.remove(i);
        #[cfg(not(target_arch = "wasm32"))]
        if edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace",
                "restore level ms={} zoom={} offset={:?}", edge_trace_ms(), key.zoom, key.offset);
        }
        // A tolerant view match must still record the exact requested view.
        #[cfg(not(target_arch = "wasm32"))]
        if level.key.offset != key.offset || level.key.zoom != key.zoom {
            // A tolerated display offset is not an exact pixel grid for edits.
            level.pixels = None;
        }
        level.key = key.clone();
        self.restore_level(level);
        true
    }

    fn restore_level(&mut self, level: Level) {
        if let (Some(t), Some(k), Some(r)) = (self.texture.take(), self.key.take(), self.page_rect)
        {
            if !self.picture_failed && k.same_cache_family(&level.key, true) {
                self.park_whole_picture(k, t, r);
            }
        }
        self.trim_retained_textures();
        self.picture_failed = false;
        #[cfg(not(target_arch = "wasm32"))]
        {
            // A whole stable picture can seed the next pan after a zoom
            // return. Never treat a mosaic fragment as a full CPU image.
            self.pan_pixels = level.pixels.filter(|image| {
                !level.committed_viewport
                    && image.size == [level.key.size.0 as usize, level.key.size.1 as usize]
                    && self.wants_pan_seed(&level.key, Some(level.page_rect), image.pixels.len() as u64, true)
            }).map(|image| (image, true));
        }
        self.texture = Some(level.texture);
        self.page_rect = Some(level.page_rect);
        self.key = Some(level.key);
        self.shown_fine = false;
        #[cfg(not(target_arch = "wasm32"))]
        if self.extreme_underlay {
            self.option_pan_pixels = None;
            self.move_seed = None;
            self.pan_texture = Default::default();
        }
    }

    /// Whether `page` at `revision` has a fill a quick picture works out
    /// on a coarser grid (#4902), looked at once for each revision.
    #[cfg(not(target_arch = "wasm32"))]
    fn page_has_draft_fills(&mut self, doc: &Document, page: PageId, revision: u64) -> bool {
        let quality = tracedraw_render::DraftQuality::current();
        match self.draft_fills {
            Some((r, p, q, has)) if r == revision && p == page && q == quality => has,
            _ => {
                let has = tracedraw_render::page_has_draft_fills_with(doc, page, quality);
                self.draft_fills = Some((revision, page, quality, has));
                has
            }
        }
    }

    /// A render on its thread: its picture taken when ready (`true` when
    /// it is still running).
    #[cfg(not(target_arch = "wasm32"))]
    fn retain_zoom_bands(&mut self, mut job: Job) {
        self.retain_pan_parts(&mut job);
        if !self.strict_sharp || job.key.preview.is_some() || job.arrived.is_empty()
            || self.retention_budget == RetentionBudget::Critical
            || !self.requested_picture.as_ref().is_some_and(|wanted| {
                wanted.zoom != job.key.zoom && wanted.same_but_view(&job.key, true)
            })
        {
            return;
        }
        let (Some(texture), Some(area)) = (job.incoming.take(), job.page_rect) else {
            return;
        };
        if texture.byte_size() as u64 > KEPT_TEXTURE_BYTES / 3 {
            return;
        }
        if job.arrived.len() > ZOOM_BAND_LIMIT {
            job.arrived.drain(..job.arrived.len() - ZOOM_BAND_LIMIT);
        }
        if edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace",
                "zoom bands retained ms={} zoom={:.4} patches={}", edge_trace_ms(), job.key.zoom, job.arrived.len());
        }
        self.zoom_bands = Some(ZoomBands { key: job.key.clone(), area, texture, arrived: std::mem::take(&mut job.arrived) });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn poll_job(&mut self, ctx: &Context) -> bool {
        let Some(job) = &mut self.job else {
            return false;
        };
        use std::sync::atomic::Ordering;

        let result = match job.rx.try_recv() {
            Ok(Some((JobPicture::PanViewport { image, bounds, reused, ppp }, seconds, _))) => {
                if !job.cancel.load(Ordering::Relaxed) && ctx.pixels_per_point() == ppp
                    && self.requested_picture.as_ref().is_some_and(|wanted| {
                        wanted.zoom == job.key.zoom && wanted.same_but_view(&job.key, true)
                    })
                {
                    if let Some((key, area)) = job.page_rect.and_then(|r| pan_viewport_geometry(&job.key, r, bounds, ppp)) {
                        if image.size == [key.size.0 as usize, key.size.1 as usize] {
                            let request = job.key.clone();
                            let (filter, fine) = (job.filter, job.fine);
                            let parts = job.pan_parts.take();
                            job.pan_viewport_ready = Some(area);
                            job.incoming = None;
                            job.bands = None;
                            job.arrived.clear();
                            job.approximate = None;
                            let kept = reused
                                .and_then(|hit| intersect_pan_bounds(hit, bounds))
                                .map(|[l,t,r,b]| [l-bounds[0], t-bounds[1], r-bounds[0], b-bounds[1]]);
                            let result = if let Some(parts) = parts {
                                self.commit_pan_parts(ctx, image, filter, &key, area, ppp, parts)
                            } else if let Some(kept) = kept {
                                self.accept_pan_viewport_shared(ctx, image, filter, &key, area, kept, ppp)
                            } else {
                                Err(image)
                            };
                            if let Err(image) = result {
                                self.accept_picture(ctx, image, filter, key, Some(area), None, true);
                            }
                            self.pan_viewport_request = Some(request);
                            self.last_seconds = seconds;
                            self.shown_fine = fine;
                            if edge_trace_enabled() {
                                log::info!(target: "tracedraw::edge_trace",
                                    "pan viewport committed ms={} bounds={bounds:?} reused={reused:?}", edge_trace_ms());
                            }
                        }
                    }
                } else {
                    job.cancel.store(true, Ordering::Relaxed);
                }
                // Another frame must poll the reserve completion even if
                // both worker messages were sent before this frame began.
                ctx.request_repaint();
                return true;
            }
            other => other,
        };
        // A completed off-camera render must not displace a better
        // front texture when the user has already reversed the gesture.
        if self.main_viewport.is_some() && matches!(result, Ok(Some(_)))
            && self.requested_picture.as_ref().is_some_and(|wanted| {
                self.key.as_ref().is_some_and(|front| {
                    wanted.preview.is_none() && wanted.focus.is_none()
                        && front.same_but_view(wanted, true)
                        && job.key.same_but_view(wanted, true)
                        && front.zoom == wanted.zoom && job.key.zoom != wanted.zoom
                })
            })
        {
            job.cancel.store(true, Ordering::Relaxed);
        }
        // A finished picture does not need a fresh transparent staging
        // texture. Continue feeding an existing one so the final image
        // needs to supply no more pixels than those still missing.
        if !job.cancel.load(Ordering::Relaxed)
            && (matches!(&result, Err(std::sync::mpsc::TryRecvError::Empty))
                || (job.incoming.is_some()
                    && matches!(&result, Ok(Some((JobPicture::Whole(_) | JobPicture::Banded(_), _, _))))))
        {
            job.take_bands(ctx);
        }
        match result {
            Ok(result) => {
                if let Some(mut job) = self.job.take() {
                    if job.cancel.load(Ordering::Relaxed) {
                        self.retain_zoom_bands(job);
                    } else {
                        match result {
                            Some((JobPicture::Whole(image), seconds, stable_pan)) => {
                                self.last_seconds = seconds;
                                let incoming = job.finish_texture(image.size, stable_pan);
                                self.pan_viewport_request = None;
                                self.accept_picture(
                                    ctx,
                                    image,
                                    job.filter,
                                    job.key.clone(),
                                    job.page_rect,
                                    incoming,
                                    stable_pan,
                                );
                                self.shown_fine = job.fine;
                            }
                            Some((JobPicture::Banded(mut picture), seconds, stable_pan)) => {
                                let incoming = job.finish_banded_texture(&picture, stable_pan);
                                let image = picture.cpu.take().or_else(|| {
                                    if incoming.is_none() { picture.assemble() } else { None }
                                });
                                if image.is_some() || incoming.is_some() {
                                    self.last_seconds = seconds;
                                    self.pan_viewport_request = None;
                                    self.accept_display_picture(
                                        ctx, image.map(std::sync::Arc::new), job.filter,
                                        job.key.clone(), job.page_rect, incoming, stable_pan,
                                    );
                                    self.shown_fine = job.fine;
                                } else {
                                    self.failed_key = Some(job.key.clone());
                                }
                            }
                            Some((JobPicture::Moved(picture), seconds, _)) => {
                                if self.accept_moved_picture(picture, job.filter, job.key.clone()) {
                                    self.pan_viewport_request = None;
                                    self.last_seconds = seconds;
                                    self.shown_fine = job.fine;
                                } else {
                                    // A different base or request has taken
                                    // over. Let the normal renderer answer it.
                                    ctx.request_repaint();
                                }
                            }
                            Some((JobPicture::MovedParts(picture), seconds, _)) => {
                                if self.accept_moved_parts(picture, &job.key, job.filter) {
                                    self.last_seconds = seconds;
                                    self.shown_fine = job.fine;
                                } else {
                                    ctx.request_repaint();
                                }
                            }
                            Some((JobPicture::PanViewport { .. } | JobPicture::PanViewportOnly, _, _)) => {}
                            None if job.pan_viewport_ready.is_none() => self.failed_key = Some(job.key.clone()),
                            None => {}
                        }
                    }
                }
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                if let Some(job) = self.job.take() {
                    if job.cancel.load(Ordering::Relaxed) {
                        self.retain_zoom_bands(job);
                    } else if job.pan_viewport_ready.is_none() {
                        self.failed_key = Some(job.key.clone());
                    }
                }
                false
            }
        }
    }
}

/// Visit holes in a set of full-width, non-overlapping strips. The
/// caller must discard any result if the list is invalid or it stops.
#[cfg(not(target_arch = "wasm32"))]
fn visit_strip_gaps(
    rects: &mut [[u32; 4]],
    (width, height): (u32, u32),
    mut gap: impl FnMut(u32, u32) -> bool,
) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    rects.sort_unstable_by_key(|r| r[1]);
    let mut next = 0;
    for &[left, top, right, bottom] in rects.iter() {
        if left != 0 || right != width || top < next || bottom <= top || bottom > height {
            return false;
        }
        if top > next && !gap(next, top) {
            return false;
        }
        next = bottom;
    }
    next == height || gap(next, height)
}

#[cfg(not(target_arch = "wasm32"))]
fn complete_strips(rects: &mut [[u32; 4]], size: (u32, u32)) -> bool {
    visit_strip_gaps(rects, size, |_, _| false)
}

#[cfg(not(target_arch = "wasm32"))]
fn complete_tiles(rects: &[[u32; 4]], (width, height): (u32, u32)) -> bool {
    let mut area = 0u64;
    for &[x, y, r, b] in rects {
        if x >= r || y >= b || r > width || b > height {
            return false;
        }
        let Some(sum) = area.checked_add(u64::from(r - x) * u64::from(b - y)) else {
            return false;
        };
        area = sum;
    }
    area != 0 && area == u64::from(width) * u64::from(height)
        && rects.iter().enumerate().all(|(i, &[x, y, r, b])| {
            rects[..i].iter().all(|&[px, py, pr, pb]| r <= px || pr <= x || b <= py || pb <= y)
        })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn only_complete_progressive_strips_can_be_promoted() {
    assert!(complete_strips(&mut [[0, 4, 10, 8], [0, 0, 10, 4]], (10, 8)));
    assert!(!complete_strips(&mut [[0, 0, 10, 3], [0, 4, 10, 8]], (10, 8)));
    assert!(!complete_strips(&mut [[0, 0, 10, 5], [0, 4, 10, 8]], (10, 8)));
    assert!(!complete_strips(&mut [[8, 0, 10, 8]], (10, 8)));
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn only_complete_nonoverlapping_pan_tiles_can_be_promoted() {
    assert!(complete_tiles(&[[0, 0, 4, 8], [4, 0, 10, 3], [4, 3, 10, 8]], (10, 8)));
    assert!(!complete_tiles(&[[0, 0, 4, 8], [4, 0, 10, 3]], (10, 8)));
    assert!(!complete_tiles(&[[0, 0, 6, 8], [4, 0, 8, 8]], (10, 8)));
    assert!(!complete_tiles(&[[0, 0, 11, 8]], (10, 8)));
}

#[cfg(not(target_arch = "wasm32"))]
const PREVIEW_QUEUE_SLOTS: usize = 4;
#[cfg(not(target_arch = "wasm32"))]
const PREVIEW_MAX_PIXELS: usize = (4 << 20) / size_of::<egui::Color32>();

/// Preview messages are optional. The final image is never sent through this queue.
#[cfg(not(target_arch = "wasm32"))]
fn queue_preview(
    tx: &std::sync::mpsc::SyncSender<PreviewUpdate>,
    at: [u32; 2],
    image: impl Into<std::sync::Arc<ColorImage>>,
    approximate: bool,
) -> bool {
    let image = image.into();
    image.pixels.len() <= PREVIEW_MAX_PIXELS && tx.try_send((at, image, approximate)).is_ok()
}

/// Prepare upload-sized exact pieces once, starting closest to the priority row.
#[cfg(not(target_arch = "wasm32"))]
fn visit_display_rows(
    y: u32,
    pixmap: &tiny_skia::Pixmap,
    lut: Option<&ProofLut>,
    priority: u32,
    cancel: &std::sync::atomic::AtomicBool,
    mut visit: impl FnMut(u32, std::sync::Arc<ColorImage>) -> Option<()>,
) -> Option<()> {
    let (w, h) = (pixmap.width() as usize, pixmap.height() as usize);
    let rows = PREVIEW_MAX_PIXELS.checked_div(w)?.max(1);
    let focus = (priority.saturating_sub(y) as usize).min(h - 1);
    let chunks = h.div_ceil(rows);
    let first = focus / rows;
    let mut above = first;
    let mut below = first + 1;
    let neighbors = std::iter::from_fn(|| {
        // These are the distances to the nearest row on each side.
        if below < chunks
            && (above == 0 || below * rows - focus < focus - (above * rows - 1))
        {
            let next = below;
            below += 1;
            Some(next)
        } else if above > 0 {
            above -= 1;
            Some(above)
        } else {
            None
        }
    });
    for chunk in std::iter::once(first).chain(neighbors) {
        // A single raster band can span many display chunks. Stop before
        // converting the next one when the view changes.
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let top = chunk * rows;
        let bottom = top.saturating_add(rows).min(h);
        let at = y.checked_add(u32::try_from(top).ok()?)?;
        let part = try_image_rows(pixmap, top..bottom, lut)?;
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        visit(at, std::sync::Arc::new(part))?;
    }
    Some(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn cancelled_preview_stops_between_display_chunks() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let cancel = AtomicBool::new(false);
    let h = (PREVIEW_MAX_PIXELS / 1024 + 2) as u32;
    let band = tiny_skia::Pixmap::new(1024, h).unwrap();
    let mut delivered = 0;
    let result = visit_display_rows(0, &band, None, 0, &cancel, |_, _| {
        delivered += 1;
        cancel.store(true, Ordering::Relaxed);
        Some(())
    });
    assert!(result.is_none());
    assert_eq!(delivered, 1);
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn preview_queue_drops_backlog_without_blocking() {
    let (tx, rx) = std::sync::mpsc::sync_channel(PREVIEW_QUEUE_SLOTS);
    let pixel = || ColorImage::filled([1, 1], egui::Color32::WHITE);
    for _ in 0..PREVIEW_QUEUE_SLOTS {
        assert!(queue_preview(&tx, [0, 0], pixel(), false));
    }
    assert!(!queue_preview(&tx, [0, 0], pixel(), false));
    assert_eq!(rx.try_iter().count(), PREVIEW_QUEUE_SLOTS);
    assert!(queue_preview(&tx, [0, 0], pixel(), false));
    assert!(!queue_preview(&tx, [0, 0], ColorImage::filled(
        [PREVIEW_MAX_PIXELS + 1, 1], egui::Color32::WHITE,
    ), false));
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn oversized_band_previews_its_priority_rows_first_without_changing_pixels() {
    let (tx, rx) = std::sync::mpsc::sync_channel(PREVIEW_QUEUE_SLOTS);
    let (w, h) = (3840, 368);
    let y = 60;
    let rows = PREVIEW_MAX_PIXELS / w;
    let color = |row: usize| egui::Color32::from_rgb(row as u8, (row >> 8) as u8, 71);
    let mut band = tiny_skia::Pixmap::new(w as u32, h as u32).unwrap();
    for (row, pixels) in band.data_mut().chunks_exact_mut(w * 4).enumerate() {
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&color(row).to_array());
        }
    }
    visit_display_rows(y, &band, None, y + rows as u32 + 2, &Default::default(), |top, part| {
        assert!(queue_preview(&tx, [0, top], part, false));
        Some(())
    }).unwrap();
    let pieces: Vec<_> = rx.try_iter().collect();
    assert_eq!(pieces.len(), 2);
    assert_eq!(pieces[0].0, [0, y + rows as u32]);
    assert_eq!(pieces[1].0, [0, y]);
    let mut coverage = Vec::new();
    for ([x, top], part, approximate) in pieces {
        let top = top - y;
        assert!(!approximate);
        assert!(part.pixels.len() <= PREVIEW_MAX_PIXELS);
        for (row, pixels) in part.pixels.chunks_exact(w).enumerate() {
            assert!(pixels.iter().all(|&pixel| pixel == color(top as usize + row)));
        }
        coverage.push([x, top, x + part.size[0] as u32, top + part.size[1] as u32]);
    }
    assert!(complete_strips(&mut coverage, (w as u32, h as u32)));
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn oversized_band_keeps_priority_preview_when_only_one_slot_is_free() {
    let (tx, rx) = std::sync::mpsc::sync_channel(PREVIEW_QUEUE_SLOTS);
    for _ in 1..PREVIEW_QUEUE_SLOTS {
        let part = ColorImage::filled([1, 1], egui::Color32::BLACK);
        assert!(queue_preview(&tx, [0, 0], part, false));
    }
    let w = 3840;
    let rows = PREVIEW_MAX_PIXELS / w;
    let band = tiny_skia::Pixmap::new(w as u32, (rows + 1) as u32).unwrap();
    let mut wakes = Vec::new();
    let mut exact = Vec::new();
    visit_display_rows(0, &band, None, rows as u32, &Default::default(), |top, part| {
        if queue_preview(&tx, [0, top], part.clone(), false) {
            wakes.push(top);
        }
        exact.push((top, part));
        Some(())
    }).unwrap();
    assert_eq!(exact.len(), 2);
    assert_eq!(wakes, [rows as u32]);
    let pieces: Vec<_> = rx.try_iter().collect();
    assert_eq!(pieces.len(), PREVIEW_QUEUE_SLOTS);
    let (at, part, _) = &pieces[PREVIEW_QUEUE_SLOTS - 1];
    assert_eq!(*at, [0, rows as u32]);
    assert_eq!(part.size, [w, 1]);
    assert!(std::sync::Arc::ptr_eq(part, &exact[0].1));
}

#[cfg(not(target_arch = "wasm32"))]
fn upload_preview_band(
    ctx: &Context,
    incoming: &mut Option<TextureHandle>,
    size: [usize; 2],
    at: [usize; 2],
    rows: std::sync::Arc<ColorImage>,
    filter: TextureOptions,
) -> Option<()> {
    // A single band can cover the whole viewport. Upload it directly
    // instead of allocating and uploading a blank image first.
    if incoming.is_none() {
        if at == [0, 0] && rows.size == size {
            *incoming = Some(ctx.load_texture("page-bands", rows, filter));
            return Some(());
        }
        *incoming = Some(ctx.load_texture("page-bands", transparent_picture(size)?, filter));
    }
    incoming.as_mut()?.set_partial(at, rows, filter);
    Some(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn a_full_first_preview_band_needs_only_one_upload() {
    let ctx = Context::default();
    let mut texture = None;
    let size = [16, 8];
    let rows = std::sync::Arc::new(ColorImage::filled(size, egui::Color32::WHITE));
    ctx.tex_manager().write().take_delta().clear();
    upload_preview_band(&ctx, &mut texture, size, [0, 0], rows.clone(), CANVAS_FILTER).unwrap();
    let id = texture.as_ref().unwrap().id();
    let mut delta = ctx.tex_manager().write().take_delta();
    let mut uploads = delta.set.get(&id).expect("preview uploads").iter();
    let first = uploads.next().expect("first preview upload");
    assert_eq!(first.options.magnification, egui::TextureFilter::Linear);
    assert_eq!(first.pos, None);
    let egui::ImageData::Color(image) = &first.image;
    assert!(std::sync::Arc::ptr_eq(image, &rows));
    assert!(uploads.next().is_none());
    delta.clear();
    drop(texture);
    ctx.tex_manager().write().take_delta().clear();
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn partial_first_preview_band_keeps_uncovered_pixels_transparent() {
    let ctx = Context::default();
    let mut texture = None;
    let rows = std::sync::Arc::new(ColorImage::filled([8, 4], egui::Color32::WHITE));
    upload_preview_band(&ctx, &mut texture, [16, 8], [4, 2], rows, CANVAS_FILTER).unwrap();
    let id = texture.as_ref().unwrap().id();
    let mut delta = ctx.tex_manager().write().take_delta();
    let mut uploads = delta.set.get(&id).expect("preview uploads").iter();
    let first = uploads.next().expect("first preview upload");
    assert_eq!(first.pos, None);
    let egui::ImageData::Color(blank) = &first.image;
    assert_eq!(blank.size, [16, 8]);
    assert!(blank.pixels.iter().all(|p| *p == egui::Color32::TRANSPARENT));
    assert_eq!(uploads.next().unwrap().pos, Some([4, 2]));
    assert!(uploads.next().is_none());
    delta.clear();
    drop(texture);
    ctx.tex_manager().write().take_delta().clear();
}

#[cfg(not(target_arch = "wasm32"))]
impl Job {
    fn uploaded_parts(&self) -> Option<&[PanPiece]> {
        let parts = self.pan_parts.as_ref()?;
        parts.get(parts.len().saturating_sub(self.arrived.len())..)
    }

    fn finish_texture(&mut self, size: [usize; 2], stable_pan: bool) -> Option<TextureHandle> {
        let texture = self.incoming.as_ref()?;
        if size != [self.size.0 as usize, self.size.1 as usize] || texture.size() != size {
            return None;
        }
        if complete_strips(&mut self.arrived, self.size)
            || stable_pan && complete_tiles(&self.arrived, self.size)
        {
            return self.incoming.take();
        }
        None
    }

    /// Fill gaps with the same exact buffers that would have been previewed.
    fn finish_banded_texture(
        &mut self,
        picture: &BandedPicture,
        stable_pan: bool,
    ) -> Option<TextureHandle> {
        if stable_pan {
            return self.finish_texture(picture.size, true);
        }
        let texture = self.incoming.as_mut()?;
        if picture.size != [self.size.0 as usize, self.size.1 as usize]
            || texture.size() != picture.size
        {
            return None;
        }
        let mut missing = Vec::new();
        missing.try_reserve_exact(picture.bands.len()).ok()?;
        if !visit_strip_gaps(&mut self.arrived, self.size, |top, bottom| {
            if self.approximate.is_some() {
                return false;
            }
            let start = picture.bands.partition_point(|(y, _)| *y < top);
            let end = picture.bands.partition_point(|(y, _)| *y < bottom);
            let parts = &picture.bands[start..end];
            if parts.first().map(|(y, _)| *y) != Some(top)
                || parts.last().map(|(y, part)| *y as usize + part.size[1]) != Some(bottom as usize)
            {
                return false;
            }
            missing.extend_from_slice(parts);
            true
        }) {
            return None;
        }
        if edge_trace_enabled() && !missing.is_empty() {
            let pixels: usize = missing.iter().map(|(_, part)| part.pixels.len()).sum();
            log::info!(target: "tracedraw::edge_trace",
                "final strip upload patches={} pixels={pixels} full_pixels={}",
                missing.len(), picture.size[0] * picture.size[1]);
        }
        for (y, part) in missing {
            texture.set_partial([0, y as usize], part, self.filter);
        }
        self.incoming.take()
    }

    /// The bands that came since the last frame, onto the texture of the
    /// bands so far.
    fn take_bands(&mut self, ctx: &Context) {
        let Some(rx) = &self.bands else {
            return;
        };
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        // A texture over the graphics card's largest side cannot be
        // made: such a picture comes all at once at the end, as before.
        let side = ctx.input(|i| i.max_texture_side);
        if self.pan_parts.is_some() && self.key.ppp != ctx.pixels_per_point() {
            return;
        }
        if self.pan_parts.is_none() && (w > side || h > side) {
            self.bands = None;
            return;
        }
        for _ in 0..PREVIEW_QUEUE_SLOTS {
            let Ok(([x0,y0], rows, approximate)) = rx.try_recv() else {
                break;
            };
            let (x0,y0) = (x0 as usize, y0 as usize);
            let (x1,y1) = (x0.saturating_add(rows.size[0]), y0.saturating_add(rows.size[1]));
            if x1 > w || y1 > h || x0 == x1 || y0 == y1 {
                continue;
            }
            let filter = self.filter;
            if let Some(parts) = self.pan_parts.as_mut() {
                if !approximate && rows.size[0] <= side && rows.size[1] <= side {
                    let bounds = [x0 as u32, y0 as u32, x1 as u32, y1 as u32];
                    if let Some((key, area)) = self.page_rect.and_then(|area|
                        pan_viewport_geometry(&self.key, area, bounds, self.key.ppp))
                    {
                        let pixels = rows;
                        let texture = ctx.load_texture("pan tile", pixels.clone(), filter);
                        if edge_trace_enabled() {
                            log::info!(target: "tracedraw::edge_trace", "pan tile upload ms={} bounds={bounds:?} bytes={}",
                                edge_trace_ms(), pixels.pixels.len() * 4);
                        }
                        parts.push(PanPiece { key, area, texture, pixels });
                        self.arrived.push(bounds);
                    }
                }
                continue;
            }
            if upload_preview_band(ctx, &mut self.incoming, [w, h], [x0, y0], rows, filter).is_none() {
                // Only the preview failed. The final picture has its own channel.
                self.bands = None;
                return;
            }
            let area = [x0 as u32, y0 as u32, x1 as u32, y1 as u32];
            if approximate {
                self.approximate = Some(area);
            } else {
                self.arrived.push(area);
            }
        }
    }
}

/// Where rows of a picture `h` pixels tall, shown at `at`, fall on
/// screen: one rectangle the picture's width per run of rows (runs that
/// touch made one).
#[cfg(not(target_arch = "wasm32"))]
fn band_rects(at: Rect, h: u32, rows: &[(u32, u32)]) -> Vec<Rect> {
    if h == 0 {
        return Vec::new();
    }
    let mut runs: Vec<(u32, u32)> = rows.iter().copied().filter(|r| r.1 > r.0).collect();
    runs.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (a, b) in runs {
        match merged.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    let y = |row: u32| at.top() + at.height() * (row.min(h) as f32 / h as f32);
    merged
        .into_iter()
        .map(|(a, b)| Rect::from_min_max(egui::pos2(at.left(), y(a)), egui::pos2(at.right(), y(b))))
        .collect()
}

/// `rect` grown outward to whole device pixels at `ppp` device pixels per
/// point: the picture still covers the whole canvas, and its size and
/// place stay on the pixel grid from one zoom step to the next.
fn whole_device_pixels(rect: Rect, ppp: f32) -> Rect {
    let ppp = if ppp.is_finite() && ppp > 0.0 {
        ppp
    } else {
        1.0
    };
    let snap = |v: f32, up: bool| {
        let p = v * ppp;
        (if up { p.ceil() } else { p.floor() }) / ppp
    };
    Rect::from_min_max(
        egui::pos2(snap(rect.min.x, false), snap(rect.min.y, false)),
        egui::pos2(snap(rect.max.x, true), snap(rect.max.y, true)),
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn prefer_pan_endpoint(
    older: tracedraw_core::geometry::Rect,
    newer: tracedraw_core::geometry::Rect,
    target: tracedraw_core::geometry::Rect,
) -> bool {
    // Once the old area is out of reach, allow it to age out normally.
    // Compare actual overlap so diagonal pans and unequal margins work too.
    let overlap = |r: tracedraw_core::geometry::Rect| {
        let w = r.x1.min(target.x1) - r.x0.max(target.x0);
        let h = r.y1.min(target.y1) - r.y0.max(target.y0);
        w.max(0.0) * h.max(0.0)
    };
    let old = overlap(older);
    old > 0.0 && old < overlap(newer)
}

#[cfg(not(target_arch = "wasm32"))]
fn between_underlay_scales(front: f32, target: f32, parked: f32) -> bool {
    (front < target && target < parked) || (parked < target && target < front)
}

#[cfg(not(target_arch = "wasm32"))]
fn underlay_pan_shift(delta: egui::Vec2, margin: u32, ppp: f32) -> egui::Vec2 {
    let major = delta.x.abs().max(delta.y.abs());
    if !ppp.is_finite() || ppp <= 0.0 || !delta.is_finite() || major * ppp < 1.0 {
        return egui::Vec2::ZERO;
    }
    // Keep a third of the trailing margin for reversals and filter support.
    let shift = delta / major * (margin as f32 * 2.0 / 3.0);
    egui::vec2(shift.x.round(), shift.y.round()) / ppp
}

/// An edge a pan uncovered this large (device pixels) is drawn as a
/// picture is, in bands on all the cores; a smaller one on the window's
/// thread with the other parts of the edge (#5460).
#[cfg(not(target_arch = "wasm32"))]
const PAN_EDGE_IN_BANDS: u64 = 250_000;

/// The parts of a `w` x `h` picture a pan by `dx`, `dy` device pixels
/// (the drawing moving right and down) uncovers, as `(x, y, width,
/// height)`: the rows above or below the pixels kept, the whole width,
/// then the columns beside them in the rows between (#5458).
#[cfg(not(target_arch = "wasm32"))]
fn pan_edges(w: u32, h: u32, dx: i64, dy: i64) -> Vec<(u32, u32, u32, u32)> {
    let (ax, ay) = (dx.unsigned_abs() as u32, dy.unsigned_abs() as u32);
    let mut out = Vec::new();
    if ay > 0 {
        let y = if dy > 0 { 0 } else { h - ay };
        out.push((0, y, w, ay));
    }
    if ax > 0 && ay < h {
        let (y, rows) = (if dy > 0 { ay } else { 0 }, h - ay);
        let x = if dx > 0 { 0 } else { w - ax };
        out.push((x, y, ax, rows));
    }
    out
}

/// `image` moved by `dx`, `dy` pixels (right and down), the parts it
/// leaves transparent (#5458).
#[cfg(not(target_arch = "wasm32"))]
fn shift_pan_overlap(image: &mut ColorImage, dx: i64, dy: i64, edges: &[(u32, u32, u32, u32)]) {
    let w = image.width();
    // Every retained pixel has the same linear offset. The row wraps
    // introduced by one overlapping copy lie entirely in the exposed strips.
    let offset = dy * w as i64 + dx;
    let len = image.pixels.len();
    if offset > 0 {
        image.pixels.copy_within(..len - offset as usize, offset as usize);
    } else if offset < 0 {
        image.pixels.copy_within((-offset) as usize.., 0);
    }
    for &(x, y, width, height) in edges {
        for row in y..y + height {
            let at = row as usize * w + x as usize;
            image.pixels[at..at + width as usize].fill(egui::Color32::TRANSPARENT);
        }
    }
}

/// The pixels of a `w` by `h` picture rendered with `vt` that the page
/// rectangle `region` (page mm) covers, widened to whole pixels: their
/// place in the picture, their size, and the view that renders exactly
/// them. `None` when the region lies off the picture.
fn sub_view(
    vt: ViewTransform,
    w: u32,
    h: u32,
    region: tracedraw_core::geometry::Rect,
) -> Option<(u32, u32, u32, u32, ViewTransform)> {
    // The picture's y runs down, the page's up.
    let (x0, x1) = (
        (vt.zoom * region.x0 + vt.origin_x).floor().clamp(0.0, w as f64),
        (vt.zoom * region.x1 + vt.origin_x).ceil().clamp(0.0, w as f64),
    );
    let (y0, y1) = (
        (vt.origin_y - vt.zoom * region.y1)
            .floor()
            .clamp(0.0, h as f64),
        (vt.origin_y - vt.zoom * region.y0)
            .ceil()
            .clamp(0.0, h as f64),
    );
    let (x0, x1, y0, y1) = (x0 as u32, x1 as u32, y0 as u32, y1 as u32);
    (x1 > x0 && y1 > y0).then(|| {
        (
            x0,
            y0,
            x1 - x0,
            y1 - y0,
            ViewTransform {
                zoom: vt.zoom,
                origin_x: vt.origin_x - x0 as f64,
                origin_y: vt.origin_y - y0 as f64,
                stretch_y: vt.stretch_y,
            },
        )
    })
}

impl Key {
    fn with_draft(mut self, draft: bool) -> Self {
        self.draft = draft;
        self.quality = ViewQuality::current(draft, self.wireframe, self.quality.transparent_base);
        self
    }

    fn matches_view(&self, other: &Key) -> bool {
        self.same_but_view(other, false)
            && (self.zoom / other.zoom - 1.0).abs() < 1e-6
            && (self.offset - other.offset).length() < 0.01
    }

    /// True when `other` asks for the same page shown the same way, only
    /// the drawing's revision moved on: the steps a colour dragged in a
    /// picker makes and takes back leave the picture's every pixel but
    /// the selection's part as it is (#3559).
    fn same_but_revision(&self, other: &Key) -> bool {
        self.page == other.page
            && self.ppp == other.ppp
            && self.zoom == other.zoom
            && self.offset == other.offset
            && self.size == other.size
            && self.draft == other.draft
            && self.quality == other.quality
            && self.preview == other.preview
            && self.wireframe == other.wireframe
            && self.simulate_overprints == other.simulate_overprints
            && self.complex_effects == other.complex_effects
            && self.proof == other.proof
            && self.focus == other.focus
            && self.pixels == other.pixels
    }
}

impl Key {
    /// True when `other` shows the same drawing the same way, only from
    /// another place or at another zoom (the canvas the same size, unless
    /// `any_size`).
    fn same_but_view(&self, other: &Key, any_size: bool) -> bool {
        self.draft == other.draft && self.quality == other.quality
            && self.same_cache_family(other, any_size)
    }

    /// Incompatible display settings can coexist within the same budget.
    fn same_cache_family(&self, other: &Key, any_size: bool) -> bool {
        self.revision == other.revision
            && self.ppp == other.ppp
            && self.page == other.page
            && (any_size || self.size == other.size)
            && self.preview == other.preview
            && self.wireframe == other.wireframe
            && self.simulate_overprints == other.simulate_overprints
            && self.complex_effects == other.complex_effects
            && self.proof == other.proof
            && self.focus == other.focus
            && self.pixels.is_none()
            && other.pixels.is_none()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "raster_cold_viewport_tests.rs"]
mod cold_viewport_tests;

#[cfg(test)]
mod tests {

    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn texture_retention_filters_transient_pressure_but_reacts_to_critical_at_once() {
        use RetentionBudget::{Critical, Reduced, Separate, Shared};
        let mut pressure = RetentionPressure::default();
        assert_eq!(pressure.sample(None, true), Separate);
        assert_eq!(pressure.sample(Some(2 << 30), true), Separate);
        assert_eq!(pressure.sample(None, true), Separate);
        assert_eq!(pressure.sample(Some(2 << 30), true), Separate);
        assert_eq!(pressure.sample(Some(2 << 30), true), Separate);
        assert_eq!(pressure.sample(Some(2 << 30), true), Shared);
        assert_eq!(pressure.sample(Some(1536 << 20), true), Shared);
        assert_eq!(pressure.sample(Some(700 << 20), true), Shared);
        assert_eq!(pressure.sample(Some(1536 << 20), true), Shared);
        assert_eq!(pressure.sample(Some(700 << 20), true), Shared);
        assert_eq!(pressure.sample(Some(700 << 20), true), Reduced);
        assert_eq!(pressure.sample(Some(0), true), Critical);
        assert_eq!(pressure.sample(Some(2 << 30), false), Critical);
        assert_eq!(pressure.sample(Some(2 << 30), false), Critical);
        assert_eq!(pressure.sample(Some(2 << 30), false), Separate);
        assert_eq!(pressure.sample(Some(2 << 30), false), Separate);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn retention_needs_consecutive_samples_and_room_to_recover() {
        use RetentionBudget::{Critical, Reduced, Separate};
        let mut pressure = RetentionPressure::default();
        for mib in [768, 769, 750, 820, 760] {
            assert_eq!(pressure.sample(Some(mib << 20), true), Separate);
        }
        assert_eq!(pressure.sample(None, true), Separate);
        assert_eq!(pressure.sample(Some(768 << 20), true), Separate);
        assert_eq!(pressure.sample(Some(768 << 20), true), Reduced);
        for mib in [769, 810, 895, 896, 900] {
            assert_eq!(pressure.sample(Some(mib << 20), true), Reduced);
        }
        assert_eq!(pressure.sample(Some(896 << 20), true), Separate);
        assert_eq!(pressure.sample(Some(384 << 20), true), Critical);
        for mib in [385, 480, 511, 512, 900] {
            assert_eq!(pressure.sample(Some(mib << 20), true), Critical);
        }
        assert_eq!(pressure.sample(Some(512 << 20), true), Reduced);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn reduced_retention_keeps_a_four_k_zoom_without_cpu_copies_or_uploads() {
        four_k_zoom_survives_pressure(RetentionBudget::Reduced, RetentionBudget::Reduced);
    }

    /// #6623: on a large page drawn in tiles, the picture after a change
    /// of the drawing is not shown a row at a time over the picture from
    /// before it (white and dark strips, a new colour in bands): it comes
    /// whole. A view moved over the same drawing still comes in rows.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_change_to_a_large_page_comes_whole_over_the_last_picture() {
        use tracedraw_core::geometry::{Rect as PageRect, Size};
        use tracedraw_core::{Shape, ShapeKind};

        static TURNS: Turns = Turns::new();
        let mut doc = Document::new("large change", Size::new(100.0, 80.0));
        let page = doc.pages[0].id;
        let layer = doc.pages[0].layers[0].id;
        doc.layer_mut(layer).expect("layer").shapes.extend((1..=4096).map(|id| {
            Shape::new(ShapeId(id), ShapeKind::Rect {
                rect: PageRect::new(0.0, 0.0, 1.0, 1.0),
                radius: 0.0,
                corners: None,
            })
        }));
        let first = std::sync::Arc::new(doc.clone());
        doc.layer_mut(layer).expect("layer").shapes[0].fill =
            tracedraw_core::Fill::Solid(tracedraw_core::Color::BLACK);
        let changed = std::sync::Arc::new(doc);
        let ctx = Context::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 240.0));
        let mut raster = Raster {
            snapshot: Some(first.clone()),
            main_viewport: Some(rect),
            strict_sharp: true,
            turns: Some(&TURNS),
            ..Default::default()
        };
        let pass = |raster: &mut Raster, doc: &std::sync::Arc<Document>, revision: u64, x: f32| {
            raster.snapshot = Some(doc.clone());
            let view = View { zoom: 1.0, origin: egui::pos2(x, 240.0) };
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                raster.texture(ui.ctx(), doc, page, &view, rect, None, revision, false, false,
                    true, false, None, None);
            });
            out.textures_delta.clear();
        };
        let wait = |raster: &mut Raster, doc: &std::sync::Arc<Document>, revision: u64, x: f32| {
            for _ in 0..1000 {
                if raster.job.is_none() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
                pass(raster, doc, revision, x);
            }
            panic!("the render ends");
        };
        pass(&mut raster, &first, 1, 0.0);
        assert!(raster.job.as_ref().expect("first picture").bands.is_some());
        wait(&mut raster, &first, 1, 0.0);
        assert!(raster.texture.is_some());
        pass(&mut raster, &changed, 2, 0.0);
        let job = raster.job.as_ref().expect("the change on its thread");
        assert!(job.bands.is_none(), "a change comes whole");
        wait(&mut raster, &changed, 2, 0.0);
        assert_eq!(raster.key.as_ref().map(|k| k.revision), Some(2));
        pass(&mut raster, &changed, 2, -64.0);
        if let Some(job) = raster.job.as_ref() {
            assert!(job.bands.is_some(), "a moved view comes in rows");
        }
        wait(&mut raster, &changed, 2, -64.0);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn critical_pressure_reserves_a_pan_before_an_older_zoom() {
        let ctx = Context::default();
        let doc = Document::new("returns", Size::new(100.0, 50.0));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        for underlay in [false, true] {
            let mut raster = Raster::default();
            pass(&ctx, &mut raster, &doc, &View::default(), screen, 0.0);
            let base = raster.key.clone().unwrap();
            let area = raster.page_rect.unwrap();
            raster.extreme_underlay = underlay;
            raster.retention_budget = RetentionBudget::Critical;
            for (zoom, mib) in [(0.25, 20), (0.5, 24), (1.0, 12)] {
                let key = Key { zoom, draft: false, size: (1, 1), ..base.clone() };
                let texture = ctx.load_texture("return", ColorImage::filled([1, 1], egui::Color32::WHITE), CANVAS_FILTER);
                let mut entry = raster.parked_texture(key, texture, area);
                entry.bytes = mib << 20;
                if zoom == 1.0 {
                    raster.pan_regions.push(entry);
                } else {
                    raster.levels.push(entry);
                }
            }
            raster.trim_retained_textures();
            assert_eq!(raster.levels.len(), 1);
            assert_eq!(raster.levels[0].key.zoom, 0.5);
            assert_eq!(raster.pan_regions.len(), 1);
            raster.levels[0].bytes = KEPT_TEXTURE_BYTES / 2;
            raster.trim_retained_textures();
            assert!(raster.pan_regions.is_empty());
            assert_eq!(raster.levels.len(), 1);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn critical_retention_keeps_the_last_exact_four_k_zoom() {
        four_k_zoom_survives_pressure(RetentionBudget::Separate, RetentionBudget::Critical);
        four_k_zoom_survives_pressure(RetentionBudget::Critical, RetentionBudget::Critical);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_committed_pan_without_a_flat_image_can_seed_move_damage() {
        let ctx = Context::default();
        let doc = Document::new("move mosaic", Size::new(100.0, 50.0));
        let view = View { zoom: 1.0, origin: egui::pos2(0.0, 64.0) };
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        let mut raster = Raster::default();
        pass(&ctx, &mut raster, &doc, &view, screen, 0.0);
        let key = Key { size: (64, 64), ..raster.key.clone().unwrap() };
        let area = view.visible_page_rect(screen);
        let pixels = std::sync::Arc::new(ColorImage::filled([64, 64], egui::Color32::GREEN));
        let texture = ctx.load_texture("part", pixels.clone(), CANVAS_FILTER);
        raster.main_viewport = Some(screen);
        raster.strict_sharp = true;
        raster.move_seed = None;
        raster.composite_pan = Some(CompositePan {
            key: key.clone(), area, pixels: None, painted: None,
            pieces: vec![PanPiece { key: key.clone(), area, texture, pixels }],
        });
        assert!(raster.has_move_seed(key.page, key.revision));
        assert!(!raster.has_move_seed(key.page, key.revision + 1));
        raster.picture_failed = true;
        assert!(!raster.has_move_seed(key.page, key.revision));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn four_k_zoom_survives_pressure(while_parking: RetentionBudget, while_returning: RetentionBudget) {
        let ctx = Context::default();
        let doc = Document::new("4K pressure", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3840.0, 2160.0));
        let a = View { zoom: 1.0, origin: egui::pos2(0.0, 2160.0) };
        let area = a.visible_page_rect(viewport);
        // Obtain a real key on a small surface before switching to the 4K
        // viewport. A 64x64 setup frame cannot cover the full 4K canvas.
        let mut raster = Raster { strict_sharp: true, ..Default::default() };
        let small = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        pass(&ctx, &mut raster, &doc, &a, small, 0.0);
        raster.main_viewport = Some(viewport);
        let view_key = Key { size: (3840, 2160), ..raster.key.clone().unwrap() };
        let bounds = [[0, 0, 1920, 1080], [1920, 0, 3840, 1080],
            [0, 1080, 1920, 2160], [1920, 1080, 3840, 2160]];
        let pieces: Vec<_> = bounds.into_iter().map(|bounds| {
            let (key, area) = pan_viewport_geometry(&view_key, area, bounds, 1.0).unwrap();
            let pixels = std::sync::Arc::new(ColorImage::filled([1920, 1080], egui::Color32::GREEN));
            let texture = ctx.load_texture("4K quarter", pixels.clone(), CANVAS_FILTER);
            PanPiece { key, area, texture, pixels }
        }).collect();
        let ids: Vec<_> = pieces.iter().map(|piece| piece.texture.id()).collect();
        raster.composite_pan = Some(CompositePan {
            key: view_key.clone(), area, pixels: None, pieces, painted: None,
        });
        let b = Key { zoom: 2.0, ..view_key.clone() };
        raster.retention_budget = while_parking;
        raster.park_composite(&b);
        raster.retention_budget = while_returning;
        raster.trim_retained_textures();
        let cached = raster.levels.last().unwrap();
        assert!(cached.pixels.is_none() && cached.pieces.is_empty());
        assert_eq!(cached.display_pieces.len() + 1, ids.len());
        assert!(raster.job.is_none(), "the setup worker must have finished");
        assert_eq!(cached.bytes, 3840 * 2160 * 4);
        ctx.tex_manager().write().take_delta().clear();

        let count = raster.render_count();
        let output = test_frame(&ctx, egui::RawInput::default(), |ui| {
            assert!(raster.texture(ui.ctx(), &doc, page, &a, viewport, None, 1,
                false, false, false, false, None, None).is_some());
            let regions = raster.strict_regions(&a, 1.0, viewport);
            assert!(regions_cover(viewport, &regions));
            assert!(ids.iter().all(|id| regions.iter().any(|region| region.0 == *id)));
        });
        assert!(output.textures_delta.set.is_empty());
        assert_eq!(raster.render_count(), count);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn large_underlay_pan_skips_stale_work_without_cancelling_small_steps() {
        let v = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1109., 617.));
        let moved = |dx, dy| v.translate(egui::vec2(dx, dy));
        assert!(!stale_underlay(1., 1.15, v, v));
        assert!(stale_underlay(1., 1.3225, v, v));
        assert!(stale_underlay(1.3225, 1., v, v));
        assert!(!stale_underlay(1., 1., moved(93., 0.), v));
        assert!(stale_underlay(1., 1., moved(-419., 0.), v));
        assert!(stale_underlay(1., 1., moved(1500., 900.), v));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn underlay_returns_to_two_sharp_zooms_and_pans_without_upload_under_pressure() {
        let ctx = Context::default();
        let doc = Document::new("underlay", Size::new(100.0, 50.0));
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        let mut raster = Raster {
            extreme_underlay: true,
            transparent_base: true,
            main_viewport: Some(viewport),
            margin: 12,
            ..Default::default()
        };
        let a = View { zoom: 1.0, origin: egui::pos2(0.0, 64.0) };
        let b = View { zoom: 2.0, ..a };
        let c = View { zoom: 3.0, ..a };
        let (first, _) = pass(&ctx, &mut raster, &doc, &a, viewport, 0.0);
        let base = raster.key.clone().expect("initial underlay");
        let render = |raster: &mut Raster, view: &View| {
            raster.take_picture(
                &ctx,
                ColorImage::filled([88, 88], egui::Color32::TRANSPARENT),
                TextureOptions::LINEAR,
                Key { zoom: view.zoom, ..base.clone() },
                Some(view.visible_page_rect(viewport.expand(12.0))),
            );
            raster.texture.as_ref().unwrap().id()
        };
        let second = render(&mut raster, &b);
        render(&mut raster, &c);
        // Drain the uploads of the two simulated worker results.
        ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        raster.retention_budget = RetentionBudget::Critical;
        raster.trim_retained_textures();
        assert_eq!(raster.levels.len(), 2);
        assert!(raster.levels.iter().all(|level| level.pixels.is_none()));
        let count = raster.render_count();
        let shifted = View { origin: b.origin + egui::vec2(4.0, -3.0), ..b };
        raster.underlay_overview = true;
        let through = View { zoom: 1.5, ..a };
        let ((_, area), mut delta) = pass_with_delta(&ctx, &mut raster, &doc, &through, viewport, 2.9);
        assert!(area.contains_rect(viewport));
        assert!(raster.job.is_none() && raster.settle.is_some());
        assert!(delta.set.is_empty());
        delta.clear();
        assert_eq!(raster.render_count(), count);
        for (view, id, time) in [(shifted, second, 3.0), (b, second, 4.0), (a, first, 5.0)] {
            let ((shown, at), mut delta) = pass_with_delta(&ctx, &mut raster, &doc, &view, viewport, time);
            let no_upload = delta.set.is_empty();
            delta.clear();
            assert_eq!(shown, id);
            assert!(at.contains_rect(viewport));
            assert!(no_upload);
            assert_eq!(raster.render_count(), count);
        }
        let key = raster.key.clone().unwrap();
        let beyond = View { origin: a.origin + egui::vec2(13.0, 0.0), ..a };
        assert!(raster.resident_underlay(&key, &beyond, 1.0, viewport).is_none());
        let changed = Key { revision: key.revision + 1, ..key };
        assert!(raster.resident_underlay(&changed, &a, 1.0, viewport).is_none());
        for level in &mut raster.levels {
            level.bytes = 32 << 20;
        }
        raster.trim_retained_textures();
        assert_eq!(raster.levels.len(), 1);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn underlay_pan_reaches_forward_without_allocating_a_larger_surface() {
        let ppp = 1.25;
        let step = egui::vec2(8.0, 3.0) / ppp;
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(459.0, 367.0) / ppp);
        let symmetric = viewport.expand(30.0 / ppp);
        for direction in [step, -step] {
            let shift = underlay_pan_shift(direction, 30, ppp);
            let biased = symmetric.translate(shift);
            assert!(biased.contains_rect(viewport));
            assert!(biased.contains_rect(viewport.translate(-direction)));
            assert!(biased.contains_rect(viewport.translate(direction * 6.0)));
            assert!(!symmetric.contains_rect(viewport.translate(direction * 6.0)));
            assert!((biased.size() - symmetric.size()).length() < 0.001);
            assert_eq!(shift.x * ppp, (shift.x * ppp).round());
            assert_eq!(shift.y * ppp, (shift.y * ppp).round());
        }
        assert_eq!(underlay_pan_shift(egui::Vec2::ZERO, 30, ppp), egui::Vec2::ZERO);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn large_underlay_pan_swaps_complete_textures_and_preserves_zoom_returns() {
        let ctx = Context::default();
        let doc = Document::new("underlay pan", Size::new(1200.0, 1200.0));
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 180.0));
        let mut raster = Raster {
            extreme_underlay: true,
            transparent_base: true,
            pan_reuse: true,
            main_viewport: Some(viewport),
            margin: 30,
            ..Default::default()
        };
        let initial = View { zoom: 0.5, origin: egui::pos2(0.0, 180.0) };
        let (overview, _) = pass(&ctx, &mut raster, &doc, &initial, viewport, 0.0);
        let base = raster.key.clone().unwrap();
        let origin = View { zoom: 1.0, ..initial };
        // The measured pan moves 198 by 189 device pixels, well beyond
        // the 30 pixel margin. A worker delivers a complete shifted image.
        let away = View { origin: origin.origin + egui::vec2(-198.0, 189.0), ..origin };
        let render = |raster: &mut Raster, view: &View| {
            raster.accept_picture(
                &ctx,
                ColorImage::filled([380, 240], egui::Color32::TRANSPARENT),
                TextureOptions::LINEAR,
                Key { zoom: view.zoom, offset: view.origin - viewport.min, ..base.clone() },
                Some(view.visible_page_rect(viewport.expand(30.0))),
                None,
                false,
            );
            raster.texture.as_ref().unwrap().id()
        };
        let first = render(&mut raster, &origin);
        let shifted = render(&mut raster, &away);
        assert_ne!(first, shifted);
        ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        let count = raster.render_count();
        for (budget, view, id) in [
            (RetentionBudget::Reduced, origin, first),
            (RetentionBudget::Critical, away, shifted),
            (RetentionBudget::Separate, origin, first),
        ] {
            raster.retention_budget = budget;
            raster.trim_retained_textures();
            assert_eq!(raster.pan_regions.len(), 1);
            assert!(raster.pan_regions[0].pixels.is_none());
            assert_eq!(raster.levels.len(), 1);
            assert_eq!(raster.levels[0].texture.id(), overview);
            let ((shown, at), mut delta) = pass_with_delta(&ctx, &mut raster, &doc, &view, viewport, 1.0);
            let no_upload = delta.set.is_empty();
            delta.clear();
            assert_eq!(shown, id);
            assert!(at.contains_rect(viewport));
            assert!(no_upload);
            assert!(raster.job.is_none());
            assert_eq!(raster.render_count(), count);
        }
        // An intermediate frame used to evict the opposite endpoint.
        let middle = View { origin: origin.origin + egui::vec2(-99.0, 94.0), ..origin };
        let mid = render(&mut raster, &middle);
        ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        for (view, expected) in [(away, shifted), (middle, mid), (origin, first), (away, shifted)] {
            let ((shown, _), delta) = pass_with_delta(&ctx, &mut raster, &doc, &view, viewport, 1.0);
            assert_eq!(shown, expected);
            assert!(delta.set.is_empty());
            assert!(raster.job.is_none());
            assert_eq!(raster.render_count(), count);
            assert_eq!(raster.pan_regions.len(), 2);
        }
        // More return steps than slots. The end of the next forward pan
        // must still be available after visiting the overview.
        for delta in [egui::vec2(-144., 142.), egui::vec2(-64., 62.), egui::Vec2::ZERO] {
            render(&mut raster, &View { origin: origin.origin + delta, ..origin });
            assert!(raster.pan_regions.len() <= 2);
        }
        ctx.run_ui(egui::RawInput::default(), |_| {}).textures_delta.clear();
        let home = raster.texture.as_ref().unwrap().id();
        for (view, expected) in [(initial, overview), (origin, home), (away, shifted)] {
            let ((shown, _), delta) = pass_with_delta(&ctx, &mut raster, &doc, &view, viewport, 2.0);
            assert_eq!(shown, expected);
            assert!(delta.set.is_empty());
            assert!(raster.job.is_none());
        }
        raster.retention_budget = RetentionBudget::Reduced;
        raster.levels[0].bytes = KEPT_TEXTURE_BYTES / 2;
        raster.trim_retained_textures();
        assert!(raster.pan_regions.is_empty());
        assert_eq!(raster.levels[0].texture.id(), overview);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn exact_zoom_return_drops_optional_pixels_before_evicting_a_texture() {
        let ctx = Context::default();
        let doc = Document::new("return", Size::new(100.0, 50.0));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        for (pressure, budget) in [
            (RetentionBudget::Reduced, KEPT_TEXTURE_BYTES / 2),
            (RetentionBudget::Shared, KEPT_TEXTURE_BYTES * 2),
        ] {
            let mut raster = Raster::default();
            pass(&ctx, &mut raster, &doc, &View::default(), screen, 0.0);
            let key = raster.key.clone().expect("picture key");
            let page = raster.page_rect.expect("page");
            raster.retention_budget = pressure;
            for _ in 0..2 {
                let image = ColorImage::filled([1, 1], egui::Color32::WHITE);
                let handle = ctx.load_texture("retained", image.clone(), TextureOptions::LINEAR);
                let mut level = raster.parked_texture(key.clone(), handle, page);
                level.bytes = budget / 2 + 2;
                level.pixels = Some(std::sync::Arc::new(image));
                raster.levels.push(level);
            }
            raster.trim_retained_textures();
            assert_eq!(raster.levels.len(), 2);
            assert!(raster.levels[0].pixels.is_none());
            assert!(raster.levels[1].pixels.is_some());
            assert_eq!(raster.levels.iter().map(|l| l.bytes).sum::<u64>(), budget);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn exact_zoom_return_replaces_duplicate_whole_pictures_only() {
        let ctx = Context::default();
        let doc = Document::new("replace", Size::new(100.0, 50.0));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        let mut raster = Raster::default();
        pass(&ctx, &mut raster, &doc, &View::default(), screen, 0.0);
        let key = raster.key.clone().expect("key");
        let page = raster.page_rect.expect("page");
        let make = || ctx.load_texture("whole", ColorImage::filled([1, 1], egui::Color32::WHITE), CANVAS_FILTER);
        raster.park_whole_picture(key.clone(), make(), page);
        let mut mosaic = raster.parked_texture(key.clone(), make(), page);
        mosaic.committed_viewport = true;
        raster.levels.push(mosaic);
        let replacement = make();
        let id = replacement.id();
        raster.park_whole_picture(key, replacement, page);
        assert_eq!(raster.levels.len(), 2);
        assert!(raster.levels[0].committed_viewport);
        assert_eq!(raster.levels[1].texture.id(), id);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn exact_zoom_return_keeps_grid_after_releasing_cpu_seed() {
        let ctx = Context::default();
        let doc = Document::new("grid", Size::new(100.0, 50.0));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        let mut raster = Raster::default();
        pass(&ctx, &mut raster, &doc, &View::default(), screen, 0.0);
        let key = raster.key.clone().expect("key");
        let area = raster.page_rect.expect("page");
        let texture = raster.texture.take().expect("texture");
        let image = ColorImage::filled(texture.size(), egui::Color32::WHITE);
        raster.pan_pixels = Some((std::sync::Arc::new(image), true));
        let mut entry = raster.parked_front_texture(key.clone(), texture.clone(), area);
        entry.discard_cpu_pixels();
        assert!(entry.stable_grid && entry.pixels.is_none());
        raster.pan_pixels = None;
        assert!(!raster.parked_front_texture(key, texture, area).stable_grid);
        assert!(better_zoom(4.0, 1.0, 2.0));
        assert!(!better_zoom(1.0, 4.0, 2.0));
        assert!(!better_zoom(f32::NAN, 1.0, 2.0));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn tolerant_level_restore_records_the_requested_offset() {
        let ctx = Context::default();
        let doc = Document::new("restore", Size::new(100.0, 50.0));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        let mut raster = Raster::default();
        pass(&ctx, &mut raster, &doc, &View::default(), screen, 0.0);
        let mut key = raster.key.clone().expect("picture key");
        let texture = raster.texture.take().expect("texture");
        raster.main_viewport = Some(screen);
        let pixels = std::sync::Arc::new(ColorImage::filled(
            [key.size.0 as usize, key.size.1 as usize], egui::Color32::WHITE,
        ));
        raster.pan_pixels = Some((pixels.clone(), true));
        let entry = raster.parked_front_texture(key.clone(), texture, raster.page_rect.expect("page"));
        raster.pan_pixels = None;
        raster.levels.push(entry);
        assert!(raster.back_to_level(&key));
        assert!(raster.pan_pixels.as_ref().is_some_and(|(p, stable)| *stable && std::sync::Arc::ptr_eq(p, &pixels)));
        let texture = raster.texture.take().expect("restored texture");
        let entry = raster.parked_texture(key.clone(), texture, raster.page_rect.expect("page"));
        raster.levels.push(entry);
        key.offset.x += 0.005;
        assert!(raster.back_to_level(&key));
        assert_eq!(raster.key.as_ref().map(|k| k.offset), Some(key.offset));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zoom_and_pan_can_borrow_the_other_stores_unused_budget() {
        let ctx = Context::default();
        let doc = Document::new("budget", Size::new(100.0, 50.0));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        let view = View::default();
        let mut raster = Raster::default();
        let (active, _) = pass(&ctx, &mut raster, &doc, &view, screen, 0.0);
        let key = raster.key.clone().expect("picture key");
        let page = raster.page_rect.expect("page");
        raster.retention_budget = RetentionBudget::Shared;
        let mut ids = Vec::new();
        // Use tiny actual textures, with representative retained byte costs.
        for zoom_store in [true, true, true, true, false, false, false] {
            let texture = ctx.load_texture(
                "cached",
                ColorImage::filled([1, 1], egui::Color32::WHITE),
                TextureOptions::LINEAR,
            );
            ids.push(texture.id());
            let mut entry = raster.parked_texture(key.clone(), texture, page);
            entry.bytes = 32 << 20;
            if zoom_store {
                raster.levels.push(entry);
            } else {
                raster.pan_regions.push(entry);
            }
            raster.trim_retained_textures();
        }
        // Six 32 MB entries fit across both stores, and the first park was
        // evicted even though the newest addition was in the other store.
        assert_eq!(raster.levels.len(), 3);
        assert_eq!(raster.pan_regions.len(), 3);
        assert_eq!(raster.levels.first().map(|entry| entry.texture.id()), Some(ids[1]));

        raster.levels.clear();
        for _ in 0..3 {
            let texture = ctx.load_texture(
                "more pan",
                ColorImage::filled([1, 1], egui::Color32::WHITE),
                TextureOptions::LINEAR,
            );
            let mut entry = raster.parked_texture(key.clone(), texture, page);
            entry.bytes = 32 << 20;
            raster.pan_regions.push(entry);
            raster.trim_retained_textures();
        }
        assert_eq!(raster.pan_regions.len(), 6);
        raster.retention_budget = RetentionBudget::Critical;
        raster.trim_retained_textures();
        assert!(raster.pan_regions.is_empty());
        assert_eq!(raster.texture.as_ref().map(TextureHandle::id), Some(active));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_complete_exact_picture_needs_no_cached_regions() {
        let ctx = Context::default();
        let doc = Document::new("exact", Size::new(100.0, 50.0));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        let view = View::default();
        let mut raster = Raster::default();
        let (active, _) = pass(&ctx, &mut raster, &doc, &view, screen, 0.0);
        let key = raster.key.clone().expect("picture key");
        let page = raster.page_rect.expect("page");
        let texture = ctx.load_texture(
            "cached",
            ColorImage::filled([64, 64], egui::Color32::WHITE),
            TextureOptions::LINEAR,
        );
        let previous = raster.parked_texture(key, texture, page);
        raster.pan_regions.push(previous);
        assert_eq!(raster.strict_regions(&view, 1.0, screen), vec![(active, screen)]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pan_sends_visible_edge_before_reserve_without_double_covering() {
        let areas = [[60, 0, 100, 100], [0, 0, 60, 20]];
        let wanted = [10, 10, 80, 80];
        let PanAreas { visible, reserve } = prioritize_pan_areas(&areas, wanted);
        assert_eq!(visible, [[60, 10, 80, 80], [10, 10, 60, 20]]);
        let contains = |[l,t,r,b]: [u32; 4], x, y| l <= x && x < r && t <= y && y < b;
        for y in 0..100 {
            for x in 0..100 {
                assert_eq!(
                    areas.iter().filter(|&&r| contains(r,x,y)).count(),
                    visible.iter().chain(&reserve).filter(|&&r| contains(r,x,y)).count(),
                );
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pan_warms_only_one_tile_ahead_and_changes_sides_on_reversal() {
        let areas = [[0, 0, 1600, 1200]];
        let viewport = [400, 320, 1000, 800];
        let select = |direction| directional_pan_reserve(&areas, viewport, [1600, 1200], direction);
        assert!(select(egui::Vec2::ZERO).is_empty());
        assert_eq!(select(egui::vec2(1.0, 0.0)), [[1000, 320, 1256, 800]]);
        assert_eq!(select(egui::vec2(-1.0, 0.0)), [[144, 320, 400, 800]]);
        assert_eq!(select(egui::vec2(1.0, -2.0)), [[400, 64, 1256, 320], [1000, 320, 1256, 800]]);
        assert!(directional_pan_reserve(&areas, [0, 0, 1600, 1200], [1600, 1200], egui::vec2(1.0, -2.0)).is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pan_publishes_the_exact_viewport_even_if_the_reserve_is_cancelled() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tracedraw_core::geometry::Rect as R;

        let doc = Document::new("pan phases", Size::new(100.0, 100.0));
        let page = doc.pages[0].id;
        let opts = RenderOptions {
            width: 64,
            height: 64,
            view: ViewTransform { zoom: 1.0, origin_x: 48.0, origin_y: 64.0, stretch_y: 1.0 },
            ..Default::default()
        };
        let old = ColorImage::filled([64, 64], egui::Color32::RED);
        let viewport = [32, 16, 56, 40];
        let cancel = AtomicBool::new(false);
        let patches = std::cell::Cell::new(0);
        let result = pan_picture_phased(&doc, page, &opts, &old, R::new(0.0, 0.0, 64.0, 64.0),
            None, &cancel, None, PanSchedule { visible: Some(viewport), reserve_direction: egui::vec2(1.0, 0.0), underlay: false },
            |[x, y], patch| {
                patches.set(patches.get() + 1);
                assert!(x >= 32 && y >= 16);
                assert!(x as usize + patch.size[0] <= 48 && y as usize + patch.size[1] <= 40);
            },
            |bounds, reused, image| {
                assert_eq!(bounds, viewport);
                assert_eq!(reused, Some([48, 16, 56, 40]));
                assert_eq!(image.size, [24, 24]);
                assert!(patches.get() > 0);
                for row in image.pixels.chunks_exact(24) {
                    assert!(row[..16].iter().all(|p| *p == egui::Color32::TRANSPARENT));
                    assert!(row[16..].iter().all(|p| *p == egui::Color32::RED));
                }
                // Model the next pan arriving at the hand-off between stages.
                cancel.store(true, Ordering::Relaxed);
                true
            });
        assert!(matches!(result, Some(PanPicture::ViewportOnly)));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pan_reserve_completion_preserves_the_already_accepted_viewport() {
        use std::sync::atomic::Ordering;
        use tracedraw_core::geometry::Rect as R;

        let ctx = Context::default();
        let key = Key {
            revision: 1,
            page: PageId(1),
            zoom: 1.0,
            ppp: 1.0,
            offset: egui::vec2(24.0, 16.0),
            size: (64, 64),
            draft: false,
            quality: ViewQuality::default(),
            preview: None,
            wireframe: false,
            simulate_overprints: false,
            complex_effects: false,
            proof: false,
            focus: None,
            pixels: None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let mut raster = Raster {
            requested_picture: Some(key.clone()),
            main_viewport: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(32.0, 24.0))),
            job: Some(Job {
                pan_parts: None,
                key: key.clone(), page_rect: Some(R::new(-20.0, -12.0, 44.0, 52.0)), rx,
                cancel: Default::default(), bands: None, incoming: None, arrived: Vec::new(),
                approximate: None, pan_viewport_ready: None, size: key.size,
                filter: TextureOptions::LINEAR, fine: false,
            }),
            ..Default::default()
        };
        tx.send(Some((JobPicture::PanViewport {
            image: ColorImage::filled([32, 24], egui::Color32::BLUE),
            bounds: [12, 8, 44, 32], reused: None, ppp: ctx.pixels_per_point(),
        }, 0.25, true))).expect("viewport delivery");
        assert!(raster.poll_job(&ctx));
        let accepted = raster.key.as_ref().expect("viewport key");
        assert_eq!(accepted.size, (32, 24));
        assert_eq!(accepted.offset, egui::vec2(12.0, 8.0));
        assert_eq!(raster.page_rect, Some(R::new(-8.0, 20.0, 24.0, 44.0)));
        assert!(raster.pan_pixels.as_ref().is_some_and(|(image, stable)| *stable && image.size == [32, 24]));
        assert_eq!(raster.pan_viewport_request.as_ref(), Some(&key));
        let texture = raster.texture.as_ref().expect("visible texture").id();
        let running = raster.job.as_ref().expect("reserve still pending");
        assert_eq!(running.pan_viewport_ready, raster.page_rect);
        running.cancel.store(true, Ordering::Relaxed);
        tx.send(Some((JobPicture::PanViewportOnly, 3.0, true))).expect("reserve delivery");
        assert!(!raster.poll_job(&ctx));
        assert_eq!(raster.texture.as_ref().map(|t| t.id()), Some(texture));
        assert_eq!(raster.last_seconds, 0.25);
        assert!(raster.failed_key.is_none());
    }

    /// #6215: leaving focus with nothing changed brings the ordinary
    /// view's picture back with its key, so it shows with nothing drawn
    /// again; a level inside focus keeps it; a page change or another
    /// invalidation lets it go.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn leaving_focus_unchanged_brings_the_ordinary_picture_back() {
        let ctx = Context::default();
        let doc = Document::new("focus", tracedraw_core::geometry::Size::new(10.0, 10.0));
        let key = Key {
            ppp: 1.0,
            draft: false,
            quality: ViewQuality::default(),
            page: doc.pages[0].id,
            revision: 1,
            zoom: 1.0,
            offset: egui::Vec2::ZERO,
            size: (16, 16),
            preview: None,
            wireframe: false,
            simulate_overprints: false,
            complex_effects: false,
            proof: false,
            focus: None,
            pixels: None,
        };
        let area = tracedraw_core::geometry::Rect::new(0.0, 0.0, 16.0, 16.0);
        let mut raster = Raster::default();
        raster.take_picture(
            &ctx,
            ColorImage::filled([16, 16], egui::Color32::WHITE),
            TextureOptions::LINEAR,
            key.clone(),
            Some(area),
        );
        let ordinary = raster.texture.as_ref().map(TextureHandle::id);
        assert!(ordinary.is_some());

        raster.enter_focus();
        assert!(raster.key.is_none(), "the focus is drawn anew");
        let focused = Key {
            focus: Some((Vec::new(), 0)),
            ..key.clone()
        };
        raster.take_picture(
            &ctx,
            ColorImage::filled([16, 16], egui::Color32::GRAY),
            TextureOptions::LINEAR,
            focused,
            Some(area),
        );
        // The focused picture is a texture of its own: the kept one is
        // not drawn over.
        assert_ne!(raster.texture.as_ref().map(TextureHandle::id), ordinary);
        raster.refocus();
        raster.leave_focus();
        assert_eq!(raster.key.as_ref(), Some(&key));
        assert_eq!(raster.texture.as_ref().map(TextureHandle::id), ordinary);
        assert!(raster.job.is_none());

        // Another invalidation while in focus: nothing comes back.
        raster.enter_focus();
        raster.invalidate();
        raster.leave_focus();
        assert!(raster.key.is_none());
        // Nor after another page was shown.
        raster.key = Some(key.clone());
        raster.enter_focus();
        raster.drop_focus_stash();
        raster.leave_focus();
        assert!(raster.key.is_none());
    }

    #[test]
    fn a_zoom_level_survives_a_different_backing_size() {
        let ctx = Context::default();
        let doc = Document::new("zoom", tracedraw_core::geometry::Size::new(32.0, 24.0));
        let wide = Key {
            page: doc.pages[0].id,
            revision: 1,
            zoom: 2.0,
            ppp: 1.0,
            draft: false,
            quality: ViewQuality::default(),
            offset: egui::Vec2::ZERO,
            size: (32, 24),
            preview: None,
            wireframe: false,
            simulate_overprints: false,
            complex_effects: false,
            proof: false,
            focus: None,
            pixels: None,
        };
        let compact = Key {
            zoom: 1.0,
            offset: egui::vec2(4.0, 0.0),
            size: (16, 12),
            ..wide.clone()
        };
        let resized = Key { size: (24, 16), ..compact.clone() };
        let wide_area = tracedraw_core::geometry::Rect::new(0.0, 0.0, 16.0, 12.0);
        let compact_area = tracedraw_core::geometry::Rect::new(-4.0, 0.0, 12.0, 12.0);
        let resized_area = tracedraw_core::geometry::Rect::new(-4.0, 0.0, 20.0, 16.0);
        let draw = |raster: &mut Raster, key: &Key, area| {
            raster.take_picture(
                &ctx,
                ColorImage::filled([key.size.0 as usize, key.size.1 as usize], egui::Color32::WHITE),
                TextureOptions::LINEAR,
                key.clone(),
                Some(area),
            );
            raster.texture.as_ref().map(TextureHandle::id)
        };
        let mut raster = Raster::default();
        let wide_texture = draw(&mut raster, &wide, wide_area);
        assert!(wide_texture.is_some());
        let _ = draw(&mut raster, &compact, compact_area);
        let resized_texture = draw(&mut raster, &resized, resized_area);
        assert_ne!(wide_texture, resized_texture);

        assert!(!raster.back_to_level(&Key { size: resized.size, ..wide.clone() }));
        assert!(!raster.back_to_level(&Key { revision: 2, ..wide.clone() }));
        assert!(raster.back_to_level(&wide));
        assert_eq!(raster.texture.as_ref().map(TextureHandle::id), wide_texture);
        assert_eq!(raster.page_rect, Some(wide_area));
        assert!(raster.back_to_level(&resized));
        assert_eq!(raster.texture.as_ref().map(TextureHandle::id), resized_texture);
        assert_eq!(raster.page_rect, Some(resized_area));
    }

    /// The bands so far cover the rows they hold on screen, runs that
    /// touch as one, so the last picture is left out just there (#3639).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_bands_so_far_cover_their_rows_on_screen() {
        let at = Rect::from_min_max(egui::pos2(10.0, 100.0), egui::pos2(210.0, 300.0));
        // A 100-row picture shown 200 points tall: rows 0-25 and 25-50
        // touch; 75-100 stands apart; an empty band covers nothing.
        let r = band_rects(at, 100, &[(75, 100), (0, 25), (25, 50), (60, 60)]);
        assert_eq!(r.len(), 2);
        assert_eq!(
            r[0],
            Rect::from_min_max(egui::pos2(10.0, 100.0), egui::pos2(210.0, 200.0))
        );
        assert_eq!(
            r[1],
            Rect::from_min_max(egui::pos2(10.0, 250.0), egui::pos2(210.0, 300.0))
        );
        assert!(band_rects(at, 0, &[(0, 10)]).is_empty());
        // What is left of the last picture is what no band covers yet.
        let left = crate::canvas::outside(at, &r);
        assert_eq!(
            left,
            vec![Rect::from_min_max(
                egui::pos2(10.0, 200.0),
                egui::pos2(210.0, 250.0)
            )]
        );
    }

    /// A page with a large conical gradient: the quick picture shows at
    /// once, and once the view has rested a moment it is drawn once more
    /// at full quality, on its thread; nothing more after that. A page
    /// of plain fills is drawn once (#4902).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_rested_view_gets_a_full_quality_picture_of_procedural_fills() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(900.0, 700.0));
        let view = View::default();
        for (conical, strict_sharp, pixel_dpi) in [
            (true, false, None),
            (false, false, None),
            (true, true, None),
            (true, false, Some(96.0)),
        ] {
            let refine = conical && !strict_sharp && pixel_dpi.is_none();
            let mut doc = Document::new("t", Size::new(300.0, 250.0));
            let page = doc.pages[0].id;
            let layer = doc.pages[0].layers[0].id;
            let mut s = tracedraw_core::Shape::new(
                ShapeId(1),
                tracedraw_core::document::ShapeKind::Rect {
                    rect: tracedraw_core::geometry::Rect::new(0.0, 0.0, 300.0, 250.0),
                    radius: 0.0,
                    corners: None,
                },
            );
            s.fill = if conical {
                let mut f = tracedraw_core::Fountain::default();
                f.kind = tracedraw_core::FountainKind::Conical;
                tracedraw_core::Fill::Fountain(f)
            } else {
                tracedraw_core::Fill::Solid(tracedraw_core::Color::rgb8(20, 90, 200))
            };
            doc.layer_mut(layer).expect("layer").shapes.push(s);
            let mut r = Raster {
                strict_sharp,
                turns: Some(&TURNS),
                ..Default::default()
            };
            let mut draw = |r: &mut Raster, time: f64| {
                let input = egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                };
                let mut full = ctx.run_ui(input, |ui| {
                    r.texture(
                        ui.ctx(), &doc, page, &view, rect, None, 1, false, false, false, false, None, pixel_dpi,
                    );
                });
                full.textures_delta.clear();
            };
            draw(&mut r, 0.0);
            assert_eq!(r.renders, 1);
            assert!(!r.shown_fine, "no refinement has run");
            assert_eq!(r.key.as_ref().expect("first picture").draft, refine);
            draw(&mut r, 0.1);
            draw(&mut r, 0.2);
            assert_eq!(r.renders, 1, "no second picture before the view rests");
            let mut time = 0.6;
            for _ in 0..2000 {
                draw(&mut r, time);
                if r.job.is_none() && (r.shown_fine || !refine) && time > 1.0 {
                    break;
                }
                time += 0.01;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            if refine {
                assert!(r.shown_fine, "the full-quality picture came");
                assert_eq!(r.renders, 2);
            } else {
                assert!(!r.shown_fine);
                assert_eq!(r.renders, 1, "an exact first frame is drawn once");
            }
            draw(&mut r, time + 2.0);
            assert_eq!(r.renders, if refine { 2 } else { 1 }, "nothing more once it came");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn immediate_zoom_interrupts_only_a_neighbour_and_waits_for_release() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static TURNS: Turns = Turns::new();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let other = TURNS.take(false).expect("neighbour");
        TURNS.state().neighbour = Some(std::sync::Arc::downgrade(&cancel));
        assert!(TURNS.take(true).is_none());
        assert!(!cancel.load(Ordering::Relaxed));
        assert!(TURNS.request(true, true).is_none());
        assert!(cancel.load(Ordering::Relaxed));
        assert!(TURNS.take(true).is_none());
        assert_eq!(TURNS.retry_after(true), None);
        drop(other);
        assert_eq!(TURNS.retry_after(true), Some(std::time::Duration::ZERO));
        assert!(TURNS.take(false).is_none());
        let current = TURNS.request(true, true).expect("zoom");
        assert!(TURNS.request(true, true).is_none());
        assert!(TURNS.state().neighbour.is_none());
        drop(current);
    }

    /// One page job at a time, and the current page first: another page
    /// that asks first every frame waits while the turn is kept for the
    /// current page.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn one_render_job_runs_at_a_time_and_the_current_page_goes_first() {
        static TURNS: Turns = Turns::new();
        let job = TURNS.take(false).expect("free");
        assert!(TURNS.take(false).is_none());
        // The current page asks while the job runs, and so waits.
        assert!(TURNS.take(true).is_none());
        std::thread::spawn(move || drop(job)).join().unwrap();
        // Freed: another page asking first does not get it.
        assert!(TURNS.take(false).is_none());
        let current = TURNS.take(true).expect("kept for the current page");
        drop(current);
        // Nobody waits: whoever asks.
        assert!(TURNS.take(false).is_some());
    }

    /// Tests running at the same time do not share the program's turns:
    /// a job of another test holding its turn leaves this test's pages
    /// free to start theirs, while the pages of one test (one window)
    /// still take turns.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn failed_worker_start_keeps_the_picture_and_gives_the_turn_back() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        let mut view = View::default();
        let mut raster = Raster {
            turns: Some(&TURNS),
            threaded: true,
            ..Raster::default()
        };
        let (first, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let renders = raster.render_count();
        view.zoom_at(rect.center(), 1.15);
        FAIL_NEXT_WORKER.with(|fail| fail.set(true));
        let (shown, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.5);
        assert!(!FAIL_NEXT_WORKER.with(std::cell::Cell::get));
        assert_eq!(shown, first);
        assert_eq!(raster.render_count(), renders);
        assert!(raster.job.is_none());
        assert!(TURNS.take(true).is_some(), "failed worker kept the render turn");

        pass(&ctx, &mut raster, &doc, &view, rect, 0.6);
        assert_eq!(raster.render_count(), renders, "retry is delayed");
        pass(&ctx, &mut raster, &doc, &view, rect, 0.8);
        assert!(raster.job.is_some(), "the next request can start after backoff");
    }

    #[test]
    fn display_buffers_refuse_unrepresentable_sizes_and_incomplete_data() {
        assert!(display_pixels([usize::MAX, 2]).is_none());
        assert!(display_pixels([usize::MAX, 1]).is_none());
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut incomplete = ColorImage::filled([4, 4], egui::Color32::WHITE);
            assert!(incomplete.pixels.pop().is_some());
            let rows = vec![
                (0, incomplete.into()),
                (0, ColorImage::filled([4, 4], egui::Color32::BLACK).into()),
            ];
            assert!(BandedPicture::new([4, 4], rows).is_none());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_test_has_render_turns_of_its_own() {
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let turn = program_turns().take(true).expect("free");
            held_tx.send(()).expect("sent");
            let _ = done_rx.recv();
            drop(turn);
        });
        held_rx.recv().expect("held");
        let mine = program_turns()
            .take(true)
            .expect("not held by the other test");
        assert!(
            program_turns().take(false).is_none(),
            "one job at a time in this test"
        );
        drop(mine);
        done_tx.send(()).expect("sent");
        other.join().expect("joined");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn underlay_shares_only_the_matching_bitmap_turn() {
        static TURNS: Turns = Turns::new();
        let view = SplitView {
            page: PageId(1), revision: 7, zoom: 4., ppp: 1.,
            origin: egui::Pos2::ZERO, viewport: Rect::EVERYTHING,
        };
        let marks = |target| TURNS.request_plane(true, false, Plane::Marks(target));
        for bitmap_first in [true, false] {
            let bitmap = TURNS.request_plane(true, false, Plane::Bitmap(view)).unwrap();
            assert!(marks(SplitView { revision: 8, ..view }).is_none());
            assert!(marks(SplitView { zoom: 5., ..view }).is_none());
            assert!(marks(SplitView { origin: egui::pos2(1., 0.), ..view }).is_none());
            assert!(TURNS.request_plane(false, false, Plane::Marks(view)).is_none());
            let overlay = marks(view).unwrap();
            assert!(marks(view).is_none());
            let (first, last) = if bitmap_first { (bitmap, overlay) } else { (overlay, bitmap) };
            drop(first);
            assert!(TURNS.take(true).is_none());
            assert_eq!(TURNS.retry_after(true), None);
            drop(last);
            assert!(TURNS.take(true).is_some());
        }
    }

    /// Two slow pages drawn every frame, the other page asked first and
    /// the drawing changing each frame: the current page's render starts
    /// within one release of the turn.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_current_page_gets_the_next_turn() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let view = View::default();
        let mut current = Raster {
            turns: Some(&TURNS),
            ..Default::default()
        };
        let mut other = Raster {
            turns: Some(&TURNS),
            follows_zoom: true,
            ..Default::default()
        };
        let draw = |r: &mut Raster, revision: u64| {
            let page = doc.pages[0].id;
            let input = egui::RawInput {
                time: Some(revision as f64),
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| {
                r.texture(
                    ui.ctx(),
                    &doc,
                    page,
                    &view,
                    rect,
                    None,
                    revision,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
            });
            full.textures_delta.clear();
        };
        draw(&mut other, 0);
        draw(&mut current, 0);
        other.always_slow = true;
        current.always_slow = true;
        // Hold the first worker until the current page has actually queued.
        // Tiny pages can otherwise finish before the next UI call.
        let gate = std::sync::Arc::new(std::sync::Mutex::new(()));
        let held = gate.lock().unwrap();
        other.hold_renders(gate.clone());
        draw(&mut other, 1);
        assert!(other.job.is_some());
        // From the first time the current page waits, no other page may
        // take a turn before it.
        draw(&mut current, 1);
        assert!(TURNS.state().current_waits, "the current page had to wait");
        let mut given = Some(TURNS.state().to_others);
        drop(held);
        for revision in 2..2000 {
            draw(&mut other, revision);
            draw(&mut current, revision);
            if current.job.is_some() {
                break;
            }
            let st = TURNS.state();
            if st.current_waits && given.is_none() {
                given = Some(st.to_others);
            }
            if let Some(n) = given {
                assert_eq!(st.to_others, n, "another page went first");
            }
            drop(st);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(given.is_some(), "the current page had to wait");
        assert!(current.job.is_some(), "the current page got a turn");
    }
    use tracedraw_core::geometry::Size;

    /// A page beside the current one that is refused its turn only because
    /// the turn is kept for the current page, with no job running to wake
    /// the window when it ends: a repaint is asked for when the turn is
    /// free again, or the page keeps its old, blurry picture until the next
    /// pointer move or key press (#1384).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_page_refused_a_kept_turn_asks_for_a_repaint() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let view = View::default();
        let mut other = Raster {
            turns: Some(&TURNS),
            follows_zoom: true,
            ..Default::default()
        };
        // One frame at egui time `time`; how long egui may wait before the
        // next one.
        let draw = |r: &mut Raster, revision: u64, time: f64| {
            let input = egui::RawInput {
                time: Some(time),
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| {
                r.texture(
                    ui.ctx(),
                    &doc,
                    page,
                    &view,
                    rect,
                    None,
                    revision,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
            });
            full.textures_delta.clear();
            full.viewport_output
                .get(&egui::ViewportId::ROOT)
                .map_or(std::time::Duration::MAX, |v| v.repaint_delay)
        };
        draw(&mut other, 0, 0.0);
        assert!(other.has_picture());
        // The frame after a texture is loaded repaints once on its own;
        // measure from the next one.
        draw(&mut other, 0, 0.5);
        // A job holds the turn and the current page asks for it meanwhile;
        // when the job ends the turn is kept for the current page.
        let job = TURNS.take(false).expect("free");
        assert!(TURNS.take(true).is_none());
        drop(job);
        // The drawing changed: the page wants a new render and is refused.
        let delay = draw(&mut other, 1, 1.0);
        assert!(other.job.is_none(), "the turn is kept for the current page");
        assert_eq!(other.render_count(), 1);
        assert!(
            delay <= KEEP_FOR_CURRENT,
            "no repaint asked for: waits {delay:?}"
        );
    }

    /// The region a colour drag renders: exactly the pixels of the whole
    /// page's picture the region covers, whole pixels at its edge
    /// (#3559).
    #[test]
    fn a_live_region_render_matches_the_full_pages_pixels() {
        use tracedraw_core::document::ShapeKind;
        use tracedraw_core::{Color, Fill, Shape};
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let layer = doc.pages[0].layers[0].id;
        let mut a = Shape::new(
            ShapeId(1),
            ShapeKind::Path {
                path: tracedraw_core::geometry::rect_path(
                    tracedraw_core::geometry::Rect::new(5.0, 3.0, 40.0, 30.0),
                    0.0,
                ),
                closed: true,
            },
        );
        a.fill = Fill::Solid(Color::rgb8(200, 30, 30));
        a.stroke = None;
        let mut b = Shape::new(
            ShapeId(2),
            ShapeKind::Path {
                path: tracedraw_core::geometry::rect_path(
                    tracedraw_core::geometry::Rect::new(30.0, 20.0, 60.0, 45.0),
                    0.0,
                ),
                closed: true,
            },
        );
        b.fill = Fill::Solid(Color::rgb8(30, 30, 200));
        b.stroke = None;
        doc.layer_mut(layer).unwrap().shapes.extend([a, b]);
        let vt = ViewTransform {
            zoom: 3.7,
            origin_x: 11.0,
            origin_y: 190.0,
            stretch_y: 1.0,
        };
        let opts = |width, height, view| RenderOptions {
            width,
            height,
            view,
            preview: None,
            wireframe: false,
            simulate_overprints: false,
            complex_effects: false,
            anti_alias: true,
            draft: true,
            focus: None,
            paper: false,
            smooth_bitmaps: tracedraw_render::smooth_bitmaps(),
            ..Default::default()
        };
        let full = render_page(&doc, page, &opts(320, 200, vt)).expect("rendered");
        // A region part of it covered by a shape, part of it bare page.
        let region = tracedraw_core::geometry::Rect::new(5.2, 3.1, 45.7, 33.9);
        let (x0, y0, w, h, sub) = sub_view(vt, 320, 200, region).expect("on the page");
        let part = render_page(&doc, page, &opts(w, h, sub)).expect("rendered");
        assert_eq!(part.width(), w);
        assert_eq!(part.height(), h);
        for y in 0..h {
            for x in 0..w {
                let want = full.pixels()[(y0 + y) as usize * 320 + (x0 + x) as usize];
                let got = part.pixels()[(y * w + x) as usize];
                assert_eq!(got, want, "pixel ({x}, {y})");
            }
        }
        // Off the picture: nothing to render.
        let off = tracedraw_core::geometry::Rect::new(1000.0, 1000.0, 1010.0, 1010.0);
        assert!(sub_view(vt, 320, 200, off).is_none());
    }

    /// #5458: with Reuse pixels when panning on, a pan that rests at the
    /// same zoom keeps the pixels still in view and draws only the edge
    /// it uncovered, in one render on the window's thread; the picture
    /// is the one a whole render of the new view gives, pixel for pixel.
    /// Off, no pixels are kept.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_pan_at_one_zoom_draws_only_the_uncovered_edge() {
        use tracedraw_core::document::ShapeKind;
        use tracedraw_core::{Color, Fill, Shape};
        static TURNS: Turns = Turns::new();
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let layer = doc.pages[0].layers[0].id;
        for (i, (r, c)) in [
            (tracedraw_core::geometry::Rect::new(5.0, 3.0, 40.0, 30.0), Color::rgb8(200, 30, 30)),
            (tracedraw_core::geometry::Rect::new(30.0, 20.0, 60.0, 45.0), Color::rgb8(30, 30, 200)),
            (tracedraw_core::geometry::Rect::new(62.0, 4.0, 95.0, 41.0), Color::rgb8(30, 160, 60)),
        ]
        .into_iter()
        .enumerate()
        {
            let mut sh = Shape::new(
                ShapeId(i as u64 + 1),
                ShapeKind::Path {
                    path: tracedraw_core::geometry::rect_path(r, 0.0),
                    closed: true,
                },
            );
            sh.fill = Fill::Solid(c);
            sh.stroke = None;
            doc.layer_mut(layer).unwrap().shapes.push(sh);
        }
        let ctx = Context::default();
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let mut raster = Raster {
            turns: Some(&TURNS),
            pan_reuse: crate::settings::Settings::default().pan_reuse,
            ..Default::default()
        };
        let mut view = View::default();
        view.zoom = 3.0;
        pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        assert!(raster.option_pan_pixels.is_some(), "the whole picture kept");
        let renders = raster.render_count();
        // A pan of whole pixels, left and down, then rested.
        view.origin += egui::vec2(-23.0, 9.0);
        pass(&ctx, &mut raster, &doc, &view, rect, 1.0);
        assert_eq!(raster.render_count(), renders, "moved meanwhile");
        let ((id, screen), mut delta) =
            pass_with_delta(&ctx, &mut raster, &doc, &view, rect, 1.0 + SETTLE_SECONDS + 0.01);
        assert_eq!(screen, rect);
        assert_eq!(raster.render_count(), renders + 1, "one render, of the edge");
        assert_eq!(raster.pan_reused, 1, "made from the kept pixels");
        assert!(raster.job.is_none(), "on the window's thread");
        let (key, kept) = raster.option_pan_pixels.clone().expect("kept");
        assert_eq!(raster.key.as_ref(), Some(&key));
        let updates = delta.set.get(&id).expect("pan texture update");
        assert!(updates.iter().all(|update| update.pos.is_some()));
        let uploaded: usize = updates.iter().map(|u| u.image.size().iter().product::<usize>()).sum();
        assert_eq!(uploaded, 320 * 9 + 23 * (200 - 9));
        delta.clear();
        // The same as a whole render of the new view.
        let vt = ViewTransform {
            zoom: view.zoom as f64,
            origin_x: (view.origin.x - rect.min.x) as f64,
            origin_y: (view.origin.y - rect.min.y) as f64,
            stretch_y: 1.0,
        };
        let opts = RenderOptions {
            width: 320,
            height: 200,
            view: vt,
            preview: None,
            wireframe: false,
            simulate_overprints: false,
            complex_effects: false,
            anti_alias: true,
            draft: true,
            focus: None,
            paper: true,
            smooth_bitmaps: tracedraw_render::smooth_bitmaps(),
            ..Default::default()
        };
        let whole = to_image(&render_page(&doc, page, &opts).expect("rendered"), None);
        assert_eq!(kept.size, whole.size);
        let differ = kept.pixels.iter().zip(&whole.pixels).filter(|(a, b)| a != b).count();
        assert_eq!(differ, 0, "pixels that differ from a whole render");
        // Off: nothing kept, the usual render.
        raster.pan_reuse = false;
        view.origin += egui::vec2(5.0, 0.0);
        pass(&ctx, &mut raster, &doc, &view, rect, 3.0);
        pass(&ctx, &mut raster, &doc, &view, rect, 3.0 + SETTLE_SECONDS + 0.01);
        assert!(raster.pan_pixels.is_none());
        assert_eq!(raster.pan_reused, 1);
    }

    /// #5459: with Draw ahead when panning on, once a pan's edge is shown
    /// a strip on the side the view moves towards is drawn on a thread;
    /// the next step the same way takes its edge from it (no render on
    /// the window's thread for it) and the picture is still the one a
    /// whole render gives, pixel for pixel. A step back lets it go.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_pan_draws_ahead_and_the_next_step_takes_its_edge_from_it() {
        use tracedraw_core::document::ShapeKind;
        use tracedraw_core::{Color, Fill, Shape};
        static TURNS: Turns = Turns::new();
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let layer = doc.pages[0].layers[0].id;
        for (i, (r, c)) in [
            (tracedraw_core::geometry::Rect::new(5.0, 3.0, 40.0, 30.0), Color::rgb8(200, 30, 30)),
            (tracedraw_core::geometry::Rect::new(30.0, 20.0, 60.0, 45.0), Color::rgb8(30, 30, 200)),
            (tracedraw_core::geometry::Rect::new(62.0, 4.0, 95.0, 41.0), Color::rgb8(30, 160, 60)),
        ]
        .into_iter()
        .enumerate()
        {
            let mut sh = Shape::new(
                ShapeId(i as u64 + 1),
                ShapeKind::Path {
                    path: tracedraw_core::geometry::rect_path(r, 0.0),
                    closed: true,
                },
            );
            sh.fill = Fill::Solid(c);
            sh.stroke = None;
            doc.layer_mut(layer).unwrap().shapes.push(sh);
        }
        let ctx = Context::default();
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let mut raster = Raster {
            turns: Some(&TURNS),
            pan_reuse: true,
            pan_prefetch: true,
            ..Default::default()
        };
        let mut view = View::default();
        view.zoom = 3.0;
        pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        // The drawing's copy a render on a thread leaves (revision 1, as
        // `pass` draws it); without one nothing is drawn ahead.
        assert!(raster.kept.is_none());
        view.origin += egui::vec2(-3.0, 0.0);
        pass(&ctx, &mut raster, &doc, &view, rect, 0.5);
        pass(&ctx, &mut raster, &doc, &view, rect, 0.5 + SETTLE_SECONDS + 0.01);
        assert!(raster.pan_ahead.is_none(), "no copy, nothing ahead");
        raster.kept = Some((1, std::sync::Arc::new(doc.clone())));
        let reused = raster.pan_reused;
        let whole = |view: &View| {
            let vt = ViewTransform {
                zoom: view.zoom as f64,
                origin_x: (view.origin.x - rect.min.x) as f64,
                origin_y: (view.origin.y - rect.min.y) as f64,
                stretch_y: 1.0,
            };
            let opts = RenderOptions {
                width: 320,
                height: 200,
                view: vt,
                preview: None,
                wireframe: false,
                simulate_overprints: false,
                complex_effects: false,
                anti_alias: true,
                draft: true,
                focus: None,
                paper: true,
                smooth_bitmaps: tracedraw_render::smooth_bitmaps(),
                ..Default::default()
            };
            to_image(&render_page(&doc, page, &opts).expect("rendered"), None)
        };
        let same_as_whole = |raster: &Raster, view: &View| {
            let (_, kept) = raster.option_pan_pixels.clone().expect("kept");
            let w = whole(view);
            kept.pixels.iter().zip(&w.pixels).filter(|(a, b)| a != b).count()
        };
        // A first step left: its edge drawn here, then the strip ahead
        // on a thread (the view moves right).
        let mut time = 1.0;
        view.origin += egui::vec2(-23.0, 0.0);
        pass(&ctx, &mut raster, &doc, &view, rect, time);
        time += SETTLE_SECONDS + 0.01;
        pass(&ctx, &mut raster, &doc, &view, rect, time);
        assert_eq!(raster.pan_reused, reused + 1);
        assert_eq!(raster.pan_ahead_used, 0);
        {
            let a = raster.pan_ahead.as_mut().expect("drawing ahead");
            assert_eq!(a.parts, vec![(320, 0, 69, 200)]);
            let start = std::time::Instant::now();
            while a.images.is_none() && start.elapsed().as_secs() < 30 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                a.poll();
            }
            assert!(a.images.is_some(), "the strip finished");
        }
        // The next step the same way: its edge comes from the strip.
        let renders = raster.render_count();
        view.origin += egui::vec2(-20.0, 0.0);
        time += 1.0;
        pass(&ctx, &mut raster, &doc, &view, rect, time);
        time += SETTLE_SECONDS + 0.01;
        pass(&ctx, &mut raster, &doc, &view, rect, time);
        assert_eq!(raster.pan_reused, reused + 2);
        assert_eq!(raster.pan_ahead_used, 1, "the edge taken from the strip");
        assert_eq!(raster.render_count(), renders + 1);
        assert_eq!(same_as_whole(&raster, &view), 0, "pixels that differ from a whole render");
        // A step back: the strip drawn the other way is let go, the edge
        // drawn as usual, still exact.
        view.origin += egui::vec2(15.0, 0.0);
        time += 1.0;
        pass(&ctx, &mut raster, &doc, &view, rect, time);
        time += SETTLE_SECONDS + 0.01;
        pass(&ctx, &mut raster, &doc, &view, rect, time);
        assert_eq!(raster.pan_reused, reused + 3);
        assert_eq!(raster.pan_ahead_used, 1);
        assert_eq!(same_as_whole(&raster, &view), 0);
        assert_eq!(raster.pan_ahead.as_ref().map(|a| a.dir), Some((15, 0)), "now ahead the new way");
        // Off: nothing is drawn ahead.
        raster.pan_prefetch = false;
        view.origin += egui::vec2(10.0, 0.0);
        time += 1.0;
        pass(&ctx, &mut raster, &doc, &view, rect, time);
        time += SETTLE_SECONDS + 0.01;
        pass(&ctx, &mut raster, &doc, &view, rect, time);
        assert!(raster.pan_ahead.is_none());
    }

    /// The strips drawn ahead of a pan (#5459).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_strips_ahead_lie_on_the_sides_the_view_moves_towards() {
        assert_eq!(pan_ahead_parts(320, 200, -23, 0), vec![(320, 0, 69, 200)]);
        assert_eq!(pan_ahead_parts(320, 200, 5, 0), vec![(-32, 0, 32, 200)]);
        assert_eq!(pan_ahead_parts(320, 200, 0, 40), vec![(0, -50, 320, 50)]);
        assert_eq!(
            pan_ahead_parts(320, 200, 300, -9),
            vec![(-80, 0, 80, 200), (0, 200, 320, 32)]
        );
    }

    /// The parts a pan uncovers, and the picture moved (#5458).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_pan_uncovers_rows_then_columns() {
        assert_eq!(pan_edges(10, 8, 3, 2), vec![(0, 0, 10, 2), (0, 2, 3, 6)]);
        assert_eq!(pan_edges(1280, 720, -50, 0), vec![(1230, 0, 50, 720)]);
        assert_eq!(pan_edges(10, 8, -3, -2), vec![(0, 6, 10, 2), (7, 0, 3, 6)]);
        assert_eq!(pan_edges(10, 8, 0, -2), vec![(0, 6, 10, 2)]);
        assert_eq!(pan_edges(10, 8, 4, 0), vec![(0, 0, 4, 8)]);
        let px = |i: usize| egui::Color32::from_gray(i as u8);
        let img = ColorImage::new([3, 2], (0..6).map(px).collect());
        let mut moved = img.clone();
        shift_pan_overlap(&mut moved, 1, 1, &pan_edges(3, 2, 1, 1));
        let t = egui::Color32::TRANSPARENT;
        assert_eq!(moved.pixels, vec![t, t, t, t, px(0), px(1)]);
        let mut moved = img.clone();
        shift_pan_overlap(&mut moved, -2, 0, &pan_edges(3, 2, -2, 0));
        assert_eq!(moved.pixels, vec![px(2), t, t, px(5), t, t]);
        for dx in -2..=2 {
            for dy in -1..=1 {
                let mut moved = img.clone();
                shift_pan_overlap(&mut moved, dx, dy, &pan_edges(3, 2, dx, dy));
                for (i, &pixel) in moved.pixels.iter().enumerate() {
                    let x = (i % 3) as i64 - dx;
                    let y = (i / 3) as i64 - dy;
                    let expected = if (0..3).contains(&x) && (0..2).contains(&y) {
                        px((y * 3 + x) as usize)
                    } else {
                        t
                    };
                    assert_eq!(pixel, expected);
                }
            }
        }
    }

    /// A colour dragged in a picker: every move renders only the
    /// selection's part of the page, into the picture shown, on the
    /// window's thread, without waiting for the view to rest or a render
    /// on a thread of its own (#3559).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_colour_dragged_in_a_picker_renders_only_the_selections_part() {
        use tracedraw_core::document::ShapeKind;
        use tracedraw_core::{Color, Fill, Shape};
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let layer = doc.pages[0].layers[0].id;
        let mut a = Shape::new(
            ShapeId(1),
            ShapeKind::Path {
                path: tracedraw_core::geometry::rect_path(
                    tracedraw_core::geometry::Rect::new(10.0, 10.0, 40.0, 30.0),
                    0.0,
                ),
                closed: true,
            },
        );
        a.fill = Fill::Solid(Color::rgb8(200, 30, 30));
        a.stroke = None;
        doc.layer_mut(layer).unwrap().shapes.push(a);
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let view = View {
            zoom: 4.0,
            origin: egui::pos2(10.0, 190.0),
        };
        let mut raster = Raster {
            turns: Some(&TURNS),
            ..Default::default()
        };
        let pass = |raster: &mut Raster, doc: &Document, revision: u64| {
            let mut out = None;
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                out = raster.texture(
                    ui.ctx(),
                    doc,
                    page,
                    &view,
                    rect,
                    None,
                    revision,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
            });
            full.textures_delta.clear();
            out.expect("texture")
        };
        let (first, _) = pass(&mut raster, &doc, 1);
        assert_eq!(raster.render_count(), 1);
        // The drag's moves: each colours the shape again and renders only
        // the shape's part of the page.
        raster.live_region = Some(tracedraw_core::geometry::Rect::new(5.0, 5.0, 45.0, 35.0));
        for (revision, c) in [(2, (30, 200, 30)), (3, (30, 30, 200))] {
            doc.layer_mut(layer).unwrap().shapes[0].fill =
                Fill::Solid(Color::rgb8(c.0, c.1, c.2));
            let (tex, at) = pass(&mut raster, &doc, revision);
            assert_eq!(tex, first, "the picture shown, rendered into");
            assert_eq!(at, rect);
            assert!(raster.job.is_none(), "no render on a thread of its own");
            assert!(raster.settle.is_none(), "no waiting for the view to rest");
            assert_eq!(
                raster.key.as_ref().map(|k| k.revision),
                Some(revision),
                "the picture is of the drawing as it stands"
            );
        }
        assert_eq!(raster.render_count(), 3, "one render a move");
        // A move whose objects lie off the canvas renders nothing.
        raster.live_region =
            Some(tracedraw_core::geometry::Rect::new(1000.0, 1000.0, 1010.0, 1010.0));
        pass(&mut raster, &doc, 4);
        assert_eq!(raster.render_count(), 3);
        assert_eq!(raster.key.as_ref().map(|k| k.revision), Some(4));
        // The drag over: the raster alone takes the picture as it is;
        // the canvas then calls end_live_colour_drag, and the next frame
        // renders the whole page once, so nothing the fast path could
        // have missed (a corner of a mitered join, a faint shadow tail)
        // stays stale (#3559).
        raster.live_region = None;
        let (tex, _) = pass(&mut raster, &doc, 4);
        assert_eq!(tex, first);
        assert_eq!(raster.render_count(), 4 - 1);
        raster.end_live_colour_drag();
        let (_, _) = pass(&mut raster, &doc, 4);
        assert_eq!(raster.render_count(), 4, "one whole-page render at the end");
        assert_eq!(raster.key.as_ref().map(|k| k.revision), Some(4));
    }

    #[test]
    fn proofed_pixels_follow_the_grid_of_proofed_colours() {
        let lut = ProofLut::new();
        // On the grid, the proofed colour itself.
        let blue = lut.apply([0.0, 0.0, 1.0]);
        let want = tracedraw_core::color::proof_rgb([0.0, 0.0, 1.0]);
        for (a, b) in blue.iter().zip(want) {
            assert!((a - b).abs() < 1e-5);
        }
        // Between, close to the colour proofed directly.
        let c = [0.31, 0.62, 0.18];
        let (got, want) = (lut.apply(c), tracedraw_core::color::proof_rgb(c));
        for (a, b) in got.iter().zip(want) {
            assert!((a - b).abs() < 0.03, "{got:?} {want:?}");
        }
        // Transparent stays transparent; half-covered pixels keep their
        // coverage.
        assert_eq!(lut.pixel(0, 0, 0, 0), egui::Color32::TRANSPARENT);
        let half = lut.pixel(0, 0, 128, 128);
        assert_eq!(half.a(), 128);
        assert!(half.b() <= 128);
    }

    /// One frame at egui time `time`: the page texture for `view` on the
    /// canvas `rect`.
    fn pass(
        ctx: &Context,
        raster: &mut Raster,
        doc: &Document,
        view: &View,
        rect: Rect,
        time: f64,
    ) -> (TextureId, Rect) {
        // Cold main-canvas requests queue a worker even in a headless frame.
        // Wait only for fixture setup. A return to a cached view must still
        // succeed on the first pass and expose all of its upload operations.
        #[cfg(not(target_arch = "wasm32"))]
        if raster.main_viewport.is_some() && raster.requested_picture.is_none()
            && raster.texture.is_none() && raster.levels.is_empty() && raster.pan_regions.is_empty()
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let mut picture = None;
                let input = egui::RawInput { time: Some(time), ..Default::default() };
                let _ = test_frame(ctx, input, |ui| {
                    picture = raster.texture(ui.ctx(), doc, doc.pages[0].id, view, rect,
                        None, 1, false, false, false, false, None, None);
                });
                if let Some(picture) = picture {
                    return picture;
                }
                assert!(std::time::Instant::now() < deadline, "cold fixture texture never arrived");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let (picture, mut delta) = pass_with_delta(ctx, raster, doc, view, rect, time);
        delta.clear();
        picture
    }

    fn pass_with_delta(
        ctx: &Context,
        raster: &mut Raster,
        doc: &Document,
        view: &View,
        rect: Rect,
        time: f64,
    ) -> ((TextureId, Rect), egui::TexturesDelta) {
        let page = doc.pages[0].id;
        let mut out = None;
        let input = egui::RawInput {
            time: Some(time),
            ..Default::default()
        };
        let full = ctx.run_ui(input, |ui| {
            out = raster.texture(
                ui.ctx(),
                doc,
                page,
                view,
                rect,
                None,
                1,
                false,
                false,
                false,
                false,
                None,
                None,
            );
        });
        let mut delta = full.textures_delta;
        let Some(picture) = out else {
            // A second panic in TexturesDelta::drop aborts the test runner.
            delta.clear();
            panic!("expected an immediately available texture");
        };
        (picture, delta)
    }

    /// The picture's edges sit on whole device pixels, also when the canvas
    /// does not: the page does not move by a pixel while zooming.
    #[test]
    fn the_picture_sits_on_whole_device_pixels() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_max(egui::pos2(10.4, 20.6), egui::pos2(330.3, 220.7));
        let mut raster = Raster {
            turns: Some(&TURNS),
            ..Default::default()
        };
        let (_, screen) = pass(&ctx, &mut raster, &doc, &View::default(), rect, 0.0);
        let ppp = ctx.pixels_per_point();
        for v in [screen.min.x, screen.min.y, screen.max.x, screen.max.y] {
            assert!((v * ppp - (v * ppp).round()).abs() < 1e-3, "{screen:?}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_same_scale_cached_pan_stays_one_texel_per_device_pixel() {
        let ctx = Context::default();
        let doc = Document::new("pan", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        let view = View::default();
        let mut raster = Raster::default();
        let (tex, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let ppp = 1.25;
        let shifted = Rect::from_min_size(egui::pos2(-0.4, 0.4), rect.size() / ppp);
        let aligned = raster.align_pan_picture(tex, shifted, &view, ppp);
        assert_ne!(aligned, shifted);
        assert_eq!(aligned.min, egui::pos2(-0.8, 0.8));
        assert!((aligned.size() * ppp - rect.size()).length() < 0.001);
        let zoomed = View { zoom: view.zoom * 1.5, ..view };
        assert_eq!(raster.align_pan_picture(tex, shifted, &zoomed, ppp), shifted);
    }

    #[test]
    fn a_continuous_pan_refreshes_before_it_leaves_the_sharp_margin() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        let render_rect = viewport.expand(20.0);
        let mut raster = Raster {
            turns: Some(&TURNS),
            main_viewport: Some(viewport),
            threaded: true,
            ..Default::default()
        };
        let mut view = View::default();
        pass(&ctx, &mut raster, &doc, &view, render_rect, 0.0);
        let renders = raster.render_count();

        raster.pan_lead = egui::vec2(-10.0, 0.0);
        view.pan(egui::vec2(12.0, 0.0));
        pass(&ctx, &mut raster, &doc, &view, render_rect, 0.01);
        assert_eq!(raster.render_count(), renders, "still inside the sharp margin");

        view.pan(egui::vec2(5.0, 0.0));
        pass(&ctx, &mut raster, &doc, &view, render_rect, 0.02);
        assert_eq!(raster.render_count(), renders + 1, "while the pan is still moving");
        assert!(raster.settle.is_none());
        // Completing or cancelling the job releases the static test turn.
        for _ in 0..400 {
            if !raster.poll_job(&ctx) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(raster.job.is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn layer_visibility_keeps_canvas_until_replacement_is_ready() {
        let ctx = Context::default();
        let mut app = crate::app::App::headless();
        let layer = app.doc().pages[0].layers[0].id;
        let view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        {
            let mut raster = app.raster.borrow_mut();
            raster.strict_sharp = true;
            pass(&ctx, &mut raster, app.doc(), &view, rect, 0.0);
            let revision = app.engine.revision();
            raster.key.as_mut().expect("picture").revision = revision;
            raster.requested_picture.as_mut().expect("request").revision = revision;
            assert!(!raster.strict_frame(&view, 1.0, rect).0.is_empty());
        }
        for visible in [false, true] {
            let before = app.engine.revision();
            app.run(tracedraw_core::Command::SetLayerVisible { layer, visible });
            assert_ne!(before, app.engine.revision());
            let mut raster = app.raster.borrow_mut();
            let base = raster.texture.as_ref().expect("previous picture").id();
            let mut next = raster.requested_picture.clone().expect("request");
            next.revision = app.engine.revision();
            raster.requested_picture = Some(next.clone());
            let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
            assert!(exact.is_empty());
            assert_eq!(fallback, vec![(base, rect)]);
            let page_rect = raster.page_rect;
            raster.take_picture(&ctx, ColorImage::filled([100, 80], egui::Color32::GREEN),
                TextureOptions::LINEAR, next, page_rect);
            let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
            assert_eq!(exact.len(), 1);
            assert!(fallback.is_empty());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn moving_keeps_the_base_then_the_last_complete_preview() {
        let ctx = Context::default();
        let doc = Document::new("move", Size::new(100.0, 50.0));
        let view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut raster = Raster { strict_sharp: true, ..Default::default() };
        let (base, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        raster.strict_frame(&view, 1.0, rect);
        let base_request = raster.requested_picture.clone().expect("base request");
        let mut moving = base_request.clone();
        moving.preview = Some((
            [ShapeId(1)].into_iter().collect(),
            Affine::translate((5.0, 0.0)).as_coeffs(),
        ));
        raster.requested_picture = Some(moving.clone());
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert_eq!(fallback, vec![(base, rect)]);

        let page_rect = raster.page_rect;
        raster.take_picture(
            &ctx, ColorImage::filled([100, 80], egui::Color32::WHITE),
            TextureOptions::LINEAR, moving.clone(), page_rect,
        );
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert_eq!(exact.len(), 1);
        assert!(fallback.is_empty());
        let shown = exact[0];
        moving.preview.as_mut().expect("move request").1 =
            Affine::translate((15.0, 0.0)).as_coeffs();
        raster.requested_picture = Some(moving.clone());
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert_eq!(fallback, vec![shown]);

        let mut completed = moving.clone();
        completed.preview.as_mut().expect("move request").1 =
            Affine::translate((10.0, 0.0)).as_coeffs();
        raster.take_picture(
            &ctx, ColorImage::filled([100, 80], egui::Color32::GREEN),
            TextureOptions::LINEAR, completed, page_rect,
        );
        let intermediate = raster.texture.as_ref().expect("intermediate texture").id();
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert_eq!(fallback, vec![(intermediate, rect)]);

        raster.requested_picture = Some(base_request);
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert_eq!(fallback, vec![(base, rect)]);

        // Another drag preview finishes before committing.
        raster.take_picture(
            &ctx, ColorImage::filled([100, 80], egui::Color32::WHITE),
            TextureOptions::LINEAR, moving.clone(), page_rect,
        );
        raster.requested_picture = Some(moving.clone());
        let (exact, _) = raster.strict_frame(&view, 1.0, rect);
        let shown = exact[0];
        moving.revision += 1;
        moving.preview = None;
        raster.move_commit_revision = Some(moving.revision);
        raster.requested_picture = Some(moving);
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert_eq!(fallback, vec![shown]);

        // Undo immediately after release, before the new revision is ready.
        let mut undone = raster.requested_picture.clone().expect("commit request");
        raster.retain_across_history(undone.revision, undone.revision + 1);
        undone.revision += 1;
        raster.requested_picture = Some(undone);
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert_eq!(fallback, vec![shown]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn stationary_picture_is_exact_in_both_motion_modes() {
        let ctx = Context::default();
        let doc = Document::default();
        let view = View { zoom: 1.0, origin: egui::pos2(0.0, 80.0) };
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        for strict_sharp in [false, true] {
            let mut raster = Raster { strict_sharp, ..Default::default() };
            pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
            assert!(raster.has_exact_plain_picture(1, doc.pages[0].id, &view, rect, ctx.pixels_per_point(), false));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn move_release_reprojects_only_inside_the_original_document_and_page() {
        let ctx = Context::default();
        let doc = Document::new("move", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut raster = Raster::default();
        raster.sync_group_focus(false, 10, page, 1);
        let (id, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        raster.strict_frame(&view, 1.0, rect);
        raster.retain_before_move_commit(1);
        let mut moved = view;
        moved.pan(egui::vec2(4., 1.));
        moved.zoom_at(rect.center(), 1.25);
        let mut committed = raster.requested_picture.clone().expect("request");
        committed.revision = 2;
        committed.zoom = moved.zoom;
        raster.move_commit_revision = Some(2);
        raster.requested_picture = Some(committed.clone());
        let (exact, fallback) = raster.strict_frame(&moved, 1.0, rect);
        assert!(exact.is_empty());
        assert_eq!(fallback, vec![(id, moved.rect_to_screen(view.visible_page_rect(rect)))]);
        let retained = raster.move_frame.clone();
        committed.page = PageId(page.0 + 1);
        raster.requested_picture = Some(committed);
        assert!(raster.strict_frame(&moved, 1.0, rect).1.is_empty());
        raster.move_frame = retained;
        raster.sync_group_focus(false, 11, page, 2);
        assert!(raster.move_frame.is_none() && raster.move_commit_revision.is_none());
        assert!(raster.strict_frame(&moved, 1.0, rect).1.is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_move_keeps_the_last_picture_until_the_committed_revision_is_drawn() {
        let ctx = Context::default();
        let doc = Document::new("move", Size::new(100.0, 50.0));
        let view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut raster = Raster::default();
        let (id, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        raster.strict_frame(&view, 1.0, rect);
        let revision = raster.requested_picture.as_ref().expect("request").revision;
        raster.retain_before_move_commit(revision);
        let mut committed = raster.requested_picture.clone().expect("request");
        committed.revision += 1;
        committed.draft = false;
        raster.move_commit_revision = Some(committed.revision);
        raster.requested_picture = Some(committed.clone());
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert_eq!(fallback, vec![(id, rect)]);
        // The next release can happen before a frame for this revision arrives.
        raster.retain_before_move_commit(committed.revision);
        committed.revision += 1;
        raster.move_commit_revision = Some(committed.revision);
        raster.requested_picture = Some(committed.clone());
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert_eq!(fallback, vec![(id, rect)]);
        let page_rect = raster.page_rect;
        raster.take_picture(&ctx, ColorImage::filled([100, 80], egui::Color32::WHITE),
            TextureOptions::LINEAR, committed, page_rect);
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(!exact.is_empty() && fallback.is_empty());
        assert!(raster.move_frame.is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_obsolete_focus_job_cannot_upload_over_the_ordinary_view() {
        let ctx = Context::default();
        let doc = Document::new("focus cancellation", Size::new(100., 50.));
        let view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100., 80.));
        let mut raster = Raster { strict_sharp: true, ..Default::default() };
        pass(&ctx, &mut raster, &doc, &view, rect, 0.);
        let before = raster.render_count();
        let mut key = raster.requested_picture.clone().expect("ordinary request");
        key.focus = Some((vec![ShapeId(1)], 400));
        let (_tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        raster.job = Some(Job {
            size: key.size, key, page_rect: Some(view.visible_page_rect(rect)), rx,
            cancel: cancel.clone(), bands: None, incoming: None, arrived: Vec::new(),
            approximate: None, pan_parts: None, pan_viewport_ready: None,
            filter: CANVAS_FILTER, fine: false,
        });
        let (_, mut changes) = pass_with_delta(&ctx, &mut raster, &doc, &view, rect, 1.);
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(raster.render_count(), before);
        assert!(changes.set.keys().all(|id| *id == TextureId::Managed(0)));
        changes.clear();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn nested_focus_returns_the_resident_canvas_without_an_upload() {
        let ctx = Context::default();
        let doc = Document::new("focus return", Size::new(100., 50.));
        let page = doc.pages[0].id;
        let view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100., 80.));
        let mut raster = Raster { strict_sharp: true, ..Default::default() };
        pass(&ctx, &mut raster, &doc, &view, rect, 0.);
        let exact = raster.strict_frame(&view, 1., rect).0;
        assert!(regions_cover(rect, &exact));
        for _ in 0..2 {
            raster.sync_group_focus(true, 1, page, 1);
            assert!(!raster.focus_entry_pieces(&view, rect).is_empty());
        }
        // Give the isolated renderer its own texture.
        let _ = crate::raster::test_frame(&ctx, egui::RawInput::default(), |ui| {
            let _ = raster.texture(ui.ctx(), &doc, page, &view, rect, None, 1,
                false, false, false, false, Some((vec![], 0.5)), None);
        });
        let before = raster.render_count();
        raster.sync_group_focus(false, 1, page, 1);
        let (_, mut changes) = pass_with_delta(&ctx, &mut raster, &doc, &view, rect, 1.);
        assert_eq!(raster.render_count(), before);
        assert!(raster.job.is_none());
        assert!(changes.set.keys().all(|id| *id == TextureId::Managed(0)));
        changes.clear();
        assert_eq!(raster.strict_frame(&view, 1., rect).0, exact);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zoom_fallback_moves_immediately_and_disappears_after_a_complete_render() {
        static TURNS: Turns = Turns::new();
        let _ = env_logger::try_init();
        let ctx = Context::default();
        let doc = Document::new("zoom hold", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut view = View::default();
        let mut raster = Raster { strict_sharp: true, turns: Some(&TURNS), ..Default::default() };
        pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let (before, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(fallback.is_empty() && !before.is_empty());
        let anchor = egui::pos2(20.0, 30.0);
        let anchored_page_point = view.to_page(anchor);
        view.zoom_at(anchor, 2.0);
        raster.requested_picture.as_mut().expect("request").zoom = view.zoom;
        let (precise, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(precise.is_empty());
        assert_eq!(fallback[0].0, before[0].0);
        let sampling = ctx
            .tex_manager()
            .read()
            .meta(fallback[0].0)
            .expect("fallback texture")
            .options;
        assert_eq!(sampling.magnification, egui::TextureFilter::Linear);
        assert_eq!(sampling.minification, egui::TextureFilter::Linear);
        assert!(fallback[0].1.min.distance(egui::pos2(-20.0, -30.0)) < 0.01);
        assert!((fallback[0].1.size() - egui::vec2(200.0, 160.0)).length() < 0.01);
        assert!(view.to_screen(anchored_page_point).distance(anchor) < 0.01);
        // Let the renderer supply the same physical grid as a real zoom.
        pass(&ctx, &mut raster, &doc, &view, rect, 0.1);
        let start = std::time::Instant::now();
        while raster.key.as_ref().map(|key| key.zoom) != Some(view.zoom) {
            assert!(start.elapsed() < std::time::Duration::from_secs(10), "zoom did not finish");
            std::thread::sleep(std::time::Duration::from_millis(2));
            pass(&ctx, &mut raster, &doc, &view, rect, 0.1 + start.elapsed().as_secs_f64());
        }
        let (after, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(fallback.is_empty() && !after.is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pan_after_zoom_keeps_only_compatible_fallback_pixels() {
        let ctx = Context::default();
        let doc = Document::new("pending pan", Size::new(100.0, 80.0));
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut view = View {zoom: 1.0, origin: rect.center()};
        let mut raster = Raster {strict_sharp: true, ..Default::default()};
        let (old, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        raster.strict_frame(&view, 1.0, rect);
        raster.main_viewport = Some(rect);
        view.zoom_at(rect.center(), 2.0);
        let mut key = raster.requested_picture.clone().unwrap();
        key.zoom = view.zoom;
        raster.requested_picture = Some(key.clone());
        raster.strict_view = Some(view);
        view.origin.x += 5.0;
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert!(fallback.iter().any(|(id, _)| *id == old));
        key.revision += 1;
        raster.requested_picture = Some(key);
        let (_, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(fallback.iter().all(|(id, _)| *id != old));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn atomic_zoom_requires_full_previous_coverage_and_releases_on_completion() {
        let ctx = Context::default();
        let doc = Document::new("atomic zoom", Size::new(100.0, 80.0));
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut view = View { zoom: 1.0, origin: rect.center() };
        let mut raster = Raster { strict_sharp: true, ..Default::default() };
        let (old, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        raster.strict_frame(&view, 1.0, rect);
        view.zoom_at(rect.center(), 2.0);
        let mut key = raster.requested_picture.clone().expect("request");
        key.zoom = view.zoom;
        let area = view.visible_page_rect(rect);
        let (half, left) = pan_viewport_geometry(&key, area, [0, 0, 50, 80], 1.0).unwrap();
        let pixels = std::sync::Arc::new(ColorImage::filled([50, 80], egui::Color32::BLUE));
        let texture = ctx.load_texture("left", pixels.clone(), CANVAS_FILTER);
        let (_tx, rx) = std::sync::mpsc::channel();
        raster.requested_picture = Some(key.clone());
        raster.job = Some(Job {
            pan_parts: Some(vec![PanPiece { key: half, area: left, texture, pixels }]),
            key: key.clone(), page_rect: Some(area), rx, bands: None,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            incoming: None, arrived: vec![[0, 0, 50, 80]], approximate: None,
            pan_viewport_ready: None, size: key.size, filter: CANVAS_FILTER, fine: false,
        });
        let (exact, _) = raster.strict_frame(&view, 1.0, rect);
        assert_eq!(exact.len(), 1);
        assert!(!regions_cover(rect, &exact));
        let held = raster.pending_zoom_frame(&view, 1.0, rect).expect("covered zoom");
        assert!(regions_cover(rect, &held));
        assert!(held.iter().all(|&(id, _)| id == old));

        let mut exposed = view;
        exposed.pan(egui::vec2(60.0, 0.0));
        assert!(raster.pending_zoom_frame(&exposed, 1.0, rect).is_none());
        raster.strict_pan = true;
        assert!(raster.pending_zoom_frame(&view, 1.0, rect).is_none());
        raster.strict_pan = false;
        raster.requested_picture.as_mut().unwrap().revision += 1;
        assert!(raster.pending_zoom_frame(&view, 1.0, rect).is_none());
        raster.requested_picture = Some(key.clone());
        raster.take_picture(&ctx, ColorImage::filled([100, 80], egui::Color32::BLUE),
            CANVAS_FILTER, key, Some(area));
        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(regions_cover(rect, &exact) && fallback.is_empty());
        assert!(raster.pending_zoom_frame(&view, 1.0, rect).is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zoom_out_fills_the_exposed_area_with_an_older_wide_picture() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("zoom out", Size::new(100.0, 80.0));
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let wide = View { zoom: 1.0, origin: rect.center() };
        let mut raster = Raster { strict_sharp: true, turns: Some(&TURNS), ..Default::default() };
        let (wide_id, _) = pass(&ctx, &mut raster, &doc, &wide, rect, 0.0);
        raster.strict_frame(&wide, 1.0, rect);

        let mut close = wide;
        close.zoom_at(rect.center(), 2.0);
        let mut key = raster.requested_picture.clone().expect("wide request");
        key.zoom = close.zoom;
        raster.take_picture(
            &ctx,
            ColorImage::filled([100, 80], egui::Color32::BLUE),
            CANVAS_FILTER,
            key.clone(),
            Some(close.visible_page_rect(rect)),
        );
        raster.requested_picture = Some(key.clone());
        let (close_regions, _) = raster.strict_frame(&close, 1.0, rect);
        let close_id = close_regions[0].0;

        let mut returning = close;
        returning.zoom_at(rect.center(), 0.75);
        key.zoom = returning.zoom;
        raster.requested_picture = Some(key.clone());
        let (exact, fallback) = raster.strict_frame(&returning, 1.0, rect);
        assert!(exact.is_empty(), "a different scale still needs an exact render");
        let nearest = fallback.iter().find(|(id, _)| *id == close_id).expect("last frame");
        assert!(!nearest.1.contains_rect(rect));
        assert!(fallback.iter().any(|(id, _)| *id == wide_id));
        assert!(regions_cover(rect, &fallback), "the exposed paper still shows its previous pixels");

        raster.requested_picture = Some(Key { proof: !key.proof, ..key });
        let (_, fallback) = raster.strict_frame(&returning, 1.0, rect);
        assert!(fallback.is_empty(), "a different proof mode cannot supply a fallback");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn cancelled_zoom_keeps_only_ready_fragments_above_the_old_picture() {
        let ctx = Context::default();
        let doc = Document::new("zoom fragments", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut view = View::default();
        let mut raster = Raster { strict_sharp: true, ..Default::default() };
        let (old, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        raster.strict_frame(&view, 1.0, rect);

        let anchor = rect.center();
        view.zoom_at(anchor, 2.0);
        let mut job_key = raster.requested_picture.clone().expect("request");
        job_key.zoom = view.zoom;
        let size = job_key.size;
        let area = view.visible_page_rect(rect);
        let texture = ctx.load_texture("partial zoom",
            ColorImage::filled([size.0 as usize, size.1 as usize], egui::Color32::TRANSPARENT),
            CANVAS_FILTER);
        let tex = texture.id();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(None).expect("receiver");
        raster.job = Some(Job {
            pan_parts: None,
            key: job_key.clone(), page_rect: Some(area), rx, bands: None,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            incoming: Some(texture), arrived: vec![[0, 0, size.0 / 2, size.1]],
            approximate: Some([size.0 / 2, 0, size.0, size.1]), pan_viewport_ready: None,
            size, filter: CANVAS_FILTER, fine: false,
        });
        view.zoom_at(anchor, 2.0);
        job_key.zoom = view.zoom;
        raster.requested_picture = Some(job_key);
        assert!(!raster.poll_job(&ctx));

        let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert!(fallback.iter().any(|&(id, at)| id == old && at.contains_rect(rect)));
        let at = view.rect_to_screen(area);
        let ready = Rect::from_min_max(at.min, egui::pos2(at.center().x, at.bottom()));
        assert_eq!(raster.zoom_band_fallbacks(view).collect::<Vec<_>>(), vec![(tex, at, ready)]);
        assert!(!crate::canvas::outside(rect, &[ready]).is_empty());

        raster.requested_picture.as_mut().expect("request").revision += 1;
        raster.strict_frame(&view, 1.0, rect);
        assert!(raster.zoom_band_fallbacks(view).next().is_none());
        assert!(raster.zoom_bands.is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_same_scale_pan_stops_using_the_previous_zoom_picture() {
        let ctx = Context::default();
        let doc = Document::new("pan after zoom", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        for delta in [egui::vec2(24.0, 0.0), egui::vec2(0.0, 24.0)] {
            let mut view = View::default();
            let mut raster = Raster { strict_sharp: true, ..Default::default() };
            pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
            raster.strict_frame(&view, 1.0, rect);
            view.zoom_at(rect.center(), 2.0);
            raster.requested_picture.as_mut().expect("request").zoom = view.zoom;
            assert!(!raster.strict_frame(&view, 1.0, rect).1.is_empty());
            view.pan(delta);
            assert!(raster.strict_frame(&view, 1.0, rect).1.is_empty());
            assert!(raster.strict_frame(&view, 1.0, rect).1.is_empty());
            view.zoom_at(rect.center(), 2.0);
            raster.requested_picture.as_mut().expect("request").zoom = view.zoom;
            assert!(!raster.strict_frame(&view, 1.0, rect).1.is_empty());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zooming_out_shows_adjacent_crops_on_one_grid() {
        for ppp in [1.0, 1.25] {
            let view = View { zoom: 35.17845, origin: egui::pos2(100.5 / ppp, 6222.5 / ppp) };
            let scale = f64::from(view.zoom * ppp);
            let tile = |x: f64, y: f64| place_on_grid(&view,
                tracedraw_core::geometry::Rect::new(x / scale, (y - 256.0) / scale,
                    (x + 256.0) / scale, y / scale), (256, 256), ppp);
            let upper = tile(-128.0, 6350.0);
            assert_eq!(upper.bottom(), tile(-128.0, 6094.0).top());
            assert_eq!(upper.right(), tile(128.0, 6350.0).left());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn sharp_placement_rejects_stale_scale_revision_and_quality() {
        let ctx = Context::default();
        let doc = Document::new("sharp", Size::new(100.0, 50.0));
        let view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut raster = Raster::default();
        pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let key = raster.key.expect("picture");
        let page = raster.page_rect.expect("page area");
        let mut shifted = view;
        shifted.pan(egui::vec2(0.4, 0.6));
        let at = exact_placement(&key, &key, page, &shifted, 1.0).expect("shifted");
        assert_eq!(at.min, egui::pos2(0.0, 1.0));
        assert!(exact_placement(&key, &key, page, &shifted, 1.25).is_none());
        shifted.zoom *= 1.01;
        assert!(exact_placement(&key, &key, page, &shifted, 1.0).is_none());
        let mut other = key.clone();
        other.revision += 1;
        assert!(exact_placement(&key, &other, page, &view, 1.0).is_none());
        other.revision = key.revision;
        other.draft = !key.draft;
        assert!(exact_placement(&key, &other, page, &view, 1.0).is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_failed_render_does_not_relabel_the_previous_texture() {
        let ctx = Context::default();
        let doc = Document::new("failed", Size::new(100.0, 50.0));
        let view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut raster = Raster::default();
        let (tex, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let old = raster.key.clone().expect("picture");
        let mut failed = old.clone();
        failed.zoom *= 2.0;
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(None).expect("receiver");
        raster.job = Some(Job {
            pan_parts: None,
            fine: false,
            key: failed.clone(), page_rect: raster.page_rect, rx, bands: None,
            cancel: Default::default(), incoming: None, arrived: Vec::new(), approximate: None,
            pan_viewport_ready: None,
            size: failed.size, filter: TextureOptions::LINEAR,
        });
        assert!(!raster.poll_job(&ctx));
        assert!(raster.key.as_ref() == Some(&old));
        assert!(raster.failed_key.as_ref() == Some(&failed));
        assert_eq!(raster.texture.as_ref().map(|t| t.id()), Some(tex));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn visited_pan_regions_restore_without_rendering_in_both_axes() {
        let ctx = Context::default();
        let doc = Document::new("regions", Size::new(100.0, 50.0));
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        let sheet = fixed_pan_sheet_rect(viewport, 1.0, 512, 0).expect("sheet");
        let mut raster = Raster {
            fixed_pan_sheet: true,
            cache_pan_regions: true,
            main_viewport: Some(viewport),
            ..Default::default()
        };
        let a = View::default();
        let (a_tex, _) = pass(&ctx, &mut raster, &doc, &a, sheet, 0.0);
        for (i, delta) in [egui::vec2(420.0, 0.0), egui::vec2(0.0, 380.0)].into_iter().enumerate() {
            let mut b = a;
            b.pan(delta);
            raster.last_seconds = 0.0;
            let time = 1.0 + i as f64;
            // A newly exposed area is asynchronous. During this first
            // visit the previous texture may still be presented, or the
            // viewport may have moved entirely off it.
            let start = std::time::Instant::now();
            let (b_tex, b_at) = loop {
                let now = time + start.elapsed().as_secs_f64();
                let mut picture = None;
                let input = egui::RawInput { time: Some(now), ..Default::default() };
                let _ = test_frame(&ctx, input, |ui| {
                    picture = raster.texture(ui.ctx(), &doc, doc.pages[0].id, &b, sheet,
                        None, 1, false, false, false, false, None, None);
                });
                if !raster.drawing() {
                    if let Some(ready) = picture {
                        break ready;
                    }
                }
                assert!(start.elapsed().as_secs() < 10, "pan did not settle at {delta:?}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            assert!(b_at.contains_rect(viewport));
            assert_ne!(b_tex, a_tex);
            let renders = raster.render_count();
            let ((restored, at), mut delta) = pass_with_delta(
                &ctx, &mut raster, &doc, &a, sheet, time + start.elapsed().as_secs_f64() + 0.01,
            );
            let uploads = delta.set.len();
            delta.clear();
            assert_eq!(uploads, 0, "a resident return must not upload a picture");
            assert_eq!(restored, a_tex);
            assert_eq!(raster.render_count(), renders);
            assert!(at.contains_rect(viewport));
        }
        raster.invalidate();
        assert!(raster.pan_regions.is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn fixed_pan_sheet_spends_its_budget_only_on_screen_reserves() {
        for ppp in [1.0, 1.5] {
            let viewport = Rect::from_min_size(
                egui::pos2(0.25, 0.125),
                egui::vec2(2400.0 / ppp, 1350.0 / ppp),
            );
            let margin = (24.0 * ppp).round() as u32;
            let sheet = fixed_pan_sheet_rect(viewport, ppp, 4096, margin).expect("sheet");
            assert!(sheet.contains_rect(viewport));
            let snapped = whole_device_pixels(sheet, ppp);
            let w = (snapped.width() * ppp).round() as usize + 2 * margin as usize;
            let h = (snapped.height() * ppp).round() as usize + 2 * margin as usize;
            assert!(w <= 3072 && h <= 3072);
            assert!(w * h <= PAN_PATCH_PIXELS);
        }
        let too_large = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(2960.0, 2940.0));
        assert!(fixed_pan_sheet_rect(too_large, 1.0, 4096, 24).is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn diagonal_underlay_pan_replaces_clipped_edges_without_double_blending() {
        use tracedraw_core::geometry::Rect as R;
        let mut doc = Document::new("underlay", Size::new(200., 200.));
        let page = doc.pages[0].id;
        let mut shape = tracedraw_core::Shape::new(ShapeId(100), tracedraw_core::ShapeKind::Rect {
            rect: R::new(0., 0., 200., 200.), radius: 0., corners: None,
        });
        shape.stroke = None;
        shape.fill = tracedraw_core::Fill::Solid(tracedraw_core::Color::rgb8(20, 90, 200));
        shape.opacity = 0.5;
        doc.pages[0].layers[0].shapes.push(shape);
        let mut opts = RenderOptions {
            width: 128, height: 96, paper: false,
            view: ViewTransform { zoom: 1., origin_x: -32., origin_y: 144., stretch_y: 1. },
            ..Default::default()
        };
        let mut old = to_image(&render_page(&doc, page, &opts).unwrap(), None);
        // Exaggerate the old edge error so even a single copied fringe pixel fails.
        for (i, pixel) in old.pixels.iter_mut().enumerate() {
            if i % 128 < 2 || i / 128 < 2 {
                *pixel = egui::Color32::RED;
            }
        }
        opts.view.origin_x += 16.;
        opts.view.origin_y += 8.;
        let expected = to_image(&render_page(&doc, page, &opts).unwrap(), None);
        assert!((1..255).contains(&expected.pixels[0].a()));
        let schedule = PanSchedule { visible: None, reserve_direction: egui::Vec2::ZERO, underlay: true };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let result = pan_picture_phased(
            &doc, page, &opts, &old, R::new(32., 48., 160., 144.), None, &cancel, None,
            schedule, |_, _| {}, |_, _, _| false,
        );
        let Some(PanPicture::Whole(image)) = result else { panic!("expected completed strips") };
        assert!(image.pixels == expected.pixels);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pan_patches_keep_a_bitmap_visible_past_the_a4_paper() {
        use tracedraw_core::{Shape, ShapeKind};

        let mut doc = Document::new("pan", Size::new(210.0, 297.0));
        let page = doc.pages[0].id;
        let layer = doc.pages[0].layers[0].id;
        let mut bitmap = tiny_skia::Pixmap::new(4, 4).expect("bitmap");
        bitmap.fill(tiny_skia::Color::from_rgba8(20, 120, 220, 255));
        let png = bitmap.encode_png().expect("png").into();
        let shape = Shape::new(
            ShapeId(100),
            ShapeKind::Bitmap {
                rect: tracedraw_core::geometry::Rect::new(-1000.0, -1000.0, 3000.0, 3000.0),
                width_px: 4,
                height_px: 4,
                png,
                fx: None,
            },
        );
        doc.layer_mut(layer).expect("layer").shapes.push(shape);
        let opts = RenderOptions {
            width: 128,
            height: 96,
            view: ViewTransform { zoom: 1.0, origin_x: -160.0, origin_y: 160.0, stretch_y: 1.0 },
            paper: true,
            ..Default::default()
        };
        let old = to_image(&render_page(&doc, page, &opts).expect("initial picture"), None);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        for dx in [-32.0, 32.0] {
            let mut moved = opts.clone();
            moved.view.origin_x += dx;
            let expected = to_image(&render_page(&doc, page, &moved).expect("full picture"), None);
            let patched = pan_picture(
                &doc,
                page,
                &moved,
                &old,
                tracedraw_core::geometry::Rect::new(160.0, 64.0, 288.0, 160.0),
                None,
                &cancel,
                None,
                Some([0, 0, 128, 96]),
                |_, _| {},
            )
            .expect("exact patches");
            assert_eq!(patched.pixels, expected.pixels);
            assert_eq!(patched.pixels[48 * 128 + 120], egui::Color32::from_rgb(20, 120, 220));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn whole_pan_page_respects_texture_and_memory_limits() {
        let canvas = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100.0, 550.0));
        let page = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(6728.0, 4112.0));
        assert_eq!(whole_pan_page_rect(page, canvas, 1.25, 16384), Some(page));
        assert!(whole_pan_page_rect(page, canvas, 1.25, 8192).is_none());
        assert!(whole_pan_page_rect(page, canvas, 2.0, 16384).is_none());
        assert!(whole_pan_page_rect(page, canvas.translate(egui::vec2(-1.0, 0.0)), 1.25, 16384).is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn fixed_pan_sheet_prefetches_near_edge_without_replacing_visible_picture() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("sheet", Size::new(100.0, 50.0));
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        let sheet = fixed_pan_sheet_rect(viewport, 1.0, 512, 0).expect("sheet");
        assert!(sheet.width() <= 510.0 && sheet.height() <= 510.0);
        let mut raster = Raster {
            turns: Some(&TURNS),
            fixed_pan_sheet: true,
            main_viewport: Some(viewport),
            threaded: true,
            ..Default::default()
        };
        let mut view = View::default();
        let (tex, _) = pass(&ctx, &mut raster, &doc, &view, sheet, 0.0);
        let hold = std::sync::Arc::new(std::sync::Mutex::new(()));
        raster.hold = Some(hold.clone());
        let _held = hold.lock().expect("hold render");
        view.pan(egui::vec2(31.25, -10.25));
        let (moved, at) = pass(&ctx, &mut raster, &doc, &view, sheet, 0.02);
        assert_eq!(moved, tex);
        assert_eq!(raster.render_count(), 1);
        assert!(at.contains_rect(viewport));
        assert!(at.left().fract().abs() < 0.001);
        view.pan(egui::vec2(30.0, 0.0));
        let (shown, at) = pass(&ctx, &mut raster, &doc, &view, sheet, 0.04);
        assert_eq!(raster.render_count(), 2);
        assert_eq!(shown, tex);
        assert!(at.contains_rect(viewport));
        view.pan(egui::vec2(10.0, 0.0));
        let (shown, at) = pass(&ctx, &mut raster, &doc, &view, sheet, 0.06);
        assert_eq!(shown, tex);
        assert!(at.contains_rect(viewport));
        assert_eq!(raster.render_count(), 2);
    }

    #[test]
    fn pan_lead_extends_only_one_edge_and_switches_on_reversal() {
        let mut raster = Raster::default();
        let mut view = View::default();
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        let base = raster.pan_render_rect(&view, viewport, 20.0, 40.0, 0.0);
        view.pan(egui::vec2(12.0, 0.0));
        let forward = raster.pan_render_rect(&view, viewport, 20.0, 40.0, 0.016);
        assert_eq!(forward.right(), base.right());
        assert_eq!(forward.left(), viewport.left() - 40.0);
        assert!(forward.contains_rect(viewport));
        assert!(forward.left() < base.left());
        assert_eq!(raster.pan_render_rect(&view, viewport, 20.0, 40.0, 0.032), forward);
        view.pan(egui::vec2(-12.0, 0.0));
        let reverse = raster.pan_render_rect(&view, viewport, 20.0, 40.0, 0.048);
        assert!(reverse.right() > base.right());
        view.zoom *= 1.1;
        assert_eq!(raster.pan_render_rect(&view, viewport, 20.0, 40.0, 0.064), base);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn exact_pan_reuses_the_resident_overlap_and_uploads_only_the_edge() {
        use tracedraw_core::geometry::{Rect as PageRect, Size};
        let ctx = Context::default();
        let doc = Document::new("pan edge", Size::new(8.0, 6.0));
        let page = doc.pages[0].id;
        let wanted = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(8.0, 6.0));
        let mut raster = Raster { strict_sharp: true, main_viewport: Some(wanted), ..Default::default() };
        let key = Key {
            revision: 0, page, zoom: 1.0, ppp: 1.0, offset: egui::Vec2::ZERO, size: (8, 6),
            draft: false, quality: ViewQuality::default(), preview: None, wireframe: false, simulate_overprints: false,
            complex_effects: true, proof: false, focus: None, pixels: None,
        };
        let old = PageRect::new(0.0, 0.0, 8.0, 6.0);
        let next = PageRect::new(2.0, 0.0, 10.0, 6.0);
        let _ = crate::raster::test_frame(&ctx, egui::RawInput::default(), |_| {
            raster.accept_picture(&ctx, ColorImage::filled([8, 6], egui::Color32::GREEN),
                TextureOptions::LINEAR, key.clone(), Some(old), None, true);
        });
        let base = raster.texture.as_ref().expect("base").id();
        let out = crate::raster::test_frame(&ctx, egui::RawInput::default(), |_| {
            let image = ColorImage::filled([8, 6], egui::Color32::GREEN);
            assert!(raster.accept_pan_viewport_shared(
                &ctx, image, TextureOptions::LINEAR, &key, next, [0, 0, 6, 6], 1.0,
            ).is_ok());
        });
        let frame = raster.composite_pan.as_ref().expect("view composed of old and new pixels");
        assert_eq!(frame.pieces.len(), 2);
        assert_eq!(frame.pieces[0].texture.id(), base);
        assert!(!out.textures_delta.set.iter().any(|(id, _)| *id == base));
        let old_view = View { zoom: 1.0, origin: egui::pos2(0.0, 6.0), ..View::default() };
        assert_eq!(raster.ready_exact_pan(&key, &old_view, 1.0, wanted), Some((base, wanted)));
        let edge = frame.pieces[1].texture.id();
        let delta = out.textures_delta.set.get(&edge).and_then(|d| d.first()).expect("new edge upload");
        assert_eq!(delta.image.size(), [2, 6]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_progressive_pan_reuses_a_quarter_sheet() {
        use tracedraw_core::geometry::Rect as R;
        let doc = Document::new("pan", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let old = ColorImage::filled([64, 64], egui::Color32::RED);
        let opts = RenderOptions {
            width: 64, height: 64,
            view: ViewTransform { zoom: 1.0, origin_x: 48.0, origin_y: 64.0, stretch_y: 1.0 },
            ..Default::default()
        };
        let rect = R::new(0.0, 0.0, 64.0, 64.0);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        assert!(pan_picture(&doc, page, &opts, &old, rect, None, &cancel,
            None, None, |_, _| {}).is_none());
        let image = pan_picture(&doc, page, &opts, &old, rect, None, &cancel,
            None, Some([0, 0, 64, 64]), |_, _| {}).expect("progressive overlap");
        for row in image.pixels.chunks_exact(64) {
            assert!(row[..48].iter().all(|p| *p == egui::Color32::TRANSPARENT));
            assert!(row[48..].iter().all(|p| *p == egui::Color32::RED));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_close_up_move_uses_one_compact_patch_or_falls_back() {
        use tracedraw_core::geometry::Rect as R;
        let doc = Document::new("close move", Size::new(100., 100.));
        let page = doc.pages[0].id;
        let opts = RenderOptions {
            width: 100, height: 100,
            view: ViewTransform { zoom: 1., origin_x: 0., origin_y: 100., stretch_y: 1. },
            ..Default::default()
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let draw = |damage| move_patches(&doc, page, &opts, damage, None, &cancel, None);
        let first = R::new(10., 20., 80., 53.);
        let patches = draw([first, R::new(12., 22., 82., 55.)]).unwrap();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].pixels.size, [80, 43]);
        let large = [first, R::new(0., 0., 95., 95.)];
        assert!(draw(large).is_none());
        assert!(!disjoint_move_areas(&opts, large).unwrap().is_empty());
        let distant = [R::new(0., 0., 35., 35.), R::new(65., 65., 100., 100.)];
        assert_eq!(draw(distant).unwrap().len(), 2);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_small_translation_patch_matches_a_full_render() {
        use tracedraw_core::{Color, Fill, Shape, ShapeKind};
        use tracedraw_core::geometry::Rect as R;
        let mut old = Document::new("move", Size::new(100.0, 100.0));
        let page = old.pages[0].id;
        let id = ShapeId(42);
        let mut shape = Shape::new(id, ShapeKind::Rect {
            rect: R::new(10.0, 20.0, 17.0, 25.0),
            radius: 0.0,
            corners: None,
        });
        shape.fill = Fill::Solid(Color::Gray { v: 0.2 });
        shape.stroke = None;
        old.pages[0].layers[0].shapes.push(shape);
        let opts = RenderOptions {
            width: 100, height: 100,
            view: ViewTransform { zoom: 1.0, origin_x: 0.0, origin_y: 100.0, stretch_y: 1.0 },
            ..Default::default()
        };
        let pixels = to_image(&tracedraw_render::render_page(&old, page, &opts).unwrap(), None);
        let transform = Affine::translate((1.0, 0.0));
        let mut new = old.clone();
        new.pages[0].layers[0].shapes[0].transform_by(transform);
        let damage = translation_damage_with(&old, &new, page, id, transform, false).unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let patches = move_patches(&new, page, &opts, damage, None, &cancel, None).unwrap();
        assert!(!patches.is_empty());
        let mut patched = pixels;
        apply_move_patches(&mut patched, &patches).expect("move patches");
        let full = to_image(&tracedraw_render::render_page(&new, page, &opts).unwrap(), None);
        assert_eq!(patched.pixels, full.pixels);
        new.pages[0].layers[0].shapes[0].opacity = 0.5;
        assert!(translation_damage_with(&old, &new, page, id, transform, false).is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_finished_move_updates_only_its_original_texture_and_republishes_the_seed() {
        use tracedraw_core::geometry::Rect as R;
        let ctx = Context::default();
        let doc = Document::new("move", Size::new(100.0, 80.0));
        let view = View::default();
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut raster = Raster { main_viewport: Some(viewport), ..Default::default() };
        let (texture, _) = pass(&ctx, &mut raster, &doc, &view, viewport, 0.0);
        let old = raster.key.clone().expect("base picture");
        let area: R = raster.page_rect.expect("picture rectangle");
        let mut requested = old.clone();
        requested.revision += 1;
        raster.requested_picture = Some(requested.clone());
        let mut updated = ColorImage::filled([old.size.0 as usize, old.size.1 as usize], egui::Color32::WHITE);
        let patch = || MovePatch { at: [5, 7], pixels: ColorImage::filled([2, 3], egui::Color32::BLACK) };
        apply_move_patches(&mut updated, &[patch()]).expect("patch in bounds");
        let pixels = std::sync::Arc::new(updated);
        let result = |texture| MovedPicture {
            base: MoveBase { key: old.clone(), texture, rect: area, stable_pan: false },
            pixels: pixels.clone(),
            patches: vec![patch()],
        };
        let output = crate::raster::test_frame(&ctx, egui::RawInput::default(), |_| {
            assert!(!raster.accept_moved_picture(result(TextureId::User(42)),
                TextureOptions::LINEAR, requested.clone()));
            assert_eq!(raster.key.as_ref(), Some(&old));
            assert!(raster.accept_moved_picture(result(texture),
                TextureOptions::LINEAR, requested.clone()));
        });
        let updates: Vec<_> = output
            .textures_delta
            .set
            .get(&texture)
            .expect("updates for the original texture")
            .iter()
            .map(|delta| delta.pos)
            .collect();
        assert_eq!(updates, [Some([5, 7])]);
        assert_eq!(raster.key.as_ref(), Some(&requested));
        assert_eq!(raster.texture.as_ref().map(TextureHandle::id), Some(texture));
        let (seed, _) = raster.pan_pixels.as_ref().expect("current CPU seed");
        assert!(std::sync::Arc::ptr_eq(seed, &pixels));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn moving_an_object_can_patch_the_exact_cropped_viewport() {
        let ctx = Context::default();
        let doc = Document::new("cropped move", Size::new(100.0, 80.0));
        let view = View { zoom: 1.0, origin: egui::pos2(0.0, 80.0) };
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let wanted = Rect::from_min_max(egui::pos2(10.0, 10.0), egui::pos2(90.0, 70.0));
        let mut raster = Raster { strict_sharp: true, main_viewport: Some(wanted), ..Default::default() };
        pass(&ctx, &mut raster, &doc, &view, screen, 0.0);
        let full = raster.key.clone().expect("full key");
        let full_area = raster.page_rect.expect("full area");
        let [x, y] = [
            ((wanted.left() - view.rect_to_screen(full_area).left()).round()) as u32,
            ((wanted.top() - view.rect_to_screen(full_area).top()).round()) as u32,
        ];
        let (cropped, area) = pan_viewport_geometry(&full, full_area, [x, y, x + 80, y + 60], 1.0)
            .expect("valid cropped viewport");
        let initial = ColorImage::filled([80, 60], egui::Color32::WHITE);
        raster.accept_picture(&ctx, initial.clone(), CANVAS_FILTER, cropped, Some(area), None, true);
        raster.requested_picture = Some(full.clone());
        let (regions, _) = raster.strict_frame(&view, 1.0, wanted);
        let texture = raster.texture.as_ref().expect("viewport texture").id();
        assert_eq!(regions, [(texture, wanted)]);
        let mut request = full;
        request.revision += 1;
        raster.requested_picture = Some(request.clone());
        let base = raster.move_base_for(&request, &view, 1.0, full_area).expect("cropped move base");
        assert!(base.stable_pan);

        let (_, fallback) = {
            raster.retain_before_move_commit(request.revision - 1);
            raster.move_commit_revision = Some(request.revision);
            raster.strict_frame(&view, 1.0, wanted)
        };
        assert_eq!(fallback, [(texture, wanted)]);
        let mut image = initial;
        let patches = vec![
            MovePatch { at: [4, 8], pixels: ColorImage::filled([4, 5], egui::Color32::BLUE) },
            MovePatch { at: [38, 20], pixels: ColorImage::filled([4, 5], egui::Color32::RED) },
        ];
        apply_move_patches(&mut image, &patches).expect("valid patches");
        let pixels = std::sync::Arc::new(image);
        // Drain the initial upload so the new deltas describe only this move.
        let _ = crate::raster::test_frame(&ctx, egui::RawInput::default(), |_| {});
        assert!(raster.accept_moved_picture(
            MovedPicture { base, pixels: pixels.clone(), patches },
            CANVAS_FILTER,
            request.clone(),
        ));
        let frame = crate::raster::test_frame(&ctx, egui::RawInput::default(), |_| {});
        let updates: Vec<_> = frame.textures_delta.set.get(&texture).expect("existing texture")
            .iter().map(|delta| delta.pos).collect();
        assert_eq!(updates, [Some([4, 8]), Some([38, 20])]);
        assert_eq!(raster.ready_exact_pan(&request, &view, 1.0, wanted), Some((texture, wanted)));
        assert!(raster.pan_pixels.as_ref().is_some_and(|(seed, stable)|
            *stable && std::sync::Arc::ptr_eq(seed, &pixels)));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_diagonal_pan_paints_only_the_edges_and_copies_the_overlap() {
        use tracedraw_core::geometry::Rect as R;
        let doc = Document::new("pan", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let old = ColorImage::filled([64, 64], egui::Color32::RED);
        let opts = RenderOptions {
            width: 64,
            height: 64,
            view: ViewTransform { zoom: 1.0, origin_x: 12.0, origin_y: 56.0, stretch_y: 1.0 },
            ..Default::default()
        };
        let sent = std::cell::RefCell::new(Vec::new());
        let image = pan_picture(
            &doc, page, &opts, &old, R::new(0.0, 0.0, 64.0, 64.0), None,
            &std::sync::atomic::AtomicBool::new(false),
            None, None, |at, patch| sent.borrow_mut().push((at, patch)),
        ).expect("reuse");
        assert_eq!(sent.borrow().len(), 2);
        for ([x, y], patch) in sent.into_inner() {
            for (i, color) in patch.pixels.iter().enumerate() {
                let out = (y as usize + i / patch.size[0]) * 64 + x as usize + i % patch.size[0];
                assert_eq!(*color, image.pixels[out]);
            }
        }
        for y in 0..64 {
            for x in 0..64 {
                let expected = if x >= 12 && y < 56 {
                    egui::Color32::RED
                } else {
                    egui::Color32::TRANSPARENT
                };
                assert_eq!(image.pixels[y * 64 + x], expected);
            }
        }
    }

    /// A pan shows the last render moved into place at once, and renders
    /// the page anew once the view has rested; a zoom renders at once (on
    /// its thread), the old picture scaled into place meanwhile.
    #[test]
    fn a_moving_view_shows_the_last_render_until_it_rests() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let mut raster = Raster {
            turns: Some(&TURNS),
            ..Default::default()
        };
        let view = View::default();
        let (first, screen) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        assert_eq!(screen, rect);
        let key = raster.key.clone();
        // Panned 10 points right: the same texture, 10 points to the right,
        // nothing rendered.
        let mut moved = view;
        moved.pan(egui::vec2(10.0, 0.0));
        let (tex, screen) = pass(&ctx, &mut raster, &doc, &moved, rect, 0.01);
        assert_eq!(tex, first);
        assert_eq!(raster.key, key, "no new render yet");
        assert!((screen.min.x - 10.0).abs() < 1e-3, "{screen:?}");
        assert!(raster.settle.is_some());
        // The view rests: rendered anew for where it is now.
        let (_, screen) = pass(
            &ctx,
            &mut raster,
            &doc,
            &moved,
            rect,
            0.01 + SETTLE_SECONDS + 0.01,
        );
        assert_ne!(raster.key, key);
        assert_eq!(screen, rect);
        assert!(raster.settle.is_none());
        // Moving on at once re-arms the wait from the latest move.
        let mut again = moved;
        again.pan(egui::vec2(0.0, 5.0));
        let before = raster.key.clone();
        pass(&ctx, &mut raster, &doc, &again, rect, 1.0);
        pass(
            &ctx,
            &mut raster,
            &doc,
            &again,
            rect,
            1.0 + SETTLE_SECONDS / 2.0,
        );
        assert_eq!(raster.key, before);
        pass(
            &ctx,
            &mut raster,
            &doc,
            &again,
            rect,
            1.0 + SETTLE_SECONDS + 0.01,
        );
        assert_ne!(raster.key, before);
        // Zoomed: no wait for the view to rest. The render starts in the
        // same frame, on its thread, the old texture scaled about the page
        // meanwhile.
        let shown = raster.texture.as_ref().map(|t| t.id());
        let renders = raster.render_count();
        let mut zoomed = again;
        zoomed.zoom *= 2.0;
        let (tex, screen) = pass(&ctx, &mut raster, &doc, &zoomed, rect, 2.0);
        assert_eq!(Some(tex), shown);
        assert!((screen.width() - 640.0).abs() < 1e-3, "{screen:?}");
        assert_eq!(raster.render_count(), renders + 1, "rendered at once");
        assert!(raster.settle.is_none(), "no wait for the view to rest");
        assert!(raster.job.is_some(), "on its thread");
        let mut done = false;
        for i in 0..200 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let (_, screen) = pass(
                &ctx,
                &mut raster,
                &doc,
                &zoomed,
                rect,
                2.0 + 0.001 * i as f64,
            );
            if raster.picture_zoom() == Some(zoomed.zoom) {
                assert_eq!(screen, rect);
                done = true;
                break;
            }
        }
        assert!(done, "the zoomed picture came well before the view rested");
        assert_eq!(raster.render_count(), renders + 1);
    }

    /// Light zoom: a zoom shows the last picture scaled, renders nothing
    /// while the zoom goes on, and renders once when the view rests.
    #[test]
    fn light_zoom_renders_once_when_the_zoom_stops() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let mut raster = Raster {
            turns: Some(&TURNS),
            light_zoom: true,
            ..Default::default()
        };
        let mut view = View::default();
        let (first, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let renders = raster.render_count();
        // Ten steps of a zoom, a frame apart: the old picture, scaled.
        let mut t = 1.0;
        for _ in 0..10 {
            view.zoom *= 1.05;
            t += 1.0 / 60.0;
            let (tex, screen) = pass(&ctx, &mut raster, &doc, &view, rect, t);
            assert_eq!(tex, first);
            assert!(screen.width() > rect.width());
        }
        assert_eq!(raster.render_count(), renders, "nothing drawn meanwhile");
        assert!(raster.job.is_none());
        // Still within the wait after the last step.
        pass(
            &ctx,
            &mut raster,
            &doc,
            &view,
            rect,
            t + LIGHT_SETTLE_SECONDS / 2.0,
        );
        assert_eq!(raster.render_count(), renders);
        // Rested: launch exactly one render for the final zoom. Its
        // picture can arrive on a worker when the first render was slow.
        let mut t = t + LIGHT_SETTLE_SECONDS + 0.01;
        let (_, mut screen) = pass(&ctx, &mut raster, &doc, &view, rect, t);
        assert_eq!(raster.render_count(), renders + 1);
        for _ in 0..400 {
            if raster.picture_zoom() == Some(view.zoom) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            t += 0.005;
            screen = pass(&ctx, &mut raster, &doc, &view, rect, t).1;
        }
        assert_eq!(raster.render_count(), renders + 1);
        assert_eq!(raster.picture_zoom(), Some(view.zoom));
        assert_eq!(screen, rect);
    }

    /// PgUp/PgDn between quick pages of different sizes: the new page's
    /// picture comes in the same frame, with no frame of the last page
    /// moved into place nor of bare paper (#5113).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_quick_page_turned_to_is_drawn_in_the_same_frame() {
        let ctx = Context::default();
        let mut app = crate::app::App::headless();
        app.add_page();
        app.settings.page_size_all = false;
        let size = app.page_size();
        crate::ui::propbar::turn_pages(&mut app, size);
        app.canvas_rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        static TURNS: Turns = Turns::new();
        let mut raster = Raster {
            turns: Some(&TURNS),
            ..Default::default()
        };
        let draw = |app: &crate::app::App, raster: &mut Raster| {
            let mut picture = None;
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                picture = raster.texture(
                    ui.ctx(),
                    app.doc(),
                    app.page,
                    &app.view,
                    app.canvas_rect,
                    None,
                    app.engine.revision(),
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
            });
            full.textures_delta.clear();
            picture.map(|(texture, _)| texture)
        };
        app.goto_page(0);
        assert!(draw(&app, &mut raster).is_some());
        for page_index in [1, 0, 1] {
            raster.last_seconds = 0.0;
            app.goto_page(page_index);
            assert!(draw(&app, &mut raster).is_some(), "page {page_index} at once");
            assert_eq!(raster.key.as_ref().map(|key| key.page), Some(app.page));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_page_switch_leaves_the_canvas_free_while_the_new_page_renders() {
        let ctx = Context::default();
        let mut app = crate::app::App::headless();
        app.add_page();
        app.settings.page_size_all = false;
        let size = app.page_size();
        crate::ui::propbar::turn_pages(&mut app, size);
        assert_ne!(app.doc().pages[0].size, app.doc().pages[1].size);
        app.canvas_rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));

        static TURNS: Turns = Turns::new();
        let mut raster = Raster {
            turns: Some(&TURNS),
            always_slow: true,
            ..Default::default()
        };
        let draw = |app: &crate::app::App, raster: &mut Raster| {
            let mut picture = None;
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                picture = raster.texture(
                    ui.ctx(),
                    app.doc(),
                    app.page,
                    &app.view,
                    app.canvas_rect,
                    None,
                    app.engine.revision(),
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
            });
            full.textures_delta.clear();
            picture.map(|(texture, _)| texture)
        };
        app.goto_page(0);
        let mut previous = draw(&app, &mut raster).expect("initial page picture");
        let hold = std::sync::Arc::new(std::sync::Mutex::new(()));
        raster.hold_renders(hold.clone());

        for page_index in [1, 0] {
            let held = hold.lock().expect("render lock");
            app.goto_page(page_index);
            for _ in 0..2 {
                assert_eq!(draw(&app, &mut raster), None, "paper only while waiting");
            }
            let job = raster.job.as_ref().expect("background render");
            assert_eq!(job.key.page, app.page);
            assert!(job.fine);
            assert!(job.bands.is_none());
            drop(held);

            let deadline = web_time::Instant::now() + std::time::Duration::from_secs(5);
            let current = loop {
                if let Some(texture) = draw(&app, &mut raster) {
                    break texture;
                }
                assert!(web_time::Instant::now() < deadline, "render did not finish");
                std::thread::sleep(std::time::Duration::from_millis(1));
            };
            assert_ne!(previous, current);
            assert_eq!(raster.key.as_ref().map(|key| key.page), Some(app.page));
            previous = current;
        }
    }

    /// A slow page is drawn on a thread of its own: the frame that asks
    /// for it returns at once with the last picture moved into place, and
    /// the new picture is taken once it is ready (#345).
    #[test]
    fn a_slow_page_is_drawn_on_its_own_thread() {
        // Turns of its own: the program's are shared with the other tests
        // running at the same time, whose jobs could keep it waiting.
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let mut raster = Raster {
            turns: Some(&TURNS),
            ..Default::default()
        };
        let view = View::default();
        let (first, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let key = raster.key.clone();
        // Taken for slow: the next render runs on a thread. Panned, so the
        // render waits for the view to rest first (a zoom would not).
        raster.last_seconds = 1.0;
        let mut zoomed = view;
        zoomed.pan(egui::vec2(40.0, 0.0));
        let t = SETTLE_SECONDS + 0.01;
        pass(&ctx, &mut raster, &doc, &zoomed, rect, 0.0);
        let (mut tex, mut screen) = pass(&ctx, &mut raster, &doc, &zoomed, rect, t);
        for _ in 0..500 {
            if raster.job.is_some() {
                break;
            }
            assert_eq!(tex, first, "the old picture shows while waiting");
            std::thread::sleep(std::time::Duration::from_millis(10));
            (tex, screen) = pass(&ctx, &mut raster, &doc, &zoomed, rect, t);
        }
        assert_eq!(tex, first);
        assert!(raster.job.is_some(), "drawn on its thread");
        assert_eq!(raster.key, key, "the old picture shows meanwhile");
        assert!((screen.min.x - 40.0).abs() < 1e-3, "{screen:?}");
        // Ready a moment later: taken, for the view asked for.
        let mut done = false;
        for i in 0..200 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            let (_, screen) = pass(&ctx, &mut raster, &doc, &zoomed, rect, t + 0.01 * i as f64);
            if raster.job.is_none() && raster.key != key {
                assert_eq!(screen, rect);
                done = true;
                break;
            }
        }
        assert!(done, "the picture from the thread was taken");
        assert!(raster.last_seconds < 1.0, "its time measured");
    }

    /// #3562: a change to the drawing is not laid over the last picture
    /// a band at a time: the bands showed the drawing before and after
    /// the change at once, cut along their edges (a shadow being dragged
    /// flickered in pieces). A zoom of the same revision can show bands.
    #[test]
    fn a_change_comes_whole_but_zoom_of_the_same_revision_shows_bands() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let mut raster = Raster {
            turns: Some(&TURNS),
            threaded: true,
            ..Default::default()
        };
        let mut pass = |raster: &mut Raster, revision: u64, zoom: f32, time: f64| {
            let view = View {
                zoom,
                origin: egui::pos2(0.0, 400.0),
            };
            let input = egui::RawInput {
                time: Some(time),
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| {
                raster.texture(
                    ui.ctx(),
                    &doc,
                    page,
                    &view,
                    rect,
                    None,
                    revision,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
            });
            full.textures_delta.clear();
        };
        let wait = |raster: &mut Raster, pass: &mut dyn FnMut(&mut Raster)| {
            for _ in 0..500 {
                if raster.job.is_none() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
                pass(raster);
            }
            panic!("the render ends");
        };
        pass(&mut raster, 1, 40.0, 0.0);
        pass(&mut raster, 2, 40.0, 0.1);
        let job = raster.job.as_ref().expect("on its thread");
        assert!(job.bands.is_none(), "a change comes whole");
        wait(&mut raster, &mut |r| pass(r, 2, 40.0, 0.2));
        // The same drawing at another zoom, once the view rests.
        let mut t = 1.0;
        while raster.job.is_none() && t < 100.0 {
            pass(&mut raster, 2, 60.0, t);
            t += 1.0;
        }
        let job = raster.job.as_ref().expect("the new zoom on its thread");
        assert!(job.bands.is_some(), "the same drawing sharpens in bands");
        wait(&mut raster, &mut |r| pass(r, 2, 60.0, 200.0));
    }

    /// #3440: every picture after the first is drawn on its thread, as
    /// the program does: a change shows the last picture meanwhile, and
    /// once the changes stop the picture is of the latest one, never of
    /// one before it. The Pixels view goes the same way.
    #[test]
    fn every_change_draws_on_a_thread_and_ends_on_the_latest() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let view = View {
            zoom: 40.0,
            origin: egui::pos2(0.0, 400.0),
        };
        let mut raster = Raster {
            turns: Some(&TURNS),
            threaded: true,
            ..Default::default()
        };
        let mut pass_at = |raster: &mut Raster, revision: u64, dpi: Option<f64>| {
            let mut out = None;
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                out = raster.texture(
                    ui.ctx(),
                    &doc,
                    page,
                    &view,
                    rect,
                    None,
                    revision,
                    false,
                    false,
                    false,
                    false,
                    None,
                    dpi,
                );
            });
            full.textures_delta.clear();
            out.expect("texture")
        };
        pass_at(&mut raster, 1, None);
        assert!(raster.job.is_none(), "the first picture is drawn at once");
        assert_eq!(raster.key.as_ref().map(|k| k.revision), Some(1));
        // Changes one after another: each frame answers with the last
        // picture while the next is drawn on its thread.
        for revision in 2..=6 {
            let (_, at) = pass_at(&mut raster, revision, None);
            assert_eq!(at, rect);
            assert!(raster.job.is_some(), "revision {revision}: on its thread");
            assert_ne!(raster.key.as_ref().map(|k| k.revision), Some(revision));
        }
        let mut settled = false;
        for _ in 0..500 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            pass_at(&mut raster, 6, None);
            if raster.job.is_none() && raster.key.as_ref().map(|k| k.revision) == Some(6) {
                settled = true;
                break;
            }
        }
        assert!(settled, "the picture of the latest change comes");
        // The Pixels view: drawn on its thread too, as blocks once there.
        let win = pixel_window(&view, rect, 96.0, 1.0).expect("window");
        pass_at(&mut raster, 6, Some(96.0));
        assert!(raster.job.is_some(), "the Pixels view on its thread");
        let mut there = None;
        for _ in 0..500 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let (_, at) = pass_at(&mut raster, 6, Some(96.0));
            if raster.job.is_none() && raster.key.as_ref().is_some_and(|k| k.pixels.is_some()) {
                there = Some(at);
                break;
            }
        }
        let at = there.expect("the Pixels view's picture comes");
        assert!((at.min - win.screen.min).length() < 1e-3, "{at:?} {:?}", win.screen);
        assert!((at.max - win.screen.max).length() < 1e-3, "{at:?} {:?}", win.screen);
        assert_eq!(
            raster.texture.as_ref().map(|t| t.size()),
            Some([win.w as usize, win.h as usize])
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn main_canvas_without_shared_snapshot_never_paints_a_cold_miss_inline() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("cold temporary page", Size::new(80.0, 50.0));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(240.0, 150.0));
        let view = View { zoom: 3.0, origin: egui::pos2(0.0, 150.0) };
        let mut raster = Raster {
            main_viewport: Some(screen),
            turns: Some(&TURNS),
            ..Default::default()
        };
        let turn = TURNS.take(true).expect("reserve worker");
        let _ = test_frame(&ctx, egui::RawInput::default(), |ui| {
            assert!(raster.texture(ui.ctx(), &doc, doc.pages[0].id, &view, screen,
                None, 1, false, false, true, false, None, None).is_none());
        });
        assert_eq!(raster.render_count(), 0);
        drop(turn);
        let _ = test_frame(&ctx, egui::RawInput::default(), |ui| {
            raster.texture(ui.ctx(), &doc, doc.pages[0].id, &view, screen,
                None, 1, false, false, true, false, None, None);
        });
        assert!(raster.job.is_some());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_cold_main_canvas_renders_its_first_picture_on_a_worker() {
        let ctx = Context::default();
        let doc = std::sync::Arc::new(Document::new("cold", Size::new(100.0, 50.0)));
        let page = doc.pages[0].id;
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        let view = View { zoom: 4.0, origin: egui::pos2(0.0, 200.0) };
        let hold = std::sync::Arc::new(std::sync::Mutex::new(()));
        let gate = hold.lock().unwrap();
        let mut raster = Raster {
            main_viewport: Some(screen),
            snapshot: Some(doc.clone()),
            hold: Some(hold.clone()),
            ..Default::default()
        };
        let mut frame = || {
            let mut picture = None;
            let _ = crate::raster::test_frame(&ctx, egui::RawInput::default(), |ui| {
                picture = raster.texture(ui.ctx(), &doc, page, &view, screen, None,
                    1, false, false, true, false, None, None);
            });
            picture
        };
        assert!(frame().is_none());
        drop(gate);
        for _ in 0..400 {
            if frame().is_some() { return; }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the first exact texture never arrived");
    }

    /// The whole page is drawn small once the picture has rested, on a
    /// thread and without counting as a render of the picture; it shows
    /// where the page is on screen at any zoom, only for the drawing as
    /// it is now, and is not drawn while the view keeps moving (#2048).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_whole_page_is_drawn_small_once_the_picture_rests() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let area = tracedraw_core::geometry::Rect::new(0.0, 0.0, 100.0, 50.0);
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let mut raster = Raster {
            turns: Some(&TURNS),
            ..Default::default()
        };
        // Where the pointer moves to in the next frame, if it does.
        let pointer = std::cell::Cell::new(None::<egui::Pos2>);
        // One frame: the picture, then the backdrop.
        let frame = |raster: &mut Raster, view: &View, revision: u64, time: f64| {
            let mut out = (None, None);
            let input = egui::RawInput {
                time: Some(time),
                events: pointer
                    .take()
                    .map(egui::Event::PointerMoved)
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| {
                let main = raster.texture(
                    ui.ctx(),
                    &doc,
                    page,
                    view,
                    rect,
                    None,
                    revision,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
                let back = raster.backdrop(
                    ui.ctx(),
                    &doc,
                    page,
                    area,
                    view,
                    rect,
                    revision,
                    false,
                    false,
                    false,
                    false,
                );
                out = (main, back);
            });
            full.textures_delta.clear();
            out
        };
        // Frames at rest until the backdrop of `revision` is there.
        let wait = |raster: &mut Raster, view: &View, revision: u64, from: f64| {
            for i in 0..400 {
                let (_, back) = frame(raster, view, revision, from + 0.001 * i as f64);
                if let Some(b) = back {
                    return b;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("the backdrop never came");
        };
        // Zoomed in on the middle of the page.
        let mut view = View::default();
        view.zoom = 16.0;
        // Moving every frame, for longer than the rest: no backdrop.
        let mut t = 0.0;
        for _ in 0..20 {
            view.pan(egui::vec2(1.0, 0.0));
            let (main, back) = frame(&mut raster, &view, 1, t);
            assert!(main.is_some());
            assert!(back.is_none());
            t += BACKDROP_REST / 10.0;
        }
        assert_eq!(raster.backdrops, 0, "none while the view moves");
        // At rest: not before the rest is over, then once.
        frame(&mut raster, &view, 1, 10.0);
        frame(&mut raster, &view, 1, 10.0 + SETTLE_SECONDS + 0.01);
        let rested = 10.0 + SETTLE_SECONDS + 0.02;
        frame(&mut raster, &view, 1, rested);
        frame(&mut raster, &view, 1, rested + BACKDROP_REST / 2.0);
        assert_eq!(raster.backdrops, 0, "not before the picture has rested");
        // Rested, but the pointer is moving over the page: not in such a
        // frame (the drawing is copied for the thread when it starts).
        for i in 0..10 {
            pointer.set(Some(egui::pos2(20.0 + 9.0 * i as f32, 30.0)));
            let t = rested + BACKDROP_REST + 0.01 + 0.016 * i as f64;
            frame(&mut raster, &view, 1, t);
        }
        assert_eq!(raster.backdrops, 0, "not while the pointer moves");
        let rested = rested + 1.0;
        let renders = raster.render_count();
        let (_, back) = frame(&mut raster, &view, 1, rested + BACKDROP_REST + 0.01);
        assert!(back.is_none(), "on its thread");
        assert_eq!(raster.backdrops, 1);
        let (tex, at) = wait(&mut raster, &view, 1, rested + BACKDROP_REST + 0.02);
        assert_eq!(raster.backdrops, 1);
        assert_eq!(raster.render_count(), renders, "no render of the picture");
        // The page, where it is on screen.
        let page_at = view.rect_to_screen(area);
        assert!((at.min - page_at.min).length() < 1e-2, "{at:?} {page_at:?}");
        assert!((at.max - page_at.max).length() < 1e-2, "{at:?} {page_at:?}");
        // Zoomed far out: the picture, scaled into place, covers a small
        // part of the page; the backdrop covers the page.
        let mut out = view;
        out.zoom_at(rect.center(), 1.0 / 16.0);
        let (main, back) = frame(&mut raster, &out, 1, 20.0);
        let (_, main_at) = main.expect("the last picture");
        let (back_tex, back_at) = back.expect("the backdrop");
        assert_eq!(back_tex, tex);
        let page_at = out.rect_to_screen(area);
        assert!(main_at.width() < page_at.width() / 4.0, "{main_at:?}");
        assert!((back_at.min - page_at.min).length() < 1e-2, "{back_at:?}");
        assert!((back_at.max - page_at.max).length() < 1e-2, "{back_at:?}");
        // The drawing changed: the old backdrop is not shown, and the new
        // one waits for the picture to rest again.
        let (_, back) = frame(&mut raster, &out, 2, 30.0);
        assert!(back.is_none(), "never the backdrop of an earlier state");
        assert_eq!(raster.backdrops, 1);
        for i in 0..400 {
            frame(&mut raster, &out, 2, 30.0 + 0.001 * i as f64);
            if !raster.drawing() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        frame(&mut raster, &out, 2, 31.0);
        frame(&mut raster, &out, 2, 31.0 + BACKDROP_REST + 0.01);
        wait(&mut raster, &out, 2, 31.0 + BACKDROP_REST + 0.02);
        assert_eq!(raster.backdrops, 2);
        assert!(raster.has_backdrop(2));
        // Dropped with the picture.
        raster.invalidate();
        assert!(!raster.has_backdrop(2));
    }

    /// The picture to show for a zoom (#3894): among the kept ones that
    /// cover what the window shows, the nearest in zoom.
    #[test]
    fn the_nearest_covering_level_is_shown() {
        use tracedraw_core::geometry::Rect as R;
        let visible = R::new(10.0, 10.0, 50.0, 40.0);
        let pictures = [
            (1.0, R::new(0.0, 0.0, 100.0, 100.0)),
            (2.0, R::new(5.0, 5.0, 60.0, 45.0)),
            (3.9, R::new(20.0, 20.0, 30.0, 30.0)),
        ];
        assert_eq!(nearest_level([(1.0, visible), (4.0, visible)], 2.0, visible), Some(1));
        assert_eq!(nearest_level([(f32::NAN, visible)], 2.0, visible), None);
        // 3.9 is nearest to 4 but shows too little; 2 covers it all.
        assert_eq!(nearest_level(pictures, 4.0, visible), Some(1));
        assert_eq!(nearest_level(pictures, 1.2, visible), Some(0));
        assert_eq!(nearest_level(pictures[2..].iter().copied(), 4.0, visible), None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zoom_prefers_a_closer_compatible_whole_view_only() {
        let ctx = Context::default();
        let doc = Document::new("zoom", Size::new(100.0, 50.0));
        let mut view = View::default();
        let wanted = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        let mut raster = Raster::default();
        pass(&ctx, &mut raster, &doc, &view, wanted, 0.0);
        let mut key = raster.key.clone().expect("picture");
        view.zoom *= 2.0;
        key.zoom = view.zoom;
        let mut near = key.clone();
        near.zoom *= 0.9;
        let texture = ctx.load_texture("near", ColorImage::filled([1, 1], egui::Color32::WHITE), CANVAS_FILTER);
        let id = texture.id();
        let area = view.visible_page_rect(wanted.expand(4.0));
        let level = raster.parked_texture(near, texture, area);
        raster.levels.push(level);
        let chosen = |r: &Raster, k: &Key| r.closer_zoom_picture(k, &view, wanted).map(|p| p.0);
        assert_eq!(chosen(&raster, &key), Some(id));
        assert!(raster.closer_zoom_picture(&key, &view, wanted.expand(8.0)).is_none());
        raster.strict_pan = true;
        assert_eq!(chosen(&raster, &key), None);
        raster.strict_pan = false;
        key.revision ^= 1;
        assert_eq!(chosen(&raster, &key), None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn same_scale_overlap_survives_a_covering_coarse_level() {
        use tracedraw_core::geometry::Rect as R;
        let ctx = Context::default();
        let doc = Document::new("overlap", Size::new(100.0, 50.0));
        let view = View::default();
        let canvas = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        let mut raster = Raster::default();
        let (sharp_tex, _) = pass(&ctx, &mut raster, &doc, &view, canvas, 0.0);
        let key = raster.key.clone().expect("first picture");
        let sharp = R::new(0.0, 0.0, 40.0, 30.0);
        let screen = view.rect_to_screen(R::new(20.0, 0.0, 60.0, 30.0));
        raster.page_rect = Some(sharp);
        let mut coarse = key.clone();
        coarse.zoom *= 0.5;
        let texture = ctx.load_texture(
            "coarse",
            ColorImage::filled([1, 1], egui::Color32::WHITE),
            TextureOptions::LINEAR,
        );
        let fallback = texture.id();
        let kept = raster.parked_texture(coarse, texture, R::new(0.0, 0.0, 100.0, 100.0));
        raster.levels.push(kept);
        assert_eq!(
            raster.shown_meanwhile(&view, screen).map(|(tex, _)| tex),
            Some(fallback),
        );
        assert_eq!(
            raster.sharp_overlap(&view, screen, fallback, key.page, key.revision),
            Some((sharp_tex, view.rect_to_screen(sharp))),
        );
        assert!(
            raster.sharp_overlap(&view, screen, fallback, key.page, key.revision ^ 1).is_none()
        );
        let distant = screen.translate(egui::vec2(1000.0, 0.0));
        assert!(
            raster.sharp_overlap(&view, distant, fallback, key.page, key.revision).is_none()
        );
    }

    /// Zoomed out and back (#3894): the picture of the first zoom is kept
    /// while the second is drawn, and coming back shows it at once, with
    /// no render; a change of the drawing drops what was kept.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn coming_back_to_a_zoom_shows_its_kept_picture_at_once() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let mut raster = Raster {
            turns: Some(&TURNS),
            ..Default::default()
        };
        let mut view = View::default();
        let mut t = 0.0;
        let mut until = |raster: &mut Raster, view: &View, zoom: f32| {
            for _ in 0..400 {
                t += 0.05;
                pass(&ctx, raster, &doc, view, rect, t);
                if raster.picture_zoom() == Some(zoom) && raster.job.is_none() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("no picture at zoom {zoom}");
        };
        let first = view.zoom;
        until(&mut raster, &view, first);
        let at = egui::pos2(160.0, 100.0);
        view.zoom_at(at, 0.5);
        let out = view.zoom;
        until(&mut raster, &view, out);
        assert_eq!(raster.levels.len(), 1, "the first zoom's picture is kept");
        let renders = raster.render_count();
        view.zoom_at(at, 2.0);
        let (tex, _) = pass(&ctx, &mut raster, &doc, &view, rect, 100.0);
        assert_eq!(raster.render_count(), renders, "no render to come back");
        assert_eq!(raster.picture_zoom(), Some(first));
        assert_eq!(Some(tex), raster.texture.as_ref().map(|t| t.id()));
        assert_eq!(
            raster.levels.len(),
            1,
            "the zoomed-out picture kept in turn"
        );
        // The helper the tests of a first zoom out use, here after the
        // zoomed-out picture was kept in turn.
        raster.forget_kept_zooms();
        assert!(raster.levels.is_empty());
        raster.invalidate();
        assert!(raster.levels.is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn resident_zoom_landing_and_covered_pan_cancel_stale_work_without_uploads() {
        use std::sync::{Arc, Mutex};
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        ctx.set_pixels_per_point(1.25);
        let doc = Document::new("resident zoom return", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 40.0));
        let a = View { zoom: 1.0, origin: egui::pos2(0.0, 40.0) };
        let b = View { zoom: 2.0, ..a };
        let mut raster = Raster {
            strict_sharp: true,
            stroke_preview_allowed: true,
            main_viewport: Some(viewport),
            turns: Some(&TURNS),
            ..Default::default()
        };
        pass(&ctx, &mut raster, &doc, &a, viewport, 0.0);
        let key = raster.key.clone().expect("first view");
        assert_eq!(key.ppp, 1.25);
        // Two previously visited, touching halves, with different backing sizes
        // than the next zoom landing. Neither one covers the viewport alone.
        let page_rect = raster.page_rect.expect("page bounds");
        let make = |bounds, color| {
            let (key,area) = pan_viewport_geometry(&key, page_rect, bounds, 1.25).unwrap();
            let pixels = Arc::new(ColorImage::filled([key.size.0 as usize, key.size.1 as usize], color));
            let texture = ctx.load_texture("parked pan half", pixels.clone(), CANVAS_FILTER);
            PanPiece { key, area, texture, pixels }
        };
        let left = make([0,0,40,50], egui::Color32::GREEN);
        let right = make([40,0,80,50], egui::Color32::BLUE);
        let left_area = left.area;
        let half_key = left.key.clone();
        let halves = [left.texture.id(), right.texture.id()];
        let mut whole = ColorImage::filled([80,50], egui::Color32::GREEN);
        for row in whole.pixels.chunks_exact_mut(80) { row[40..].fill(egui::Color32::BLUE); }
        raster.commit_pan_parts(&ctx, whole, CANVAS_FILTER, &key, page_rect, 1.25,
            vec![left,right]).expect("published halves");
        let other = Key { zoom: b.zoom, ..key.clone() };
        raster.take_picture(&ctx, ColorImage::filled(
            [other.size.0 as usize, other.size.1 as usize], egui::Color32::RED),
            CANVAS_FILTER, other, Some(b.visible_page_rect(viewport)));

        let hold = Arc::new(Mutex::new(()));
        raster.hold_renders(hold.clone());
        let guard = hold.lock().expect("worker held");
        raster.threaded = true;
        let c = View { zoom: 3.0, ..a };
        pass(&ctx, &mut raster, &doc, &c, viewport, 1.0);
        assert!(raster.stroke_preview_gate.is_none(), "strict view skips the page qualification scan");
        let cancel = raster.job.as_ref().expect("stale worker").cancel.clone();
        let count = raster.render_count();
        raster.zoom_target = Some(a);
        for (display, backing) in [(&b, viewport.expand(8.0)), (&a, viewport)] {
            let output = crate::raster::test_frame(&ctx, egui::RawInput::default(), |ui| {
                assert!(raster.texture(ui.ctx(), &doc, page, display, backing, None, 1,
                    false, false, false, false, None, None).is_some());
                let regions = raster.strict_regions(&a, 1.25, viewport);
                assert!(regions_cover(viewport, &regions));
                assert!(halves.iter().all(|id| regions.iter().any(|p| p.0 == *id)));
            });
            assert!(output.textures_delta.set.is_empty(), "no allocations or partial uploads");
            assert_eq!(raster.render_count(), count);
            raster.zoom_target = None;
        }
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        drop(guard);
        for miss in [
            Key { revision: key.revision + 1, ..key.clone() },
            Key { proof: true, ..key.clone() },
            Key { ppp: 1.5, ..key.clone() },
        ] {
            assert!(raster.ready_exact_pan(&miss, &a, 1.25, viewport).is_none());
        }
        let shifted_phase = left_area + tracedraw_core::geometry::Vec2::new(0.1, 0.0);
        assert!(exact_placement(&half_key, &key, shifted_phase, &a, 1.25).is_none());

        // A half-screen translation now needs the 40 new columns only. Count
        // every preview and final upload, even those sent on different frames.
        let mut pan = a;
        pan.pan(egui::vec2(-32.0, 0.0));
        let mut pixels_uploaded = 0;
        let mut done = false;
        for i in 0..400 {
            let input = egui::RawInput { time: Some(5.0 + f64::from(i) * 0.01), ..Default::default() };
            let output = crate::raster::test_frame(&ctx, input, |ui| {
                raster.texture(ui.ctx(), &doc, page, &pan, viewport, None, 1,
                    false, false, false, false, None, None);
                done = raster.job.is_none() && regions_cover(viewport,
                    &raster.strict_regions(&pan, 1.25, viewport));
            });
            for (_, updates) in output.textures_delta.set.iter() {
                for update in updates {
                    let [w,h] = update.image.size();
                    pixels_uploaded += w*h;
                }
            }
            if done { break; }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(done);
        assert_eq!(pixels_uploaded, 40 * 50);
        let frame = raster.composite_pan.as_ref().expect("new edge and old right half");
        assert!(frame.pieces.iter().any(|p| p.texture.id() == halves[1]));
        assert!(frame.pixels.as_ref().unwrap().pixels.chunks_exact(80)
            .all(|row| row[..40].iter().all(|p| *p == egui::Color32::BLUE)));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn compact_zoom_target_keeps_the_wider_picture_for_an_exact_return() {
        let ctx = Context::default();
        let doc = Document::new("mixed backing sizes", Size::new(100.0, 50.0));
        let view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 200.0));
        let mut raster = Raster::default();
        let (wide_id, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let wide = raster.key.clone().expect("wide picture");
        let page_rect = raster.page_rect;
        let compact = Key {
            zoom: wide.zoom * 0.5,
            offset: wide.offset * 0.5,
            size: (wide.size.0 / 2, wide.size.1 / 2),
            ..wide.clone()
        };
        raster.take_picture(
            &ctx,
            ColorImage::filled(
                [compact.size.0 as usize, compact.size.1 as usize],
                egui::Color32::WHITE,
            ),
            TextureOptions::LINEAR,
            compact.clone(),
            page_rect,
        );
        let compact_id = raster.texture.as_ref().expect("compact picture").id();
        assert_ne!(compact_id, wide_id, "the wider texture was not overwritten");

        let wrong_size = Key {
            size: compact.size,
            ..wide.clone()
        };
        assert!(!raster.back_to_level(&wrong_size));
        let new_revision = Key {
            revision: wide.revision + 1,
            ..wide
        };
        assert!(!raster.back_to_level(&new_revision));

        let renders = raster.render_count();
        let (shown, _) = pass(&ctx, &mut raster, &doc, &view, rect, 1.0);
        assert_eq!(shown, wide_id);
        assert_eq!(
            raster.render_count(),
            renders,
            "the exact return did not render"
        );
        assert!(
            raster.back_to_level(&compact),
            "the swap kept the compact picture"
        );
        assert_eq!(
            raster.texture.as_ref().map(TextureHandle::id),
            Some(compact_id)
        );
    }

    /// #5467: a zoom step while a render runs, and the canvas resized
    /// before the wheel settles: the render, for a zoom the view has
    /// left, still gives up once the view has settled; the size it was
    /// started for does not keep it alive.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_left_zoom_gives_up_also_when_the_canvas_was_resized() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let hold = std::sync::Arc::new(std::sync::Mutex::new(()));
        let mut raster = Raster {
            turns: Some(&TURNS),
            hold: Some(hold.clone()),
            ..Default::default()
        };
        let mut view = View::default();
        pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let renders = raster.render_count();
        let held = hold.lock().expect("lock");
        let at = egui::pos2(160.0, 100.0);
        view.zoom_at(at, 1.15);
        let first_step = view.zoom;
        pass(&ctx, &mut raster, &doc, &view, rect, 0.01);
        assert_eq!(raster.render_count(), renders + 1);
        // Another step, and the canvas grows (a panel closed).
        view.zoom_at(at, 1.15);
        let wider = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 200.0));
        pass(&ctx, &mut raster, &doc, &view, wider, 0.03);
        let mut told = false;
        for i in 0..400 {
            pass(&ctx, &mut raster, &doc, &view, wider, 0.4 + 0.001 * i as f64);
            told = raster.job.as_ref().is_some_and(|j| {
                j.key.zoom == first_step && j.cancel.load(std::sync::atomic::Ordering::Relaxed)
            });
            if told {
                break;
            }
        }
        drop(held);
        assert!(told, "the render for the left zoom was never told to give up");
    }

    /// A burst of zoom steps while a render runs: no render is started
    /// for a step, and the running one is not given up while the wheel
    /// goes on: it keeps its turn, the last picture shows scaled, and the
    /// steps wait for the view to settle. Once it has, the render, for a
    /// zoom the view has left, gives up (its picture would only be shown
    /// scaled again, and the latest zoom's render waited for all of it,
    /// #2522), and the next render starts as soon as it has, for the
    /// latest zoom only, covering only the canvas, the part of the page
    /// on screen.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_latest_zoom_wins_without_restarting_renders() {
        static TURNS: Turns = Turns::new();
        check_latest_zoom_wins(&TURNS, (320, 200));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_latest_zoom_wins_after_the_viewport_changes_size() {
        static TURNS: Turns = Turns::new();
        check_latest_zoom_wins(&TURNS, (400, 240));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn check_latest_zoom_wins(turns: &'static Turns, final_size: (u32, u32)) {
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let hold = std::sync::Arc::new(std::sync::Mutex::new(()));
        let mut raster = Raster {
            turns: Some(turns),
            // Native rendering uses a worker even when the viewport size changes.
            threaded: final_size != (320, 200),
            hold: Some(hold.clone()),
            ..Default::default()
        };
        let mut view = View::default();
        pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let renders = raster.render_count();
        // The first step starts a render, held on its thread.
        let held = hold.lock().expect("lock");
        let at = egui::pos2(160.0, 100.0);
        view.zoom_at(at, 1.15);
        let first_step = view.zoom;
        pass(&ctx, &mut raster, &doc, &view, rect, 0.01);
        assert_eq!(raster.render_count(), renders + 1);
        assert_eq!(raster.job.as_ref().map(|j| j.key.size), Some((320, 200)));
        let copy = raster.kept_copy().expect("the drawing copied").1;
        let rect = Rect::from_min_size(
            rect.min,
            egui::vec2(final_size.0 as f32, final_size.1 as f32),
        );
        // Nineteen more steps while it runs: nothing restarted, nothing
        // started beside it.
        for i in 0..19 {
            view.zoom_at(at, 1.15f32.powf(0.25));
            pass(
                &ctx,
                &mut raster,
                &doc,
                &view,
                rect,
                0.02 + 0.016 * i as f64,
            );
            assert_eq!(raster.render_count(), renders + 1, "restarted");
            assert_eq!(raster.job.as_ref().map(|j| j.key.zoom), Some(first_step));
            assert!(
                !raster
                    .job
                    .as_ref()
                    .is_some_and(|j| j.cancel.load(std::sync::atomic::Ordering::Relaxed)),
                "the running render is not given up while the wheel goes on"
            );
            assert!(raster.settle.is_some(), "the steps wait to settle");
        }
        // The wheel stops: once the view has settled, the render, for a
        // zoom the view has left, is told to give up.
        let mut told = false;
        for i in 0..400 {
            pass(&ctx, &mut raster, &doc, &view, rect, 0.4 + 0.001 * i as f64);
            told = raster
                .job
                .as_ref()
                .is_some_and(|j| j.cancel.load(std::sync::atomic::Ordering::Relaxed));
            if told {
                break;
            }
        }
        assert!(told, "never told to give up");
        assert_eq!(raster.render_count(), renders + 1);
        let before = raster.picture_zoom();
        drop(held);
        // It gave up, and the latest zoom's render started at once.
        let mut next = None;
        for i in 0..400 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            pass(&ctx, &mut raster, &doc, &view, rect, 1.0 + 0.001 * i as f64);
            if raster.render_count() > renders + 1 {
                next = Some(i);
                break;
            }
        }
        assert!(next.is_some(), "the latest zoom was never rendered");
        assert_eq!(
            raster.picture_zoom(),
            before,
            "no picture of the first step"
        );
        assert_eq!(raster.job.as_ref().map(|j| j.key.zoom), Some(view.zoom));
        assert_eq!(raster.job.as_ref().map(|j| j.key.size), Some(final_size));
        assert_eq!(raster.render_count(), renders + 2);
        // The second render shares the first one's copy of the drawing.
        let again = raster.kept_copy().expect("kept").1;
        assert!(std::sync::Arc::ptr_eq(&copy, &again), "copied again");
        for i in 0..400 {
            if raster.picture_zoom() == Some(view.zoom) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            pass(&ctx, &mut raster, &doc, &view, rect, 2.0 + 0.001 * i as f64);
        }
        assert_eq!(raster.picture_zoom(), Some(view.zoom));
        assert_eq!(
            raster.render_count(),
            renders + 2,
            "two renders for twenty steps"
        );
        // The picture is the canvas's size and shows only the part of the
        // page on screen.
        assert_eq!(
            raster.texture.as_ref().map(|t| t.size()),
            Some([final_size.0 as usize, final_size.1 as usize])
        );
        let shown = raster.page_rect.expect("page rect");
        let want = view.visible_page_rect(rect);
        for (a, b) in [
            (shown.x0, want.x0),
            (shown.y0, want.y0),
            (shown.x1, want.x1),
            (shown.y1, want.y1),
        ] {
            assert!((a - b).abs() < 1e-3, "{shown:?} {want:?}");
        }
    }

    /// A render slower than the wheel: while the wheel goes on, the steps
    /// are skipped (the last picture shows scaled) and the running render
    /// is not given up; when it is done, for a zoom the view has already
    /// left, its picture shows scaled and the next render starts at once,
    /// for the zoom the view is at, the turn not left idle; and when the
    /// wheel has stopped, one render draws the zoom it stopped at.
    #[test]
    fn a_zoom_burst_skips_steps_until_the_view_settles() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let hold = std::sync::Arc::new(std::sync::Mutex::new(()));
        let mut raster = Raster {
            turns: Some(&TURNS),
            hold: Some(hold.clone()),
            ..Default::default()
        };
        let mut view = View::default();
        let at = egui::pos2(160.0, 100.0);
        pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let renders = raster.render_count();
        // The first step starts a render, held on its thread.
        let held = hold.lock().expect("lock");
        view.zoom_at(at, 1.15);
        let first_step = view.zoom;
        let (first_tex, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.01);
        assert_eq!(raster.render_count(), renders + 1);
        // The next step: skipped, the running render keeps its turn.
        view.zoom_at(at, 1.15);
        let (tex, screen) = pass(&ctx, &mut raster, &doc, &view, rect, 0.03);
        assert_eq!(tex, first_tex, "the last picture, scaled");
        assert!(screen.width() > rect.width());
        assert_eq!(raster.render_count(), renders + 1, "no render for the step");
        assert_eq!(raster.job.as_ref().map(|j| j.key.zoom), Some(first_step));
        assert!(
            !raster
                .job
                .as_ref()
                .is_some_and(|j| j.cancel.load(std::sync::atomic::Ordering::Relaxed)),
            "not given up while the wheel goes on"
        );
        assert!(raster.settle.is_some(), "the steps wait to settle");
        // It is done, for a zoom the view has already left: its picture
        // shows scaled, and the next render starts at once, for the zoom
        // the view is at, the turn not left idle till the wheel rests.
        drop(held);
        let mut shown = None;
        let mut relayed = false;
        for i in 0..25 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            pass(&ctx, &mut raster, &doc, &view, rect, 0.04 + 0.001 * i as f64);
            shown = raster.picture_zoom();
            if raster.render_count() > renders + 1 {
                relayed = true;
                break;
            }
        }
        assert!(relayed, "the free turn was left idle");
        assert_eq!(shown, Some(first_step), "the done render never showed");
        assert_eq!(
            raster.job.as_ref().map(|j| j.key.zoom),
            Some(view.zoom),
            "the zoom the view is at goes next"
        );
        assert_eq!(raster.settle, None, "no wait once the turn is free");
        // The wheel has stopped: that render draws the zoom it stopped at.
        for i in 0..400 {
            if raster.picture_zoom() == Some(view.zoom) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
            pass(&ctx, &mut raster, &doc, &view, rect, 0.2 + 0.001 * i as f64);
        }
        assert_eq!(raster.picture_zoom(), Some(view.zoom));
        assert_eq!(
            raster.render_count(),
            renders + 2,
            "two renders for the two steps"
        );
    }

    /// While the wheel's glide is on its way, the canvas asks for the
    /// picture of the view the glide lands at (Raster::zoom_target): the
    /// picture is that zoom, drawn at once, and while it draws (and
    /// after) it is placed by the view the canvas shows, the one still on
    /// its way; when the view lands on the aim, the picture fits it
    /// exactly and nothing is rendered for the bits the frames'
    /// multiplying was off by.
    #[test]
    fn the_picture_of_a_glide_is_drawn_for_the_view_it_lands_at() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let mut raster = Raster {
            turns: Some(&TURNS),
            ..Default::default()
        };
        let view = View::default();
        pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
        let renders = raster.render_count();
        let at = egui::pos2(160.0, 100.0);
        // The glide's aim, a zoom 1.15 ahead about the canvas middle, and
        // the view a step into the glide.
        let mut aim = view;
        aim.zoom_at(at, 1.15);
        let mut on_the_way = view;
        on_the_way.zoom_at(at, 1.04);
        raster.zoom_target = Some(aim);
        pass(&ctx, &mut raster, &doc, &on_the_way, rect, 0.01);
        assert_eq!(raster.render_count(), renders + 1, "rendered at once");
        assert_eq!(
            raster.job.as_ref().map(|j| j.key.zoom),
            Some(aim.zoom),
            "the render on its way is for the aim"
        );
        // It comes a picture of the aim, placed by the view on its way:
        // the aim zooms in, so the part of the page it covers takes less
        // than the canvas so far.
        let mut landed = false;
        for i in 0..400 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            raster.zoom_target = Some(aim);
            let (_, screen) = pass(
                &ctx,
                &mut raster,
                &doc,
                &on_the_way,
                rect,
                0.02 + 0.001 * i as f64,
            );
            if raster.picture_zoom() == Some(aim.zoom) {
                assert!(
                    screen.width() < rect.width(),
                    "placed by the view on its way: {screen:?}"
                );
                landed = true;
                break;
            }
        }
        assert!(landed, "the aim was never rendered");
        // The view lands on the aim, the aim dropped: the picture fits it
        // exactly, and no render is started for the difference.
        let rendered = raster.render_count();
        raster.zoom_target = None;
        for i in 0..400 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            let (_, screen) =
                pass(&ctx, &mut raster, &doc, &aim, rect, 0.3 + 0.001 * i as f64);
            if raster.job.is_none() {
                assert_eq!(screen, rect, "the picture of the landed view");
                break;
            }
        }
        assert_eq!(raster.picture_zoom(), Some(aim.zoom));
        assert_eq!(raster.render_count(), rendered, "a render for the bits");
    }

    /// A page beside the current one in the Multipage View is rendered
    /// on a canvas the size of its paper, which changes with the zoom:
    /// while the view moves, the last picture is scaled into place, the
    /// page's corner and size following the zoom, and nothing is rendered
    /// until the view rests (#902, #903).
    #[test]
    fn a_picture_that_follows_the_zoom_keeps_its_place_while_resized() {
        // Turns of its own, as above: a turn kept for another test's
        // current page would defer this page's render.
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let mut raster = Raster {
            follows_zoom: true,
            turns: Some(&TURNS),
            ..Default::default()
        };
        let view = View {
            zoom: 2.0,
            origin: egui::pos2(10.0, 110.0),
        };
        let paper =
            |v: &View| v.rect_to_screen(tracedraw_core::geometry::Rect::new(0.0, 0.0, 100.0, 50.0));
        let (first, at) = pass(&ctx, &mut raster, &doc, &view, paper(&view), 0.0);
        assert_eq!(at, paper(&view));
        let renders = raster.render_count();
        // Zoomed out about a point: the paper is smaller, the canvas with
        // it. The same picture, exactly on the paper.
        let mut zoomed = view;
        zoomed.zoom_at(egui::pos2(300.0, 300.0), 0.8);
        let (tex, at) = pass(&ctx, &mut raster, &doc, &zoomed, paper(&zoomed), 0.02);
        assert_eq!(tex, first);
        assert_eq!(raster.render_count(), renders, "nothing rendered");
        let want = paper(&zoomed);
        assert!((at.min - want.min).length() < 1e-3, "{at:?} {want:?}");
        assert!((at.max - want.max).length() < 1e-3, "{at:?} {want:?}");
        // At rest: rendered for the new size.
        pass(
            &ctx,
            &mut raster,
            &doc,
            &zoomed,
            paper(&zoomed),
            0.02 + SETTLE_SECONDS + 0.01,
        );
        assert_eq!(raster.render_count(), renders + 1);
        // The main canvas keeps rendering when its size changes.
        let mut main = Raster {
            turns: Some(&TURNS),
            ..Default::default()
        };
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        pass(&ctx, &mut main, &doc, &view, rect, 0.0);
        let wider = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(330.0, 200.0));
        pass(&ctx, &mut main, &doc, &view, wider, 0.01);
        assert_eq!(main.render_count(), 2);
    }

    /// A deferred render shows the last picture where its part of the
    /// page now is and renders nothing; the next frame without the
    /// deferral renders.
    #[test]
    fn a_deferred_render_waits_for_a_later_frame() {
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let view = View::default();
        let mut raster = Raster {
            defer: true,
            ..Default::default()
        };
        let at_revision = |raster: &mut Raster, revision: u64| {
            raster.texture(
                &ctx, &doc, page, &view, rect, None, revision, false, false, false, false, None,
                None,
            )
        };
        // Nothing to show yet: nothing shown, nothing rendered.
        assert!(at_revision(&mut raster, 1).is_none());
        assert_eq!(raster.render_count(), 0);
        raster.defer = false;
        let (first, _) = at_revision(&mut raster, 1).expect("rendered");
        // The drawing changed: deferred, the old picture stays.
        raster.defer = true;
        let (tex, at) = at_revision(&mut raster, 2).expect("old picture");
        assert_eq!(tex, first);
        assert_eq!(at, rect);
        assert_eq!(raster.render_count(), 1);
        raster.defer = false;
        at_revision(&mut raster, 2).expect("rendered");
        assert_eq!(raster.render_count(), 2);
    }

    /// #4361: a render or a backdrop no longer waited for (its drawing's
    /// tab closed, the picture asked for changed) is told to give up, so
    /// it does not keep the drawing's copy and the render turn for
    /// nothing.
    #[test]
    fn renders_nobody_waits_for_give_up() {
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let view = View::default();
        let mut raster = Raster::default();
        let at = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        pass(&ctx, &mut raster, &doc, &view, at, 0.0);
        let render = raster.job.as_ref().map(|j| j.cancel.clone());
        let (_tx, rx) = std::sync::mpsc::channel();
        let back = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        raster.backdrop_job = Some(BackJob {
            key: BackKey {
                revision: 0,
                page: doc.pages[0].id,
                area: [0; 4],
                size: (1, 1),
                wireframe: false,
                simulate_overprints: false,
                complex_effects: false,
                proof: false,
                quality: ViewQuality::default(),
            },
            page_rect: tracedraw_core::geometry::Rect::new(0.0, 0.0, 1.0, 1.0),
            rx,
            cancel: back.clone(),
        });
        raster.invalidate();
        assert!(back.load(std::sync::atomic::Ordering::Relaxed), "the backdrop");
        if let Some(c) = render {
            assert!(c.load(std::sync::atomic::Ordering::Relaxed), "the render");
        }
        // A render under way when the tab closes.
        pass(&ctx, &mut raster, &doc, &view, at, 1.0);
        let render = raster.job.as_ref().map(|j| j.cancel.clone());
        drop(raster);
        if let Some(c) = render {
            assert!(c.load(std::sync::atomic::Ordering::Relaxed), "the render of a closed tab");
        }
    }

    #[test]
    fn a_canvas_that_moves_renders_again() {
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let view = View::default();
        let mut raster = Raster::default();
        let at = |x: f32, y: f32| Rect::from_min_size(egui::pos2(x, y), egui::vec2(320.0, 200.0));
        pass(&ctx, &mut raster, &doc, &view, at(40.0, 160.0), 0.0);
        let first = raster.key.clone();
        // Same canvas, same view: the cached texture.
        pass(&ctx, &mut raster, &doc, &view, at(40.0, 160.0), 0.01);
        assert_eq!(raster.key, first);
        // The canvas moves up by a bar's height and keeps its size: the
        // page sits elsewhere inside it. The last render is shown where
        // the page now is, and the page is rendered anew once the view
        // rests, with the new offset.
        let (_, screen) = pass(&ctx, &mut raster, &doc, &view, at(40.0, 107.0), 0.02);
        assert_eq!(
            screen,
            view.rect_to_screen(raster.page_rect.expect("page rect"))
        );
        pass(
            &ctx,
            &mut raster,
            &doc,
            &view,
            at(40.0, 107.0),
            0.02 + SETTLE_SECONDS + 0.01,
        );
        assert_ne!(raster.key, first);
        assert_eq!(
            raster.key.as_ref().map(|k| k.offset),
            Some(view.origin - egui::pos2(40.0, 107.0))
        );
    }

    #[test]
    fn the_pixels_view_draws_whole_document_pixels_as_blocks() {
        // 72 dpi: a document pixel is 0.3528 mm; at 10 screen pixels per
        // mm it covers 3.5 screen pixels.
        let view = View {
            zoom: 10.0,
            origin: egui::pos2(0.0, 500.0),
        };
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 500.0));
        let win = pixel_window(&view, rect, 72.0, 1.0).expect("window");
        assert_eq!(win.ix0, 0);
        // 50 mm of page height: 141.7 pixels, rounded up to whole ones.
        assert_eq!(win.iy1, 142);
        assert_eq!(win.w, 114);
        assert_eq!(win.h, 142);
        // Whole pixels: the blocks start on the page corner and may run
        // past the canvas a little.
        assert!(win.screen.min.x <= rect.min.x && win.screen.max.x >= rect.max.x);
        assert!(win.screen.min.y <= rect.min.y);
        assert!((win.screen.max.y - 500.0).abs() < 1e-3);
        // Zoomed out below one screen pixel per document pixel: the normal
        // render.
        let far = View { zoom: 1.0, ..view };
        assert_eq!(pixel_window(&far, rect, 72.0, 1.0), None);
        assert_eq!(pixel_window(&view, rect, 0.0, 1.0), None);
        assert_eq!(pixel_window(&view, rect, f64::NAN, 1.0), None);
        // A huge window (very high resolution) falls back too.
        assert_eq!(pixel_window(&view, rect, 1.0e6, 1.0), None);
    }

    #[test]
    fn the_pixels_view_texture_is_one_texel_per_document_pixel() {
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let view = View {
            zoom: 40.0,
            origin: egui::pos2(0.0, 400.0),
        };
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 400.0));
        let mut raster = Raster::default();
        let (_, at) = raster
            .texture(
                &ctx,
                &doc,
                page,
                &view,
                rect,
                None,
                1,
                false,
                false,
                false,
                false,
                None,
                Some(96.0),
            )
            .expect("texture");
        let size = raster.texture.as_ref().map(|t| t.size());
        let win = pixel_window(&view, rect, 96.0, 1.0).expect("window");
        assert_eq!(size, Some([win.w as usize, win.h as usize]));
        assert_eq!(at, win.screen);
        // Without the Pixels view: screen-sized, painted on the canvas.
        let (_, at) = raster
            .texture(
                &ctx, &doc, page, &view, rect, None, 1, false, false, false, false, None, None,
            )
            .expect("texture");
        assert_eq!(at, rect);
        assert_eq!(raster.texture.as_ref().map(|t| t.size()), Some([400, 400]));
    }

    /// #4554: a move released before its drag picture was ready (a quick
    /// drag, or one in outline view) keeps showing the sharp picture from
    /// before the move, not a blank canvas, until the moved drawing's
    /// picture is ready.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_released_move_keeps_the_last_picture_until_its_own_is_ready() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let mut sq = tracedraw_core::Shape::new(
            ShapeId(7),
            tracedraw_core::ShapeKind::Rect {
                rect: tracedraw_core::geometry::Rect::new(10.0, 10.0, 30.0, 30.0),
                radius: 0.0,
                corners: None,
            },
        );
        sq.fill = tracedraw_core::Fill::Solid(tracedraw_core::Color::rgb8(200, 20, 20));
        doc.pages[0].layers[0].shapes.push(sq);
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
        let view = View {
            zoom: 4.0,
            origin: egui::pos2(0.0, 300.0),
        };
        for wireframe in [false, true] {
            let mut raster = Raster {
                turns: Some(&TURNS),
                threaded: true,
                ..Default::default()
            };
            let mut pass = |raster: &mut Raster,
                            doc: &Document,
                            preview: Option<(Vec<ShapeId>, Affine)>,
                            revision: u64| {
                let mut out = None;
                let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                    out = raster.texture(
                        ui.ctx(),
                        doc,
                        page,
                        &view,
                        rect,
                        preview.clone(),
                        revision,
                        wireframe,
                        false,
                        false,
                        false,
                        None,
                        None,
                    );
                });
                full.textures_delta.clear();
                out
            };
            let (sharp, at) = pass(&mut raster, &doc, None, 1).expect("first picture");
            assert_eq!(raster.key.as_ref().map(|k| k.revision), Some(1));
            // One frame of a quick drag, then the release commits the move.
            let moved = Some((vec![ShapeId(7)], Affine::translate((5.0, 0.0))));
            let _ = pass(&mut raster, &doc, moved, 1);
            let mut after = doc.clone();
            after.pages[0].layers[0].shapes[0].transform = Affine::translate((5.0, 0.0));
            let shown = pass(&mut raster, &after, None, 2);
            assert_eq!(
                shown,
                Some((sharp, at)),
                "wireframe {wireframe}: the picture from before the move"
            );
            let mut ready = false;
            for _ in 0..500 {
                std::thread::sleep(std::time::Duration::from_millis(5));
                let shown = pass(&mut raster, &after, None, 2);
                assert!(shown.is_some(), "wireframe {wireframe}: never blank");
                if raster.job.is_none() && raster.key.as_ref().map(|k| k.revision) == Some(2) {
                    ready = true;
                    break;
                }
            }
            assert!(ready, "wireframe {wireframe}: the moved drawing's picture comes");
        }
    }

    /// #4556: a small object let go after a move draws again only the
    /// part of the page it left and the part it covers now, at once on
    /// the window's thread into the picture shown, instead of the whole
    /// page on a thread; a move that changes more than a quarter of the
    /// picture, or a picture not of the drawing before the move, draws
    /// the page whole as before.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_let_go_move_draws_only_what_it_changed() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let square = |id: u64, x: f64, side: f64| {
            let mut sq = tracedraw_core::Shape::new(
                ShapeId(id),
                tracedraw_core::ShapeKind::Rect {
                    rect: tracedraw_core::geometry::Rect::new(x, 10.0, x + side, 10.0 + side),
                    radius: 0.0,
                    corners: None,
                },
            );
            sq.fill = tracedraw_core::Fill::Solid(tracedraw_core::Color::rgb8(200, 20, 20));
            sq.stroke = None;
            sq
        };
        doc.pages[0].layers[0].shapes = vec![square(7, 10.0, 4.0), square(8, 40.0, 30.0)];
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
        let view = View {
            zoom: 4.0,
            origin: egui::pos2(0.0, 300.0),
        };
        let mut raster = Raster {
            turns: Some(&TURNS),
            threaded: true,
            ..Default::default()
        };
        let mut pass = |raster: &mut Raster, doc: &std::sync::Arc<Document>, revision: u64| {
            raster.snapshot = Some(doc.clone());
            let mut out = None;
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                out = raster.texture(
                    ui.ctx(),
                    doc,
                    page,
                    &view,
                    rect,
                    None,
                    revision,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
            });
            raster.snapshot = None;
            full.textures_delta.clear();
            out
        };
        let one = std::sync::Arc::new(doc.clone());
        let (tex, at) = pass(&mut raster, &one, 1).expect("first picture");
        pass(&mut raster, &one, 1).expect("the same picture");
        let renders = raster.render_count();
        // The small square moved.
        let mut moved = doc.clone();
        moved.pages[0].layers[0].shapes[0].transform = Affine::translate((6.0, 3.0));
        let two = std::sync::Arc::new(moved.clone());
        raster.move_commit = Some((1, 2));
        let shown = pass(&mut raster, &two, 2);
        assert_eq!(shown, Some((tex, at)), "the same picture, patched");
        assert_eq!(raster.render_count(), renders + 1, "one render of the part");
        assert!(raster.job.is_none(), "nothing on a thread");
        assert_eq!(raster.key.as_ref().map(|k| k.revision), Some(2));
        assert_eq!(raster.move_commit, None, "taken");
        // The large square moved: over a quarter of the picture, drawn
        // whole on a thread.
        pass(&mut raster, &two, 2).expect("still shown");
        let mut far = moved.clone();
        far.pages[0].layers[0].shapes[1].transform = Affine::translate((-35.0, 5.0));
        let three = std::sync::Arc::new(far);
        raster.move_commit = Some((2, 3));
        pass(&mut raster, &three, 3).expect("the last picture meanwhile");
        assert!(raster.job.is_some(), "the whole page on its thread");
        assert_ne!(raster.key.as_ref().map(|k| k.revision), Some(3));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn release_after_drag_reversal_clears_the_last_preview_position() {
        let ctx = Context::default();
        let mut doc = Document::new("release", Size::new(100.0, 80.0));
        let page = doc.pages[0].id;
        let id = ShapeId(42);
        let mut square = tracedraw_core::Shape::new(id, tracedraw_core::ShapeKind::Rect {
            rect: tracedraw_core::geometry::Rect::new(10.0, 10.0, 14.0, 14.0),
            radius: 0.0,
            corners: None,
        });
        square.fill = tracedraw_core::Fill::Solid(tracedraw_core::Color::rgb8(255, 0, 0));
        square.stroke = None;
        doc.pages[0].layers[0].shapes.push(square);
        let old = std::sync::Arc::new(doc);
        let mut moved = (*old).clone();
        moved.pages[0].layers[0].shapes[0].transform = Affine::translate((2.0, 0.0));
        let new = std::sync::Arc::new(moved);
        let view = View { zoom: 1.0, origin: egui::pos2(0.0, 80.0) };
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut raster = Raster::default();
        let frame = |raster: &mut Raster, doc: &std::sync::Arc<Document>, revision, preview: Option<Affine>| {
            raster.snapshot = Some(doc.clone());
            let out = crate::raster::test_frame(&ctx, egui::RawInput::default(), |ui| {
                raster.texture(ui.ctx(), doc, page, &view, rect,
                    preview.map(|t| (vec![id], t)), revision, false, false, false, false, None, None);
            });
            raster.snapshot = None;
            out
        };
        frame(&mut raster, &old, 1, None);
        let texture = raster.texture.as_ref().unwrap().id();
        frame(&mut raster, &old, 1, Some(Affine::translate((12.0, 0.0))));
        assert!(raster.key.as_ref().unwrap().preview.is_some());
        raster.move_commit = Some((1, 2));
        let out = frame(&mut raster, &new, 2, None);
        let updates = &out.textures_delta.set[&texture];
        assert_eq!(updates.len(), 1);
        let update = &updates[0];
        let [left, top] = update.pos.expect("partial release upload");
        let egui::ImageData::Color(patch) = &update.image;
        let sample = |x: usize, y: usize| patch.pixels[(y - top) * patch.size[0] + x - left];
        assert_eq!(sample(14, 68), egui::Color32::RED);
        assert_eq!(sample(24, 68), egui::Color32::WHITE);
    }

    /// #4483: each frame of a live drag of a small object draws only the
    /// part it covered in the frame shown and the part it covers now, at
    /// once into the picture shown, which then counts as that frame's
    /// preview; a large object dragged draws its frames whole on a thread.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn drag_frames_of_a_small_object_draw_only_its_parts() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let square = |id: u64, x: f64, side: f64| {
            let mut sq = tracedraw_core::Shape::new(
                ShapeId(id),
                tracedraw_core::ShapeKind::Rect {
                    rect: tracedraw_core::geometry::Rect::new(x, 10.0, x + side, 10.0 + side),
                    radius: 0.0,
                    corners: None,
                },
            );
            sq.fill = tracedraw_core::Fill::Solid(tracedraw_core::Color::rgb8(20, 20, 200));
            sq.stroke = None;
            sq
        };
        doc.pages[0].layers[0].shapes = vec![square(7, 10.0, 4.0), square(8, 40.0, 30.0)];
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
        let view = View {
            zoom: 4.0,
            origin: egui::pos2(0.0, 300.0),
        };
        let mut raster = Raster {
            turns: Some(&TURNS),
            threaded: true,
            ..Default::default()
        };
        let mut pass = |raster: &mut Raster, preview: Option<(Vec<ShapeId>, Affine)>| {
            let mut out = None;
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                out = raster.texture(
                    ui.ctx(),
                    &doc,
                    page,
                    &view,
                    rect,
                    preview.clone(),
                    1,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
            });
            full.textures_delta.clear();
            out
        };
        let (tex, at) = pass(&mut raster, None).expect("first picture");
        let small = vec![ShapeId(7)];
        for (i, dx) in [1.5, 3.0, 4.25].into_iter().enumerate() {
            let renders = raster.render_count();
            let t = Affine::translate((dx, 0.5 * i as f64));
            let shown = pass(&mut raster, Some((small.clone(), t)));
            assert_eq!(shown, Some((tex, at)), "frame {i}: the same picture, patched");
            assert_eq!(raster.render_count(), renders + 1, "frame {i}: one part drawn");
            assert!(raster.job.is_none(), "frame {i}: nothing on a thread");
            assert!(raster.shows_preview(page, 1, &small, t), "frame {i}: shown as the drag");
        }
        // The large square: its frames are drawn whole on a thread.
        let big = vec![ShapeId(8)];
        pass(&mut raster, None);
        let mut whole = false;
        for _ in 0..500 {
            pass(&mut raster, None);
            if raster.job.is_none() && raster.key.as_ref().is_some_and(|k| k.preview.is_none()) {
                whole = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(whole, "back to the drawing as it stands");
        pass(&mut raster, Some((big, Affine::translate((-20.0, 5.0)))));
        assert!(raster.job.is_some(), "a large part goes to a thread");
    }

    /// #5757: the page drawn without the moved objects with them drawn
    /// alone laid over it, moved by whole pixels, is the page drawn with
    /// them moved there (but for a few edge pixels covered a hair
    /// differently).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn moved_objects_laid_over_the_page_match_the_page_drawn_so() {
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let square = |id: u64, x: f64, side: f64, c: [u8; 3], alpha: f64| {
            let mut sq = tracedraw_core::Shape::new(
                ShapeId(id),
                tracedraw_core::ShapeKind::Ellipse {
                    rect: tracedraw_core::geometry::Rect::new(x, 10.0, x + side, 10.0 + side),
                    arc: None,
                },
            );
            sq.fill = tracedraw_core::Fill::Solid(tracedraw_core::Color::rgb8(c[0], c[1], c[2]));
            sq.stroke = Some(tracedraw_core::Stroke::new(tracedraw_core::Color::BLACK, 0.7));
            sq.opacity = alpha;
            sq
        };
        doc.pages[0].layers[0].shapes = vec![
            square(7, 10.0, 30.0, [20, 180, 20], 1.0),
            square(8, 30.0, 25.0, [200, 20, 20], 0.6),
        ];
        let (w, h) = (420u32, 220u32);
        let vt = ViewTransform {
            zoom: 4.0,
            origin_x: 10.0,
            origin_y: 210.0,
            stretch_y: 1.0,
        };
        let ids = [ShapeId(8)];
        let visible = tracedraw_core::geometry::Rect::new(-10.0, -2.5, 102.5, 52.5);
        assert!(tracedraw_render::moves_as_a_layer(&doc, page, &ids, visible));
        let opts = RenderOptions {
            width: w,
            height: h,
            view: vt,
            preview: None,
            wireframe: false,
            simulate_overprints: false,
            complex_effects: false,
            anti_alias: true,
            draft: true,
            focus: None,
            paper: true,
            smooth_bitmaps: true,
            ..Default::default()
        };
        let draw = |o: &RenderOptions| to_image(&render_page(&doc, page, o).expect("drawn"), None);
        let base = draw(&RenderOptions {
            preview: Some(Preview {
                shapes: ids.iter().copied().collect(),
                transform: Affine::translate((1.0e7, 1.0e7)),
                scene: None,
            }),
            ..opts.clone()
        });
        let moved = draw(&RenderOptions {
            focus: Some((ids.to_vec(), 0.0)),
            paper: false,
            ..opts.clone()
        });
        let reach = painted_reach(&moved);
        assert!(reach[2] > reach[0] && reach[3] > reach[1], "{reach:?}");
        for (tx, ty) in [(5.0, 0.0), (-7.25, 3.5), (12.5, -4.0)] {
            let (dx, dy) = device_shift(vt, tx, ty);
            let laid = laid_over(&base, None, &moved, reach, dx, dy, [0, 0, w as usize, h as usize]);
            let whole = draw(&RenderOptions {
                preview: Some(Preview {
                    shapes: ids.iter().copied().collect(),
                    transform: Affine::translate((tx, ty)),
                    scene: None,
                }),
                ..opts.clone()
            });
            let worst = laid
                .pixels
                .iter()
                .zip(&whole.pixels)
                .map(|(a, b)| a.to_array().iter().zip(b.to_array()).map(|(p, q)| (i32::from(*p) - i32::from(q)).abs()).max().unwrap_or(0))
                .max()
                .unwrap_or(0);
            let bad: Vec<(usize, [u8; 4], [u8; 4])> = laid.pixels.iter().zip(&whole.pixels).enumerate().filter(|(_, (a, b))| a.to_array().iter().zip(b.to_array()).any(|(p, q)| (i32::from(*p) - i32::from(q)).abs() > 3)).map(|(i, (a, b))| (i, a.to_array(), b.to_array())).collect();
            // A few edge pixels may cover a hair differently.
            assert!(worst <= 24 && bad.len() <= 20, "({tx}, {ty}): {worst} n={} {:?}", bad.len(), &bad[..bad.len().min(6)]);
            // Only part of the picture, the same pixels.
            let area = [100, 40, 300, 200];
            let part = laid_over(&base, None, &moved, reach, dx, dy, area);
            for y in 40..200 {
                for x in 100..300 {
                    assert_eq!(part.pixels[(y - 40) * 200 + x - 100], laid.pixels[y * w as usize + x]);
                }
            }
        }
        // Something drawn over them in view: not shown so.
        doc.pages[0].layers[0].shapes.swap(0, 1);
        assert!(!tracedraw_render::moves_as_a_layer(&doc, page, &ids, visible));
        // Nor with an effect of its own.
        doc.pages[0].layers[0].shapes.swap(0, 1);
        doc.pages[0].layers[0].shapes[1].shadow = Some(tracedraw_core::Shadow::default());
        assert!(!tracedraw_render::moves_as_a_layer(&doc, page, &ids, visible));
    }

    /// #5757: the frames of a move of a large plain object on top, after
    /// the first ones, are the two pictures drawn once laid one over the
    /// other: nothing is drawn for them, nothing waits on a thread, and
    /// each shows as that frame of the drag.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn frames_of_a_large_move_draw_nothing_once_the_layers_are_in() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let mut big = tracedraw_core::Shape::new(
            ShapeId(8),
            tracedraw_core::ShapeKind::Rect {
                rect: tracedraw_core::geometry::Rect::new(20.0, 5.0, 80.0, 45.0),
                radius: 0.0,
                corners: None,
            },
        );
        big.fill = tracedraw_core::Fill::Solid(tracedraw_core::Color::rgb8(20, 20, 200));
        doc.pages[0].layers[0].shapes = vec![big];
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
        let view = View {
            zoom: 4.0,
            origin: egui::pos2(0.0, 300.0),
        };
        let mut raster = Raster {
            turns: Some(&TURNS),
            threaded: true,
            ..Default::default()
        };
        let pass = |raster: &mut Raster, preview: Option<(Vec<ShapeId>, Affine)>| {
            let mut out = None;
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                out = raster.texture(ui.ctx(), &doc, page, &view, rect, preview.clone(), 1, false, false, false, false, None, None);
            });
            full.textures_delta.clear();
            out
        };
        pass(&mut raster, None).expect("first picture");
        let ids = vec![ShapeId(8)];
        let mut ready = false;
        for i in 0..500 {
            pass(&mut raster, Some((ids.clone(), Affine::translate((0.25 * (i % 2) as f64, 0.0)))));
            if matches!(raster.move_layers.as_ref().map(|l| &l.state), Some(MoveLayersState::Ready { .. })) {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(ready, "the two pictures came in");
        for (i, dx) in [1.5, -3.0, 4.25, 10.0].into_iter().enumerate() {
            let renders = raster.render_count();
            let t = Affine::translate((dx, 0.5 * i as f64));
            assert!(pass(&mut raster, Some((ids.clone(), t))).is_some());
            assert_eq!(raster.render_count(), renders, "frame {i}: nothing drawn");
            assert!(raster.job.is_none(), "frame {i}: nothing on a thread");
            assert!(raster.shows_preview(page, 1, &ids, t), "frame {i}: shown as the drag");
        }
        // A turn is not a move: drawn as before.
        let turn = Affine::rotate(0.3);
        pass(&mut raster, Some((ids.clone(), turn)));
        assert!(!raster.shows_preview(page, 1, &ids, turn) || raster.job.is_none());
        // The drag over: the pictures go.
        pass(&mut raster, None);
        assert!(raster.move_layers.is_none());
    }

    /// #5757: with the objects shown as an outline while they move, the
    /// pictures of the move are drawn while it lasts, and the frame it is
    /// let go shows the objects at their new place at once, in the picture
    /// shown while the page is drawn anew (it showed them where they were
    /// until then).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_move_let_go_shows_the_objects_at_their_new_place_at_once() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let mut big = tracedraw_core::Shape::new(
            ShapeId(8),
            tracedraw_core::ShapeKind::Rect {
                rect: tracedraw_core::geometry::Rect::new(10.0, 5.0, 50.0, 45.0),
                radius: 0.0,
                corners: None,
            },
        );
        big.fill = tracedraw_core::Fill::Solid(tracedraw_core::Color::rgb8(20, 20, 200));
        big.stroke = None;
        doc.pages[0].layers[0].shapes = vec![big];
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 200.0));
        let view = View {
            zoom: 4.0,
            origin: egui::pos2(0.0, 200.0),
        };
        let mut raster = Raster {
            turns: Some(&TURNS),
            threaded: true,
            ..Default::default()
        };
        // Read release pixels from their actual patch or full upload.
        let pass = |raster: &mut Raster, doc: &Document, revision: u64| {
            let mut sets = Vec::new();
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                raster.texture(ui.ctx(), doc, page, &view, rect, None, revision, false, false, false, false, None, None);
            });
            for ds in full.textures_delta.set.values() {
                for d in ds {
                    let egui::ImageData::Color(c) = &d.image;
                    sets.push((d.pos, c.clone()));
                }
            }
            full.textures_delta.clear();
            sets
        };
        pass(&mut raster, &doc, 1);
        for _ in 0..500 {
            pass(&mut raster, &doc, 1);
            if raster.job.is_none() && raster.key.as_ref().is_some_and(|k| k.revision == 1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let ids = vec![ShapeId(8)];
        let shift = Affine::translate((40.0, 0.0));
        let mut ready = false;
        for _ in 0..500 {
            raster.move_hint = Some((ids.clone(), shift));
            pass(&mut raster, &doc, 1);
            if matches!(raster.move_layers.as_ref().map(|l| &l.state), Some(MoveLayersState::Ready { .. })) {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(ready, "the pictures of the move came in");
        // Let go: the drawing as the move left it.
        let mut moved = doc.clone();
        moved.pages[0].layers[0].shapes[0].transform = shift;
        raster.move_hint = None;
        raster.move_commit = Some((1, 2));
        let sets = pass(&mut raster, &moved, 2);
        assert!(sets.iter().any(|(at, _)| at.is_some()), "the move uploads changed pixels at once");
        let key = raster.key.clone().expect("a picture");
        let colour = |x: f64, y: f64| {
            // The page's origin is at `offset` from the canvas's corner.
            let px = (f64::from(key.offset.x) + x * 4.0) as usize;
            let row = (f64::from(key.offset.y) - y * 4.0) as usize;
            sets.iter().find_map(|(at, picture)| {
                let [left, top] = at.unwrap_or([0, 0]);
                let x = px.checked_sub(left)?;
                let y = row.checked_sub(top)?;
                (x < picture.size[0] && y < picture.size[1]).then(|| picture.pixels[y * picture.size[0] + x])
            }).expect("release contains the sampled position")
        };
        // Where the square went: blue; where it was: the white page.
        let at_new = colour(70.0, 25.0);
        let at_old = colour(20.0, 25.0);
        assert!(at_new.b() > 150 && at_new.r() < 60, "{at_new:?}");
        assert!(at_old.r() > 200 && at_old.b() > 200, "{at_old:?}");
        assert!(raster.move_layers.is_none(), "let go of");
    }

    /// #4291: with a margin the picture reaches past the canvas on every
    /// side, so after a short pan the picture shown still covers the whole
    /// canvas, sharp, until the next one comes; the Pixels view has none.
    #[test]
    fn a_short_pan_stays_inside_the_pictures_margin() {
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
        let mut raster = Raster {
            margin: 24,
            ..Default::default()
        };
        let mut pass = |raster: &mut Raster, view: &View, dpi: Option<f64>| {
            let mut out = None;
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                out = raster.texture(
                    ui.ctx(),
                    &doc,
                    page,
                    view,
                    rect,
                    None,
                    1,
                    false,
                    false,
                    false,
                    false,
                    None,
                    dpi,
                );
            });
            full.textures_delta.clear();
            out
        };
        let view = View {
            zoom: 4.0,
            origin: egui::pos2(0.0, 300.0),
        };
        let (_, at) = pass(&mut raster, &view, None).expect("picture");
        assert_eq!(at, rect.expand(24.0), "the picture reaches past the canvas");
        assert_eq!(raster.texture.as_ref().map(|t| t.size()), Some([448, 348]));
        let shown = raster.page_rect.expect("page rect");
        let visible = view.visible_page_rect(rect);
        assert!(shown.x0 < visible.x0 && shown.y0 < visible.y0 && shown.x1 > visible.x1 && shown.y1 > visible.y1);
        // Panned 20 points: the last picture, moved, still covers the canvas.
        let panned = View {
            origin: view.origin + egui::vec2(20.0, -15.0),
            ..view
        };
        let (_, at) = pass(&mut raster, &panned, None).expect("the last picture meanwhile");
        assert!(at.contains_rect(rect), "{at:?} covers {rect:?}");
        // The Pixels view: no margin.
        let mut raster = Raster {
            margin: 24,
            ..Default::default()
        };
        pass(&mut raster, &view, Some(96.0)).expect("pixels view");
        let win = pixel_window(&view, rect, 96.0, 1.0).expect("window");
        assert_eq!(
            raster.texture.as_ref().map(|t| t.size()),
            Some([win.w as usize, win.h as usize])
        );
    }

    /// #4475: the picture counts as the live drag preview only when it
    /// was drawn for the drag as it stands: same objects, same move,
    /// same drawing state.
    #[test]
    fn a_picture_shows_the_preview_only_for_its_own_drag() {
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let view = View {
            zoom: 4.0,
            origin: egui::pos2(0.0, 300.0),
        };
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
        let mut raster = Raster::default();
        let ids = vec![ShapeId(7)];
        let t = Affine::translate((5.0, 0.0));
        assert!(!raster.shows_preview(page, 1, &ids, t), "nothing drawn yet");
        let mut drawn = false;
        for _ in 0..400 {
            let _ = raster.texture(
                &ctx,
                &doc,
                page,
                &view,
                rect,
                Some((ids.clone(), t)),
                1,
                false,
                false,
                false,
                false,
                None,
                None,
            );
            if raster.shows_preview(page, 1, &ids, t) {
                drawn = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(drawn, "the render of this drag is shown");
        assert!(!raster.shows_preview(page, 1, &ids, Affine::translate((6.0, 0.0))));
        assert!(!raster.shows_preview(page, 2, &ids, t));
        assert!(!raster.shows_preview(page, 1, &[ShapeId(8)], t));
    }

    /// The browser has no clock behind std::time: asking it the time
    /// panics, and the page froze on the first drawing it showed. Code
    /// outside tests asks web_time instead (mcp_link is not in the web
    /// build).
    #[test]
    fn the_web_build_never_asks_std_for_the_time() {
        fn scan(dir: &std::path::Path, found: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).expect("src").flatten() {
                let p = e.path();
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if p.is_dir() {
                    scan(&p, found);
                    continue;
                }
                if !name.ends_with(".rs") || name.ends_with("_tests.rs") || name == "mcp_link.rs" {
                    continue;
                }
                let text = std::fs::read_to_string(&p).expect("source");
                for (i, line) in text.lines().enumerate() {
                    if line.trim_start().starts_with("#[cfg(test)]") {
                        break;
                    }
                    if line.contains(concat!("std::time::", "Instant::now"))
                        || line.contains(concat!("std::time::", "SystemTime::now"))
                    {
                        found.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
        let mut found = Vec::new();
        scan(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(found.is_empty(), "use web_time: {found:?}");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn dropping_or_parking_a_raster_cancels_its_workers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc};

        for (park, preview) in [(true, false), (false, false), (false, true)] {
            let foreground = Arc::new(AtomicBool::new(false));
            let backdrop = Arc::new(AtomicBool::new(false));
            let mut raster = Raster {
                job: Some(Job {
                    pan_parts: None,
                    fine: false,
                    key: Key {
                        revision: 1,
                        page: PageId(1),
                        zoom: 1.0,
                        ppp: 1.0,
                        offset: egui::Vec2::ZERO,
                        size: (1, 1),
                        draft: true,
                        quality: ViewQuality::default(),
                        preview: None,
                        wireframe: false,
                        simulate_overprints: false,
                        complex_effects: false,
                        proof: false,
                        focus: None,
                        pixels: None,
                    },
                    page_rect: None,
                    rx: mpsc::channel().1,
                    cancel: foreground.clone(),
                    bands: None,
                    incoming: None,
                    arrived: Vec::new(),
                    approximate: None,
                    pan_viewport_ready: None,
                    size: (1, 1),
                    filter: TextureOptions::LINEAR,
                }),
                backdrop_job: Some(BackJob {
                    key: BackKey {
                        revision: 1,
                        page: PageId(1),
                        area: [0, 0, 1, 1],
                        size: (1, 1),
                        wireframe: false,
                        simulate_overprints: false,
                        complex_effects: false,
                        proof: false,
                        quality: ViewQuality::default(),
                    },
                    page_rect: tracedraw_core::geometry::Rect::new(0.0, 0.0, 1.0, 1.0),
                    rx: mpsc::channel().1,
                    cancel: backdrop.clone(),
                }),
                ..Default::default()
            };

            if preview {
                let pending = Arc::new(AtomicBool::new(false));
                raster.move_layers = Some(Box::new(MoveLayers {
                    key: raster.job.as_ref().unwrap().key.clone(),
                    ids: Default::default(),
                    state: MoveLayersState::Drawing {
                        rx: mpsc::channel().1,
                        cancel: pending.clone(),
                    },
                    last_move: None,
                }));
                raster.job.as_mut().unwrap().key.preview = Some((Default::default(), [0.; 6]));
                raster.retire_drag_preview();
                assert!(pending.load(Ordering::Relaxed));
                assert!(matches!(raster.move_layers.as_ref().map(|l| &l.state),
                    Some(MoveLayersState::Refused)));
                assert!(foreground.load(Ordering::Relaxed));
                assert!(raster.job.is_none());
                assert!(!backdrop.load(Ordering::Relaxed));
                continue;
            }
            raster.retire_drag_preview();
            assert!(!foreground.load(Ordering::Relaxed), "ordinary page render survives");
            assert!(!backdrop.load(Ordering::Relaxed));
            if park {
                raster.cancel_pending();
                assert!(raster.job.is_none() && raster.backdrop_job.is_none());
            } else {
                drop(raster);
            }
            assert!(foreground.load(Ordering::Relaxed));
            assert!(backdrop.load(Ordering::Relaxed));
        }
    }

    /// #3903: when the drawing's revision moves on while a render job for an
    /// earlier revision is still running on its thread, the obsolete job is
    /// told to give up once the drawing rests at the new revision, instead
    /// of running to completion and uploading an outdated picture, and the
    /// latest revision renders right after.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_newer_revision_cancels_a_stale_render_in_flight() {
        use tracedraw_core::document::ShapeKind;
        use tracedraw_core::{Color, Fill, Shape};
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let mut doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let layer = doc.pages[0].layers[0].id;
        let mut box_shape = Shape::new(
            ShapeId(1),
            ShapeKind::Rect {
                rect: tracedraw_core::geometry::Rect::new(10.0, 10.0, 40.0, 30.0),
                radius: 0.0,
                corners: None,
            },
        );
        box_shape.fill = Fill::Solid(Color::rgb8(200, 40, 40));
        doc.layer_mut(layer).unwrap().shapes.push(box_shape);
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let view = View::default();
        let hold = std::sync::Arc::new(std::sync::Mutex::new(()));
        let mut raster = Raster {
            turns: Some(&TURNS),
            threaded: true,
            hold: Some(hold.clone()),
            ..Default::default()
        };
        let mut frame = |raster: &mut Raster, revision: u64| {
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                raster.texture(
                    ui.ctx(),
                    &doc,
                    page,
                    &view,
                    rect,
                    None,
                    revision,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
            });
            full.textures_delta.clear();
        };
        frame(&mut raster, 1);
        assert_eq!(raster.shown_revision(), Some(1));
        let renders = raster.render_count();

        let held = hold.lock().expect("lock");
        frame(&mut raster, 2);
        assert_eq!(raster.render_count(), renders + 1);
        assert!(!raster
            .job
            .as_ref()
            .expect("job 2")
            .cancel
            .load(std::sync::atomic::Ordering::Relaxed));
        // While the drawing changes every frame (a drag), job 2 goes on:
        // giving up at each change would never let a picture come
        // (#4233).
        for rev in 3..=5 {
            frame(&mut raster, rev);
            assert_eq!(raster.render_count(), renders + 1);
            assert!(
                !raster
                    .job
                    .as_ref()
                    .expect("still job 2")
                    .cancel
                    .load(std::sync::atomic::Ordering::Relaxed),
                "revision {rev}: the drag goes on, job 2 keeps drawing"
            );
        }
        // Once the drawing rests at revision 5, the stale job gives up.
        let mut given_up = false;
        for _ in 0..30 {
            frame(&mut raster, 5);
            assert_eq!(raster.render_count(), renders + 1);
            if raster
                .job
                .as_ref()
                .expect("still job 2")
                .cancel
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                given_up = true;
                break;
            }
        }
        assert!(given_up, "revision 5 rested: stale job 2 should give up");
        drop(held);
        let mut settled = false;
        for _ in 0..400 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            frame(&mut raster, 5);
            assert_ne!(
                raster.shown_revision(),
                Some(2),
                "cancelled revision 2 must not overwrite the shown picture"
            );
            if raster.shown_revision() == Some(5) && raster.job.is_none() {
                settled = true;
                break;
            }
        }
        assert!(settled, "revision 5 rendered once job 2 aborted");
        assert_eq!(raster.render_count(), renders + 2);
    }

    /// #4597: the bands of a progressive render, converted once as they
    /// arrive (in any order), make the same final picture as converting
    /// the whole page again; bands that miss a row, or of another width,
    /// leave the final picture to a fresh conversion.
    #[test]
    fn converted_bands_make_the_final_picture() {
        let mut pm = tiny_skia::Pixmap::new(5, 6).unwrap();
        for (i, p) in pm.pixels_mut().iter_mut().enumerate() {
            let v = (i * 7 % 256) as u8;
            *p = tiny_skia::PremultipliedColorU8::from_rgba(v / 2, v / 3, v / 4, v).unwrap();
        }
        let rows = |y0: u32, y1: u32| {
            (y0, try_image_rows(&pm, y0 as usize..y1 as usize, None).unwrap().into())
        };
        let whole = BandedPicture::new([5, 6], vec![rows(4, 6), rows(0, 2), rows(2, 4)])
            .expect("every row came");
        let made = whole.assemble().expect("display pixels");
        assert_eq!(made.pixels, to_image(&pm, None).pixels);
        assert_eq!(made.size, [5, 6]);
        assert!(BandedPicture::new([5, 6], vec![rows(0, 4)]).is_none(), "two rows missing");
        assert!(BandedPicture::new([4, 6], vec![rows(0, 6)]).is_none(), "another width");
    }

    /// #4335: a render that had finished drawing when it was told to give
    /// up, its picture already waiting, does not replace the picture shown
    /// nor its revision.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_finished_render_told_to_give_up_is_not_shown() {
        let ctx = Context::default();
        let doc = Document::new("t", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(320.0, 200.0));
        let view = View::default();
        let mut raster = Raster::default();
        let mut frame = |raster: &mut Raster, revision: u64| {
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                raster.texture(
                    ui.ctx(),
                    &doc,
                    page,
                    &view,
                    rect,
                    None,
                    revision,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                );
            });
            full.textures_delta.clear();
        };
        frame(&mut raster, 1);
        assert_eq!(raster.shown_revision(), Some(1));
        let mut key = raster.key.clone().expect("a key");
        key.revision = 2;
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Some((JobPicture::Whole(ColorImage::filled([4, 4], egui::Color32::RED)), 0.1, false)))
            .expect("sent");
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        raster.job = Some(Job {
            pan_parts: None,
            key,
            page_rect: None,
            rx,
            cancel,
            bands: None,
            incoming: None,
            arrived: Vec::new(),
            approximate: None,
            pan_viewport_ready: None,
            size: (4, 4),
            filter: TextureOptions::LINEAR,
            fine: false,
        });
        raster.threaded = true;
        frame(&mut raster, 3);
        assert_ne!(raster.shown_revision(), Some(2), "the given-up picture was shown");
    }
}

#[cfg(test)]
#[test]
fn transform_preview_stale_picture_does_not_hide_outline() {
    let ctx = Context::default();
    let mut raster = Raster::default();
    let page = Document::default().pages[0].id;
    let id = ShapeId(1);
    let first = Affine::translate((10.0, 20.0));
    let second = Affine::translate((40.0, 50.0));
    let key = Key {
        revision: 1,
        page,
        zoom: 1.0,
        ppp: 1.0,
        offset: egui::Vec2::ZERO,
        size: (1, 1),
        draft: true,
        quality: ViewQuality::default(),
        preview: Some(([id].into_iter().collect(), first.as_coeffs())),
        wireframe: false,
        simulate_overprints: false,
        complex_effects: false,
        proof: false,
        focus: None,
        pixels: None,
    };
    raster.take_picture(
        &ctx,
        ColorImage::filled([1, 1], egui::Color32::WHITE),
        TextureOptions::NEAREST,
        key.clone(),
        None,
    );
    let texture = raster.texture.as_ref().expect("picture").id();
    assert!(raster.shows_transform(texture, page, 1, &[id], first));
    assert!(!raster.shows_transform(texture, page, 1, &[id], second));
    assert!(!raster.shows_transform(texture, page, 1, &[ShapeId(2)], first));
    assert!(!raster.shows_transform(texture, page, 2, &[id], first));
    raster.picture_failed = true;
    assert!(!raster.shows_transform(texture, page, 1, &[id], first));
}

// Headless frames have no backend to consume the texture operations.
// Keep them available for assertions, then acknowledge them on every exit.
#[cfg(all(test, not(target_arch = "wasm32")))]
struct TestFrame(egui::FullOutput);

#[cfg(all(test, not(target_arch = "wasm32")))]
impl std::ops::Deref for TestFrame {
    type Target = egui::FullOutput;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
impl Drop for TestFrame {
    fn drop(&mut self) {
        self.0.textures_delta.clear();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
fn test_frame(ctx: &egui::Context, input: egui::RawInput, paint: impl FnMut(&mut egui::Ui)) -> TestFrame {
    TestFrame(ctx.run_ui(input, paint))
}

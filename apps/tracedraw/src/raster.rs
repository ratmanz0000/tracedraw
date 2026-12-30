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
#[path = "raster_motion.rs"]
mod motion;
use motion::PanMotion;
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

/// How long the view must rest, seconds, before a moved view is
/// rendered anew instead of showing the last render moved into place.
pub const SETTLE_SECONDS: f64 = 0.12;

// A cached canvas is already antialiased at its own scale. When zooming in,
// enlarge those texels without mixing them while the next render is pending.
const CANVAS_FILTER: TextureOptions = TextureOptions {
    magnification: egui::TextureFilter::Nearest,
    ..TextureOptions::LINEAR
};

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

// The small overview always covers the entire drawing. Spend the one
// existing wide texture on the sheet when distant artwork would noticeably
// reduce its density. Keep this choice independent of camera motion.
#[cfg(not(target_arch = "wasm32"))]
fn wide_plan(
    drawing: tracedraw_core::geometry::Rect,
    sheet: tracedraw_core::geometry::Rect,
    side: usize,
) -> Option<(tracedraw_core::geometry::Rect, f64, u32, u32)> {
    let limit = side.min(6144) as f64;
    let fit = |area: tracedraw_core::geometry::Rect| {
        let (w, h) = (area.width(), area.height());
        if !(w.is_finite() && w > 0. && h.is_finite() && h > 0.) {
            return None;
        }
        // Account for rounding both sides up to whole texels.
        let scale = ((limit - 1.) / w.max(h))
            .min(((16_750_000. - 2. * limit) / (w * h)).sqrt());
        if !scale.is_finite() || scale <= 0. {
            return None;
        }
        Some((area, scale, (w * scale).ceil() as u32, (h * scale).ceil() as u32))
    };
    let full = fit(drawing)?;
    // Avoid losing wide coverage for a narrow overhang or a shadow.
    fit(sheet).filter(|s| s.1 > full.1 * 1.15).or(Some(full))
}

// Aim the single lower-resolution crop just beyond the sharp reserve.
#[cfg(not(target_arch = "wasm32"))]
fn leading_strip(rect: Rect, step: egui::Vec2) -> Rect {
    let shift = step * (PanMotion::RESERVE_STEPS + 1.);
    let mut crop = rect.translate(shift.clamp(-rect.size() * 0.55, rect.size() * 0.55));
    // Cover the edge exposing the larger area. The other edge still
    // has exact tiles and the persistent wide backdrop.
    if step.y.abs() * rect.width() >= step.x.abs() * rect.height() {
        if step.y > 0. { crop.min.y = crop.max.y - rect.height() * 0.32; }
        else { crop.max.y = crop.min.y + rect.height() * 0.32; }
    } else if step.x > 0. {
        crop.min.x = crop.max.x - rect.width() * 0.32;
    } else {
        crop.max.x = crop.min.x + rect.width() * 0.32;
    }
    crop
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn forecast_covers_only_the_leading_edge() {
    let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3408., 1893.));
    for step in [egui::vec2(200., 0.), egui::vec2(-200., 0.),
        egui::vec2(175., -210.), egui::vec2(-175., 210.)] {
        let crop = leading_strip(screen, step);
        let future = screen.translate(step * 3.);
        assert!(future.expand(0.01).contains_rect(crop));
        assert!(crop.area() < 0.33 * screen.area());
        assert!((crop.center() - future.center()).dot(step) > 0.);
    }
}

// A single resident crop, on a half-octave ladder above the page texture.
// Spend spare pixels on pan margin only after reserving the visible detail.
#[cfg(not(target_arch = "wasm32"))]
fn detail_plan(view: &View, rect: Rect, ppp: f32, side: usize, base: f64)
    -> Option<(tracedraw_core::geometry::Rect, f64, u32, u32)>
{
    const PIXELS: f64 = 5_242_880.;
    let device = view.zoom as f64 * ppp as f64;
    if !(base > 0. && device >= base * std::f64::consts::SQRT_2 && device.is_finite()) {
        return None;
    }
    let visible = view.visible_page_rect(rect);
    let (w, h) = (visible.width(), visible.height());
    if !(w > 0. && h > 0.) { return None; }
    let level = ((device / base).log2() * 2.).floor() * 0.5;
    // Leave one pixel per axis for rounding, even on a 4K display.
    let capacity = ((side.min(3072) as f64 - 1.) / w.max(h))
        .min(((PIXELS - 6144.) / (w * h)).sqrt());
    let scale = (base * level.exp2()).min(capacity / 1.06);
    if !scale.is_finite() || scale <= base * 1.15 { return None; }
    let margin = ((capacity / scale).min(1.4) - 1.) * 0.5;
    let crop = view.visible_page_rect(rect.expand2(rect.size() * margin as f32));
    let width = (crop.width() * scale).ceil() as u32;
    let height = (crop.height() * scale).ceil() as u32;
    if width.max(height) as usize > side.min(3072) || width as u64 * height as u64 > PIXELS as u64 {
        return None;
    }
    Some((crop, scale, width, height))
}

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

#[cfg(not(target_arch = "wasm32"))]
impl BackKey {
    // The raster size depends on window layout. The mapped document area
    // and all rendering options still have to match before reprojecting it.
    fn same_content(&self, other: &Self) -> bool {
        self == &Self { size: self.size, ..other.clone() }
    }
}

/// A provisional view of part or all of a drawing (see [`Raster::backdrop`]).
#[cfg(not(target_arch = "wasm32"))]
struct Backdrop {
    texture: TextureHandle,
    key: BackKey,
    page_rect: tracedraw_core::geometry::Rect,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum BackKind { Overview, Wide, Detail }

/// Only the overview must cover the entire drawing. The other levels
/// refine its pixels on the sheet and near the camera, respectively.
/// They are alternate inputs to the same gap compositor, never exact tiles.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct BackdropLevels {
    overview: Option<Backdrop>,
    wide: Option<Backdrop>,
    detail: Option<Backdrop>,
}

#[cfg(not(target_arch = "wasm32"))]
impl BackdropLevels {
    fn install(&mut self, ctx: &Context, job: &BackJob, image: ColorImage) {
        let slot = match job.kind {
            BackKind::Overview => &mut self.overview,
            BackKind::Wide => &mut self.wide,
            BackKind::Detail => &mut self.detail,
        };
        let texture = match slot.take() {
            Some(mut old) => {
                old.texture.set(image, TextureOptions::LINEAR);
                old.texture
            }
            None => ctx.load_texture("page backdrop", image, TextureOptions::LINEAR),
        };
        *slot = Some(Backdrop { texture, key: job.key.clone(), page_rect: job.page_rect });
    }

    fn upgrades(&self, view: View) -> impl Iterator<Item = (TextureId, Rect)> + '_ {
        [self.detail.as_ref(), self.wide.as_ref()].into_iter().flatten()
            .filter(|level| self.overview.as_ref().is_some_and(|base| base.key.same_content(&level.key)))
            .map(move |level| (level.texture.id(), view.rect_to_screen(level.page_rect)))
    }
}

/// A backdrop being drawn on its thread.
#[cfg(not(target_arch = "wasm32"))]
struct BackJob {
    kind: BackKind,
    // Actual upload size. BackKey::size describes only the overview.
    size: (u32, u32),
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
                && img.resolution() == [sw as usize, sh as usize]
            {
                let (cx, cy) = ((px - sx) as usize, (py - sy) as usize);
                let mut pixels = Vec::with_capacity(w as usize * h as usize);
                for row in 0..h as usize {
                    let from = (cy + row) * sw as usize + cx;
                    pixels.extend_from_slice(&img.pixels()[from..from + w as usize]);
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
    bands: Option<PreviewInbox>,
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
        image: pan_parts::Viewport,
        bounds: [u32; 4],
        reused: Option<[u32; 4]>,
        ppp: f32,
    },
    /// The viewport was sent already. No additional texture to upload.
    PanViewportOnly,
    /// The viewport was sent first. Only the newly exposed strips follow.
    PanReserve(pan_parts::Reserve),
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

/// Turns to render on a thread: one foreground page job at a time in the whole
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
    /// At most one completed viewport may still be filling the CPU tile cache.
    pan_reserve: bool,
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
impl TurnState {
    /// Return whether a foreground request was already waiting.
    fn finish_foreground(&mut self) -> bool {
        self.busy = false;
        let waiting = std::mem::take(&mut self.current_waits);
        if waiting {
            self.kept_until = Some(web_time::Instant::now() + KEEP_FOR_CURRENT);
        }
        waiting
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Turns {
    const fn new() -> Self {
        Turns(std::sync::Mutex::new(TurnState {
            busy: false,
            pan_reserve: false,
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
    /// Decide the wakeup under the same guard. A busy worker repaints on
    /// completion, but a reserved turn has no worker to wake this window.
    fn take_or_retry(&'static self, current: bool) -> Result<Turn, Option<std::time::Duration>> {
        let mut st = match self.0.try_lock() {
            Ok(st) => st,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            // The holder may be returning the last turn. Schedule our own
            // retry instead of relying on a repaint that may already have fired.
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(Some(std::time::Duration::from_millis(1)));
            }
        };
        if st.busy {
            st.current_waits |= current;
            return Err(None);
        }
        if !current {
            if let Some(t) = st.kept_until {
                let wait = t.saturating_duration_since(web_time::Instant::now());
                if !wait.is_zero() {
                    return Err(Some(wait));
                }
            }
        }
        st.busy = true;
        #[cfg(test)]
        if !current {
            st.to_others += 1;
        }
        if current {
            st.current_waits = false;
            st.kept_until = None;
        }
        Ok(Turn { turns: self, kind: TurnKind::Foreground })
    }

    #[cfg(test)]
    fn take(&'static self, current: bool) -> Option<Turn> {
        self.take_or_retry(current).ok()
    }
}

/// A job's turn, given back when it is dropped.
#[cfg(not(target_arch = "wasm32"))]
struct Turn {
    turns: &'static Turns,
    kind: TurnKind,
}

#[cfg(not(target_arch = "wasm32"))]
enum TurnKind {
    Foreground,
    PanReserve,
    Released,
}

#[cfg(not(target_arch = "wasm32"))]
impl Turn {
    /// Give priority back to the window before it can receive the viewport.
    /// The same worker may finish cheap cache-only work under a separate
    /// permit. Never wait for that permit or queue another snapshot.
    fn begin_pan_reserve(&mut self) -> bool {
        if !matches!(self.kind, TurnKind::Foreground) { return false; }
        let mut st = self.turns.state();
        if st.finish_foreground() || st.pan_reserve {
            self.kind = TurnKind::Released;
            return false;
        }
        st.pan_reserve = true;
        self.kind = TurnKind::PanReserve;
        true
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Turn {
    fn drop(&mut self) {
        match self.kind {
            TurnKind::Foreground => { self.turns.state().finish_foreground(); }
            TurnKind::PanReserve => self.turns.state().pan_reserve = false,
            TurnKind::Released => {}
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
    // A discarded CPU seed does not change the GPU tile's alignment.
    #[cfg(not(target_arch = "wasm32"))]
    stable_gpu_tile: bool,
    bytes: u64,
    #[cfg(not(target_arch = "wasm32"))]
    parked_at: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl Level {
    fn trace_eviction(&self, store: &str, reason: &str, limit: u64) {
        if edge_trace_enabled() {
            log::info!(target: "tracedraw::edge_trace",
                "texture evict ms={} store={store} reason={reason} id={:?} revision={} zoom={:.5} size={:?} bytes={} byte_limit={limit} committed={}",
                edge_trace_ms(), self.texture.id(), self.key.revision, self.key.zoom,
                self.key.size, self.bytes, self.committed_viewport);
        }
    }

    fn other_textures(&self) -> impl Iterator<Item = (&Key, tracedraw_core::geometry::Rect, &TextureHandle)> {
        self.pieces.iter().map(|p| (&p.key, p.area, &p.texture))
            .chain(self.display_pieces.iter().map(|(key, area, texture)| (key, *area, texture)))
    }

    fn textures(&self) -> impl Iterator<Item = &TextureHandle> {
        std::iter::once(&self.texture).chain(self.other_textures().map(|(_, _, texture)| texture))
    }

    fn discard_cpu_pixels(&mut self) {
        if let Some(pixels) = self.pixels.take() {
            self.stable_gpu_tile = true;
            self.bytes -= pixels.pixels().len() as u64 * 4;
        }
        for piece in self.pieces.drain(..) {
            self.bytes -= piece.pixels.pixels().len() as u64 * 4;
            self.display_pieces.push((piece.key, piece.area, piece.texture));
        }
    }
}

// A returning view can borrow the same tiles as an earlier parked mosaic.
// A handle clone shares a GPU texture. An Arc clone shares a CPU seed.
// Track their lifetimes independently, and only build the ledger if the
// pessimistic per-level totals could affect a pressure decision.
#[derive(Default)]
struct ParkedUsage {
    bytes: u128,
    #[cfg(not(target_arch = "wasm32"))]
    textures: std::collections::HashMap<TextureId, usize>,
    #[cfg(not(target_arch = "wasm32"))]
    seeds: std::collections::HashMap<*const ColorImage, usize>,
}

impl ParkedUsage {
    fn new<'a>(levels: impl Iterator<Item = &'a Level> + Clone, _threshold: u64) -> Self {
        let mut usage = Self {
            bytes: levels.clone().map(|l| u128::from(l.bytes)).sum(),
            ..Default::default()
        };
        #[cfg(not(target_arch = "wasm32"))]
        if usage.bytes > u128::from(_threshold) {
            for level in levels {
                let shared = usage.shared_bytes(level, true, true);
                usage.bytes -= shared;
            }
        }
        usage
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn shared_bytes(&mut self, level: &Level, adding: bool, include_gpu: bool) -> u128 {
        if !adding && self.textures.is_empty() { return 0; }
        let shared = |count: &mut usize| {
            if adding {
                *count += 1;
                *count > 1
            } else {
                *count -= 1;
                *count != 0
            }
        };
        let mut bytes = 0;
        if include_gpu {
            for tex in level.textures() {
                if shared(self.textures.entry(tex.id()).or_default()) {
                    bytes += tex.byte_size() as u128;
                }
            }
        }
        for seed in level.pixels.iter().chain(level.pieces.iter().map(|p| &p.pixels)) {
            if shared(self.seeds.entry(std::sync::Arc::as_ptr(seed)).or_default()) {
                bytes += seed.pixels().len() as u128 * 4;
            }
        }
        bytes
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn discard_cpu(&mut self, level: &mut Level) {
        let shared = self.shared_bytes(level, false, false);
        let before = level.bytes;
        level.discard_cpu_pixels();
        self.bytes -= u128::from(before - level.bytes) - shared;
    }

    fn evict(&mut self, level: Level) {
        #[cfg(not(target_arch = "wasm32"))]
        let shared = self.shared_bytes(&level, false, true);
        #[cfg(target_arch = "wasm32")]
        let shared = 0;
        self.bytes -= u128::from(level.bytes) - shared;
    }
}

/// Evict from the front, relinquishing CPU seeds first.
fn trim_kept_levels(levels: &mut Vec<Level>, max_count: usize, max_bytes: u64) {
    let excess = levels.len().saturating_sub(max_count);
    #[cfg(not(target_arch = "wasm32"))]
    let store = if max_count == PAN_PICTURES_KEPT { "pan" } else { "zoom" };
    #[cfg(not(target_arch = "wasm32"))]
    for level in &levels[..excess] {
        level.trace_eviction(store, "count-limit", max_bytes);
    }
    levels.drain(..excess);
    let mut usage = ParkedUsage::new(levels.iter(), max_bytes);
    #[cfg(not(target_arch = "wasm32"))]
    for level in levels.iter_mut() {
        if usage.bytes <= u128::from(max_bytes) { break; }
        usage.discard_cpu(level);
    }
    while usage.bytes > u128::from(max_bytes) && !levels.is_empty() {
        #[cfg(not(target_arch = "wasm32"))]
        levels[0].trace_eviction(store, "byte-limit", max_bytes);
        usage.evict(levels.remove(0));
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
/// With stable spare memory, allow one extra 96 MiB of parked surfaces.
/// Keep a hard cap even on hosts reporting a large amount of free RAM.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
enum RetentionBudget {
    Critical,
    Reduced,
    #[default]
    Separate,
    Shared,
    Expanded,
}

#[cfg(all(not(target_arch = "wasm32"), any(test, windows, target_os = "linux")))]
#[derive(Default)]
struct RetentionPressure {
    budget: RetentionBudget,
    recovery: Option<(RetentionBudget, u8)>,
}

#[cfg(all(not(target_arch = "wasm32"), any(test, windows, target_os = "linux")))]
impl RetentionPressure {
    fn sample(&mut self, headroom: Option<u64>, may_expand: bool) -> RetentionBudget {
        const SAFETY_RESERVE: u64 = 768 << 20;
        const CRITICAL_RESERVE: u64 = 384 << 20;
        let Some(free) = headroom else {
            self.recovery = None;
            return self.budget;
        };
        let next = match free {
            ..=CRITICAL_RESERVE => RetentionBudget::Critical,
            ..=SAFETY_RESERVE => RetentionBudget::Reduced,
            free if may_expand
                && (free >= (4 << 30)
                    || (self.budget == RetentionBudget::Expanded && free >= (3 << 30))) =>
            {
                RetentionBudget::Expanded
            }
            free if may_expand
                && (free >= (2 << 30)
                    || (self.budget >= RetentionBudget::Shared && free >= (1 << 30))) =>
            {
                RetentionBudget::Shared
            }
            _ => RetentionBudget::Separate,
        };
        if next <= self.budget {
            self.budget = next;
            self.recovery = None;
        } else {
            let count = self.recovery.filter(|&(previous, _)| previous == next)
                .map_or(1, |(_, count)| count + 1);
            if count >= 3 {
                self.budget = next;
                self.recovery = None;
            } else {
                self.recovery = Some((next, count));
            }
        }
        self.budget
    }
}

#[cfg(all(not(test), not(target_arch = "wasm32")))]
fn retained_texture_budget(_ctx: &Context) -> RetentionBudget {
    // Read /proc or ask the OS off the frame thread. One watcher serves all
    // raster views. Start on the first canvas frame so the pressure history
    // can warm up before the first zoom or pan fills the cache.
    #[cfg(all(not(test), any(windows, target_os = "linux")))]
    let budget = {
        use std::sync::atomic::{AtomicU8, Ordering};
        static BUDGET: AtomicU8 = AtomicU8::new(RetentionBudget::Separate as u8);
        static WATCH: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        WATCH.get_or_init(|| {
            let ctx = _ctx.clone();
            let watcher = std::thread::Builder::new()
                .name("texture-cache-pressure".into())
                .spawn(move || {
                    let mut pressure = RetentionPressure::default();
                    let mut previous = None;
                    loop {
                        let headroom = tracedraw_render::render_memory_headroom().map(|n| n as u64);
                        let may_expand = cfg!(target_pointer_width = "64");
                        let budget = pressure.sample(headroom, may_expand);
                        let state = (budget, headroom.is_some(), pressure.recovery);
                        if edge_trace_enabled() && previous != Some(state) {
                            log::info!(target: "tracedraw::edge_trace",
                                "texture pressure ms={} headroom_mib={:?} may_expand={may_expand} budget={budget:?} recovery={:?}",
                                edge_trace_ms(), headroom.map(|n| n >> 20), pressure.recovery);
                        }
                        previous = Some(state);
                        if BUDGET.swap(budget as u8, Ordering::Relaxed) != budget as u8 {
                            ctx.request_repaint();
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                });
            if let Err(error) = watcher {
                log::warn!("Texture cache pressure watcher unavailable, keeping separate budgets: {error}");
            }
        });
        BUDGET.load(Ordering::Relaxed)
    };
    #[cfg(any(test, not(any(windows, target_os = "linux"))))]
    let budget = RetentionBudget::Separate as u8;
    match budget {
        value if value == RetentionBudget::Critical as u8 => RetentionBudget::Critical,
        value if value == RetentionBudget::Reduced as u8 => RetentionBudget::Reduced,
        value if value == RetentionBudget::Shared as u8 => RetentionBudget::Shared,
        value if value == RetentionBudget::Expanded as u8 => RetentionBudget::Expanded,
        _ => RetentionBudget::Separate,
    }
}

fn scale_distance(scale: f32, target: f32) -> f32 {
    (scale / target).max(target / scale)
}

/// Select the closest scale covering the entire view, in one pass (#3894).
fn nearest_level<T>(
    pictures: impl IntoIterator<Item = (T, f32, tracedraw_core::geometry::Rect)>,
    zoom: f32,
    visible: tracedraw_core::geometry::Rect,
) -> Option<T> {
    let slack = 1e-6 * (visible.width() + visible.height()).max(1.0);
    pictures.into_iter()
        .filter(|(_, z, r)| *z > 0.0 && zoom > 0.0
            && r.x0 <= visible.x0 + slack && r.y0 <= visible.y0 + slack
            && r.x1 >= visible.x1 - slack && r.y1 >= visible.y1 - slack)
        .min_by(|a, b| scale_distance(a.1, zoom).total_cmp(&scale_distance(b.1, zoom)))
        .map(|(item, _, _)| item)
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

#[derive(Default)]
pub struct Raster {
    #[cfg(all(feature = "vello-draft", feature = "gpu", target_os = "windows"))]
    extreme: Option<Box<extreme::Direct>>,
    // The normal canvas and the isolated group must never write to the
    // same texture. Keep just one return point, even for nested groups.
    #[cfg(not(target_arch = "wasm32"))]
    focus_session: Option<Box<FocusSession>>,
    #[cfg(not(target_arch = "wasm32"))]
    focus_cover: Option<Box<FocusCover>>,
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
    pan: PanMotion,
    #[cfg(not(target_arch = "wasm32"))]
    pan_pixels: Option<(std::sync::Arc<ColorImage>, bool)>,
    /// Light zoom (Options > Tools > Zoom/Pan, for slow computers): a
    /// zoom shows the last picture scaled, like a pan, and the drawing
    /// is drawn anew once, when the view has rested
    /// [`LIGHT_SETTLE_SECONDS`], instead of at every step of the zoom.
    pub light_zoom: bool,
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
    /// Whether the page, at the revision, has such a fill, so a quick
    /// picture of it is followed by a full-quality one once the view
    /// rests (#4902).
    draft_fills: Option<(u64, PageId, tracedraw_render::DraftQuality, bool)>,
    /// What the page's objects cover (page mm), with the revision it was
    /// measured at: a page beside the current one shows its objects off
    /// the page too, and measuring them every frame would cost time
    /// (#2055).
    pub content: Option<(u64, Option<tracedraw_core::geometry::Rect>)>,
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
    #[cfg(not(target_arch = "wasm32"))]
    detail_pose: Option<(View, Rect, f64)>,
    #[cfg(not(target_arch = "wasm32"))]
    detail_motion: Option<(f64, f32, egui::Vec2)>,
    /// One set of provisional sources for all movement and zoom modes.
    #[cfg(not(target_arch = "wasm32"))]
    backgrounds: BackdropLevels,
    /// The backdrop being drawn on its thread, if any.
    #[cfg(not(target_arch = "wasm32"))]
    backdrop_job: Option<BackJob>,
    // A deterministic render failure must not wake and requeue itself.
    #[cfg(not(target_arch = "wasm32"))]
    failed_backdrop: Option<(BackKey, BackKind, tracedraw_core::geometry::Rect)>,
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
    /// The greys, one for each level of a byte: a grey goes to black ink
    /// alone with Map gray to CMYK black, so its proof is not the mix of
    /// its colour neighbours on the grid (#6865: bands on a grey ramp).
    greys: Vec<[f32; 3]>,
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
        let greys = (0..=255)
            .map(|i| {
                let v = i as f32 / 255.0;
                tracedraw_core::color::proof_rgb([v, v, v])
            })
            .collect();
        ProofLut { table, greys }
    }

    /// The proofed colour of `rgb` (0 to 1), interpolated between the
    /// eight grid colours around it.
    fn apply(&self, rgb: [f32; 3]) -> [f32; 3] {
        // A grey (as the colour conversion tells one): along the greys.
        let [r, g, b] = rgb;
        if (r - g).abs() < 1e-4 && (g - b).abs() < 1e-4 {
            let x = r.clamp(0.0, 1.0) * 255.0;
            let i = (x.floor() as usize).min(254);
            let t = x - i as f32;
            let (lo, hi) = (self.greys[i], self.greys[i + 1]);
            return [0, 1, 2].map(|k| lo[k] + (hi[k] - lo[k]) * t);
        }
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
    Some(ColorImage::new(size, pixels))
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
    assert_eq!(bytemuck::cast_slice::<_, u8>(full.pixels()), source.as_flattened());
    let rows = try_image_rows(&pixmap, 1..2, None).unwrap();
    assert_eq!(rows.pixels(), &full.pixels()[2..]);

    let lut = ProofLut {
        table: vec![[0.25, 0.5, 0.75]; ProofLut::N.pow(3)],
        greys: vec![[0.25, 0.5, 0.75]; 256],
    };
    let proof = to_image(&pixmap, Some(&lut));
    assert_eq!(
        proof.pixels(),
        source.map(|[r, g, b, a]| lut.pixel(r, g, b, a))
    );
    assert_ne!(proof.pixels(), full.pixels());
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
    // Exact order is a conservative cache key. Allocate only on a miss.
    ids: Vec<ShapeId>,
    state: MoveLayersState,
    /// The last move shown or named, page mm.
    last_move: Option<(f64, f64)>,
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::large_enum_variant)]
enum MoveLayersState {
    /// The drag cannot be shown so: drawn as before.
    Refused,
    Drawing {
        rx: std::sync::mpsc::Receiver<Option<(ColorImage, ColorImage, [usize; 4])>>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
    Ready {
        base: ColorImage,
        moved: ColorImage,
        /// Where the moved objects have pixels in `moved`: first column,
        /// first row, last column + 1, last row + 1.
        reach: [usize; 4],
        /// The picture shown when it is one of these frames: its key and
        /// the shift it was laid with, so the next frame only redraws
        /// where the objects were and where they go.
        shown: Option<(Key, i64, i64)>,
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

/// The part `area` (first column, first row, last column + 1, last
/// row + 1, inside the pictures) of `moved` laid over `base` (both
/// premultiplied, the same size) moved by `dx`, `dy` pixels, its pixels
/// only looked at inside `reach`.
#[cfg(not(target_arch = "wasm32"))]
fn laid_over(
    base: &ColorImage,
    moved: &ColorImage,
    reach: [usize; 4],
    dx: i64,
    dy: i64,
    area: [usize; 4],
) -> ColorImage {
    let w = base.resolution()[0];
    let [ax0, ay0, ax1, ay1] = area;
    let (aw, ah) = (ax1 - ax0, ay1 - ay0);
    let mut pixels = Vec::with_capacity(aw * ah);
    for y in ay0..ay1 {
        pixels.extend_from_slice(&base.pixels()[y * w + ax0..y * w + ax1]);
    }
    let [x0, y0, x1, y1] = reach.map(|v| v as i64);
    let (cx0, cx1) = ((x0 + dx).max(ax0 as i64), (x1 + dx).min(ax1 as i64));
    let (cy0, cy1) = ((y0 + dy).max(ay0 as i64), (y1 + dy).min(ay1 as i64));
    for y in cy0..cy1 {
        let row = (y as usize - ay0) * aw;
        let src_row = (y - dy) as usize * w;
        for x in cx0..cx1 {
            let s = moved.pixels()[src_row + (x - dx) as usize];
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
    ColorImage::new([aw, ah], pixels)
}

/// A move of `tx`, `ty` page mm in whole device pixels of `vt` (Y down).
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
    let (w, h) = (image.resolution()[0], image.resolution()[1]);
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for y in 0..h {
        let row = &image.pixels()[y * w..(y + 1) * w];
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

#[cfg(not(target_arch = "wasm32"))]
struct PreviewInbox {
    expanded_landing: bool,
    regular: std::sync::mpsc::Receiver<PreviewUpdate>,
    cursor: Option<std::sync::mpsc::Receiver<PreviewUpdate>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl PreviewInbox {
    fn try_recv(&self) -> Result<PreviewUpdate, std::sync::mpsc::TryRecvError> {
        if let Some(Ok(tile)) = self.cursor.as_ref().map(|rx| rx.try_recv()) {
            return Ok(tile);
        }
        self.regular.try_recv()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn cursor_tile_precedes_full_preview_queue() {
    let (a, regular) = std::sync::mpsc::sync_channel(1);
    let (b, cursor) = std::sync::mpsc::sync_channel(1);
    let inbox = PreviewInbox { regular, cursor: Some(cursor), expanded_landing: false };
    for (x, tx) in [(0, a), (256, b)] {
        assert!(queue_preview_sized(4, &tx, [x, 0],
            ColorImage::filled([1, 1], egui::Color32::WHITE), false));
    }
    assert_eq!(inbox.try_recv().unwrap().0, [256, 0]);
    assert_eq!(inbox.try_recv().unwrap().0, [0, 0]);
}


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
            let [pw, ph] = part.resolution();
            if *y as usize != next || pw != w || ph == 0
                || w.checked_mul(ph)? != part.pixels().len()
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
            pixels.extend_from_slice(part.pixels());
        }
        Some(ColorImage::new(self.size, pixels))
    }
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
        // Adjacent or overlapping spans in the same row/column form one
        // rectangle. Render and upload it once without touching extra pixels.
        let row = a[1] == b[1] && a[3] == b[3] && a[0] <= b[2] && b[0] <= a[2];
        let column = a[0] == b[0] && a[2] == b[2] && a[1] <= b[3] && b[1] <= a[3];
        if row || column {
            areas.truncate(1);
            areas[0] = [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])];
        } else if let Some([l, t, r, bottom]) = intersect_pan_bounds(a, b) {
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
    if areas.iter().map(|a| u64::from(a[2] - a[0]) * u64::from(a[3] - a[1])).sum::<u64>()
        > (w as u64 * h as u64) / 4
    {
        return None;
    }
    let mut patches = Vec::with_capacity(areas.len());
    if !areas.is_empty() {
        tracedraw_render::visit_pan_patches(doc, page, opts, &areas, cancel, prepared, |[x, y], patch| {
            let [x0, y0, x1, y1] = *areas.get(patches.len())?;
            if [x, y] != [x0, y0] || [patch.width(), patch.height()] != [x1 - x0, y1 - y0] {
                return None;
            }
            patches.push(MovePatch { at: [x as usize, y as usize], pixels: try_to_image(&patch, lut)? });
            Some(())
        })?;
    }
    (patches.len() == areas.len() && !cancel.load(std::sync::atomic::Ordering::Relaxed))
        .then_some(patches)
}

/// Update the CPU seed on the render thread. The same patches are later
/// uploaded to the original texture, only if it is still the active one.
#[cfg(not(target_arch = "wasm32"))]
fn apply_move_patches(image: &mut ColorImage, patches: &[MovePatch]) -> Option<()> {
    let [w, h] = image.resolution();
    for patch in patches {
        let [x, y] = patch.at;
        let [pw, ph] = patch.pixels.resolution();
        if pw == 0 || ph == 0 || x.checked_add(pw)? > w || y.checked_add(ph)? > h
            || patch.pixels.pixels().len() != pw.checked_mul(ph)?
        {
            return None;
        }
        for (row, src) in patch.pixels.pixels().chunks_exact(pw).enumerate() {
            let from = (y + row).checked_mul(w)?.checked_add(x)?;
            image.pixels_mut().get_mut(from..from.checked_add(pw)?)?.copy_from_slice(src);
        }
    }
    Some(())
}

const PAN_PATCH_PIXELS: usize = 8 * 1024 * 1024;

#[cfg(not(target_arch = "wasm32"))]
enum PanPicture {
    Whole(ColorImage),
    ViewportOnly,
    Reserve(pan_parts::Reserve),
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
struct PanSchedule {
    visible: Option<[u32; 4]>,
    reserve_direction: egui::Vec2,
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
    let [ow, oh] = old.resolution().map(|n| n as i64);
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
        out.pixels_mut().get_mut(target..target + len)?
            .copy_from_slice(old.pixels().get(source..source + len)?);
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
    let [full_w, full_h] = image.resolution();
    let (l, t, r, b) = (l as usize, t as usize, r as usize, b as usize);
    if l >= r || t >= b || r > full_w || b > full_h {
        return None;
    }
    let size = [r - l, b - t];
    let mut pixels = display_pixels(size)?;
    for row in t..b {
        let start = row * full_w;
        pixels.extend_from_slice(image.pixels().get(start + l..start + r)?);
    }
    Some(ColorImage::new(size, pixels))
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
        let w = target.resolution()[0];
        let paste = |[x, y]: [u32; 2], pixmap: tiny_skia::Pixmap| {
            let patch = try_to_image(&pixmap, lut)?;
            let stride = patch.resolution()[0];
            for (row, source) in patch.pixels().chunks_exact(stride).enumerate() {
                let start = (y as usize + row) * w + x as usize;
                target.pixels_mut().get_mut(start..start + stride)?.copy_from_slice(source);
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
                        let _ = tracedraw_render::warm_pan_reserve(
                            doc, page, opts, &ahead, cancel, prepared, viewport,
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
        lut, cancel, prepared, PanSchedule { visible: Some(visible), reserve_direction }, ready, viewport_ready)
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
        PanSchedule { visible, reserve_direction: egui::Vec2::ZERO }, ready, |_, _, _| false)? {
        PanPicture::Whole(image) => Some(image),
        PanPicture::ViewportOnly | PanPicture::Reserve(_) => None,
    }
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
    smooth_bitmaps: bool,
    draft: tracedraw_render::DraftQuality,
}

impl Default for ViewQuality {
    fn default() -> Self {
        Self { smooth_bitmaps: true, draft: tracedraw_render::DraftQuality::default() }
    }
}

impl ViewQuality {
    fn current(draft: bool, wireframe: bool) -> Self {
        if wireframe {
            return Self::default();
        }
        Self {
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
pub(crate) fn translation_damage(
    before: &Document, after: &Document, page: PageId, id: ShapeId, transform: Affine,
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
    let reach = |doc: &Document| {
        tracedraw_render::moved_reach(doc, &[id], Affine::IDENTITY, Affine::IDENTITY)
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
    if regions.is_empty() { return false; }
    if !wanted.is_positive() { return true; }
    // A moving viewport usually exposes one entire edge. Reject it
    // before allocating a list or sorting the resident mosaic.
    let mut extent = Rect::NOTHING;
    for &(_, at) in regions {
        if at.contains_rect(wanted) { return true; }
        let hit = at.intersect(wanted);
        if hit.is_positive() { extent = extent.union(hit); }
    }
    if !extent.contains_rect(wanted) { return false; }

    // Sort once. Each horizontal chain covers the full width until
    // its first contributing rectangle ends. New rectangles starting
    // inside that band can only add coverage, so skip their top edges.
    let mut tiles: Vec<_> = regions.iter().map(|&(_, r)| r.intersect(wanted))
        .filter(|r| r.is_positive()).collect();
    tiles.sort_unstable_by(|a, b| a.left().total_cmp(&b.left()));
    let mut y = wanted.top();
    while y < wanted.bottom() {
        let mut end = wanted.bottom();
        let mut x = wanted.left();
        for r in &tiles {
            if r.left() > x { return false; }
            if r.top() <= y && y < r.bottom() && r.right() > x {
                x = r.right();
                end = end.min(r.bottom());
                if x >= wanted.right() { break; }
            }
        }
        if x < wanted.right() { return false; }
        y = end;
    }
    true
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn raster_regions_cover_matches_clipped_union_with_overlaps_and_subpixel_gaps() {
    let rect = |l, t, r, b| Rect::from_min_max(egui::pos2(l, t), egui::pos2(r, b));
    let wanted = rect(0., 0., 8., 6.);
    let tiles = [
        rect(-1., -1., 4., 3.), rect(4., 0., 8., 3.),
        rect(0., 3., 3., 6.), rect(3., 3., 9., 7.),
        rect(4.125, 0., 8., 4.), rect(-1., 2., 6., 6.),
        rect(1., 0., 5., 5.), rect(8., 0., 9., 6.),
        rect(0., 3.125, 8., 6.), rect(0., 0., 0., 6.),
    ];
    for mask in 0..1usize << tiles.len() {
        let selected: Vec<_> = tiles.iter().enumerate()
            .filter_map(|(i, &r)| (mask & (1usize << i) != 0).then_some(r)).collect();
        let regions: Vec<_> = selected.iter().map(|&r| (TextureId::Managed(1), r)).collect();
        assert_eq!(regions_cover(wanted, &regions),
            crate::canvas::outside(wanted, &selected).is_empty(), "mask {mask}");
    }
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
    if old.ppp != ppp || !same_sampling || !old.same_but_view(key, true) {
        return None;
    }
    let source_zoom = f64::from(old.zoom * ppp);
    if old.zoom != view.zoom {
        // Reciprocal wheel steps can land a couple of f32 values away.
        // Only accept a settled view with the same physical pixel placement.
        let drift = (source_zoom - device_zoom).abs();
        if key.zoom != view.zoom || key.preview.is_some() || key.focus.is_some()
            || old.zoom.to_bits().abs_diff(view.zoom.to_bits()) > 2
            || [area.x0, area.x1, area.y0, area.y1].iter().any(|v| v.abs() * drift >= 0.01)
        {
            return None;
        }
        let source = View { zoom: old.zoom, ..*view };
        if snap_picture(source.rect_to_screen(area), old.size, ppp)
            != snap_picture(view.rect_to_screen(area), old.size, ppp)
        {
            return None;
        }
    }
    if key.preview.is_none() && key.focus.is_none() {
        let on_grid = |x: f64| (x - x.round()).abs() < 1e-5;
        if !on_grid(area.x0 * source_zoom) || !on_grid(area.y1 * source_zoom) {
            return None;
        }
    }
    if key.preview.is_none() && key.focus.is_none() {
        return Some(grid_picture(view, area, old.size, ppp));
    }
    Some(snap_picture(view.rect_to_screen(area), old.size, ppp))
}

/// Round the camera once, independent of which tile contains the origin.
/// Converting each tile's page coordinates to f32 before snapping can
/// put adjacent edges on opposite sides of a half-pixel tie.
#[cfg(not(target_arch = "wasm32"))]
fn grid_picture(view: &View, area: tracedraw_core::geometry::Rect, size: (u32, u32), ppp: f32) -> Rect {
    let zoom = f64::from(view.zoom * ppp);
    let x = (view.origin.x * ppp).round() + (area.x0 * zoom).round() as f32;
    let y = (view.origin.y * ppp).round() - (area.y1 * zoom).round() as f32;
    Rect::from_min_max(egui::pos2(x / ppp, y / ppp),
        egui::pos2((x + size.0 as f32) / ppp, (y + size.1 as f32) / ppp))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn half_pixel_camera_keeps_adjacent_tiles_on_one_grid() {
    for ppp in [1.0_f32, 1.25, 1.5, 2.0] {
        for zoom in [37.5_f32, 24., 64., 80.785] {
            let view = View { zoom, origin: egui::pos2(-1905.5 / ppp, 5041.5 / ppp) };
            let z = f64::from(zoom * ppp);
            let tile = |x: i32, y: i32| grid_picture(&view, tracedraw_core::geometry::Rect::new(
                x as f64 / z, (y-256) as f64 / z, (x+256) as f64 / z, y as f64 / z), (256,256), ppp);
            for i in -12..24 {
                let x = i*256;
                let y = 5041-x;
                let r = tile(x,y);
                assert_eq!(r.right(),tile(x+256,y).left());
                assert_eq!(r.bottom(),tile(x,y-256).top());
            }
        }
    }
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
    pub(crate) fn text_scene(
        &self, doc: &Document, page: PageId,
    ) -> Option<std::sync::Arc<tracedraw_render::ProgressivePage>> {
        self.progressive_page.as_ref().filter(|scene| scene.matches(doc, page)).cloned()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn trace_strict_edge(&mut self, viewport: Rect, gaps: &[Rect], had_strip: bool) {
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
        // The compositor has already subtracted exact tiles and incoming
        // strips. Monotone rounding preserves their disjoint boundaries.
        let missing = gaps.iter().copied().map(physical)
            .map(|r| r.area()).sum::<f32>() / viewport.area().max(1.0);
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
            paper: true,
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
        let texture = self.texture.as_mut()?;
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
        if !ok || kept.resolution() != [w as usize, h as usize] {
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
        let origin = (vt.origin_x, vt.origin_y);
        let from_ahead: Vec<Option<ColorImage>> = parts
            .iter()
            .map(|&(x0, y0, pw, ph)| {
                ahead_ok
                    .then(|| self.pan_ahead.as_ref()?.part(origin, x0, y0, pw, ph))
                    .flatten()
            })
            .collect();
        let t = web_time::Instant::now();
        let views: Vec<RenderOptions> = parts
            .iter()
            .map(|&(x0, y0, pw, ph)| RenderOptions {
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
                paper: true,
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
                image.pixels_mut()[to..to + pw as usize]
                    .copy_from_slice(&part.pixels()[from..from + pw as usize]);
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
        let doc = match &self.kept {
            Some((r, doc)) if *r == key.revision => doc.clone(),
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
                paper: true,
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
                        .filter(|_| !stop.load(std::sync::atomic::Ordering::Relaxed))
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
        let mut region = tracedraw_render::redraw_region(&before, doc, key.page)?;
        if let Some((ids, transform)) = &shown.preview {
            // The last displayed drag position can lie outside both the
            // start and the final position when the pointer reverses.
            let ids = ids.iter().copied().collect::<Vec<_>>();
            region = region.union(tracedraw_render::moved_reach(
                &before, &ids, Affine::IDENTITY, Affine::new(*transform),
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
        // A small screen footprint can still represent thousands of paths
        // over a bitmap. Leave the eligibility scan and the redraw to the
        // worker-backed move layers, even at a very distant zoom.
        if ids.len() >= 128 && self.drag_backdrop_enabled {
            return None;
        }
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
        let region = tracedraw_render::moved_reach(doc, ids, from, *to)?;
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
    ) -> Option<&mut MoveLayers> {
        let base_key = Key {
            preview: None,
            ..key.clone()
        };
        let current = self
            .move_layers
            .as_ref()
            .is_some_and(|l| l.key == base_key && l.ids.as_slice() == ids);
        if !current {
            self.move_layers = None;
            let (w, h) = key.size;
            let sy = vt.zoom * vt.stretch_y;
            let visible = tracedraw_core::geometry::Rect::new(
                -vt.origin_x / vt.zoom,
                (vt.origin_y - f64::from(h)) / sy,
                (f64::from(w) - vt.origin_x) / vt.zoom,
                vt.origin_y / sy,
            );
            // Whether the move may be shown so is asked on the thread
            // too: on a large drawing the question alone walked it for
            // seconds while the pointer waited (#5832).
            let state = self
                .start_move_layers(ctx, doc, page, key, vt, ids, visible)
                .unwrap_or(MoveLayersState::Refused);
            self.move_layers = Some(Box::new(MoveLayers {
                key: base_key,
                ids: ids.to_vec(),
                state,
                last_move: None,
            }));
        }
        let layers = self.move_layers.as_mut()?;
        if let MoveLayersState::Drawing { rx, .. } = &layers.state {
            match rx.try_recv() {
                Ok(Some((base, moved, reach))) => {
                    layers.state = MoveLayersState::Ready {
                        base,
                        moved,
                        reach,
                        shown: None,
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
        if let Some((ids, to)) = self.move_hint.take() {
            let [a, b, c, d, tx, ty] = to.as_coeffs();
            let moves_only = (a - 1.0).abs() < 1e-12 && b.abs() < 1e-12 && c.abs() < 1e-12 && (d - 1.0).abs() < 1e-12;
            if !usable || !moves_only || ids.is_empty() {
                self.move_hint = Some((ids, to));
                return;
            }
            if let Some(layers) = self.ensure_move_layers(ctx, doc, page, key, vt, &ids) {
                layers.last_move = Some((tx, ty));
                if matches!(layers.state, MoveLayersState::Drawing { .. }) {
                    ctx.request_repaint_after(std::time::Duration::from_millis(30));
                }
            }
            self.move_hint = Some((ids, to));
            return;
        }
        // The move let go: the drawing now is the one the move made.
        let Some(layers) = self.move_layers.take() else {
            return;
        };
        let Some((from, to)) = self.move_commit else {
            return;
        };
        let MoveLayersState::Ready { base, moved, reach, .. } = &layers.state else {
            return;
        };
        let Some((tx, ty)) = layers.last_move else {
            return;
        };
        let (w, h) = (key.size.0 as usize, key.size.1 as usize);
        if !usable || key.revision != to || layers.key.revision != from || !layers.key.same_but_revision(key) || base.resolution() != [w, h] {
            return;
        }
        let (dx, dy) = device_shift(vt, tx, ty);
        let image = laid_over(base, moved, *reach, dx, dy, [0, 0, w, h]);
        // The picture shown keeps the key of the drawing before the
        // move: the page is still drawn anew for the drawing now, this
        // picture showing meanwhile.
        if let Some(texture) = self.texture.as_mut() {
            if texture.size() == [w, h] {
                texture.set(image, TextureOptions::LINEAR);
            }
        }
    }

    /// A frame of a live move shown from [`MoveLayers`] (#5757): when
    /// the drag only moves (no scale, turn or slant), the picture shown is
    /// of the same view, and [`tracedraw_render::moves_as_a_layer`] says
    /// the result is the same, the dragged objects drawn alone are laid
    /// over the page drawn without them, moved by whole device pixels
    /// (the picture drawn when the drag ends puts them at the exact
    /// spot). The two pictures are drawn on a thread at the first frame;
    /// until they are ready, and for any other drag, `None`: the frame is
    /// drawn as before.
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
        key.preview.as_ref()?;
        let [a, b, c, d, tx, ty] = to.as_coeffs();
        let moves_only = (a - 1.0).abs() < 1e-12 && b.abs() < 1e-12 && c.abs() < 1e-12 && (d - 1.0).abs() < 1e-12;
        if !no_window || !moves_only || key.focus.is_some() || self.follows_zoom || self.defer || self.texture.is_none() {
            return None;
        }
        let shown_key = self.key.clone();
        let layers = self.ensure_move_layers(ctx, doc, page, key, vt, ids)?;
        layers.last_move = Some((tx, ty));
        let MoveLayersState::Ready { base, moved, reach, shown } = &mut layers.state else {
            return None;
        };
        let (w, h) = (key.size.0 as usize, key.size.1 as usize);
        if base.resolution() != [w, h] {
            return None;
        }
        let (dx, dy) = device_shift(vt, tx, ty);
        let now = placed(*reach, dx, dy, w, h);
        // Over the last of these frames, still shown: only where the
        // objects were and where they are now.
        let area = match shown.as_ref() {
            Some((k, ox, oy)) if shown_key.as_ref() == Some(k) => {
                let was = placed(*reach, *ox, *oy, w, h);
                let empty = |r: &[usize; 4]| r[2] <= r[0] || r[3] <= r[1];
                match (empty(&was), empty(&now)) {
                    (true, true) => [0, 0, 0, 0],
                    (true, false) => now,
                    (false, true) => was,
                    (false, false) => [was[0].min(now[0]), was[1].min(now[1]), was[2].max(now[2]), was[3].max(now[3])],
                }
            }
            _ => [0, 0, w, h],
        };
        let image = (area[2] > area[0] && area[3] > area[1]).then(|| laid_over(base, moved, *reach, dx, dy, area));
        *shown = Some((key.clone(), dx, dy));
        if let Some(job) = self.job.take() {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let texture = self.texture.as_mut()?;
        if let Some(image) = image {
            if area == [0, 0, w, h] {
                texture.set(image, TextureOptions::LINEAR);
            } else {
                texture.set_partial([area[0], area[1]], image, TextureOptions::LINEAR);
            }
        }
        self.key = Some(key.clone());
        self.shown_fine = false;
        self.settle = None;
        Some((texture.id(), screen))
    }

    /// Starts drawing the two pictures of [`MoveLayers`] on a thread:
    /// the page of `key` with `ids` left out, and `ids` alone on a clear
    /// picture, where they stand, with where the latter has pixels. The
    /// thread first asks [`tracedraw_render::moves_as_a_layer`] (the page
    /// part `visible` shows) and gives `None` when the move may not be
    /// shown so; asked here, on a drawing of many objects it held the
    /// frame for seconds before the drag could follow the pointer, and so
    /// did the scan of the pixels (#5832).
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
        visible: tracedraw_core::geometry::Rect,
    ) -> Option<MoveLayersState> {
        // A copy no longer kept is freed on the thread too (#5832).
        let (shared, stale) = match self.snapshot.clone() {
            Some(shared) => (shared, None),
            None => self.copy_of(doc, key.revision),
        };
        let lut = key.proof.then(|| {
            self.proof
                .get_or_insert_with(|| std::sync::Arc::new(ProofLut::new()))
                .clone()
        });
        let (w, h) = key.size;
        let opts = RenderOptions {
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
            paper: true,
            smooth_bitmaps: key.quality.smooth_bitmaps,
            ..Default::default()
        };
        // The page without them: they are moved far out of every view.
        let without = RenderOptions {
            preview: Some(Preview {
                shapes: ids.iter().copied().collect(),
                transform: Affine::translate((1.0e7, 1.0e7)),
                scene: None,
            }),
            ..opts.clone()
        };
        // They alone, on a clear picture.
        let alone = RenderOptions {
            focus: Some((ids.to_vec(), 0.0)),
            paper: false,
            ..opts
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gives_up = cancel.clone();
        let wake = ctx.clone();
        let moved_ids = ids.to_vec();
        let started = start_worker("canvas-move-layers", move || {
            drop(stale);
            let stopped = || gives_up.load(std::sync::atomic::Ordering::Relaxed);
            // A parked page or a superseded drag has dropped the receiver.
            // Avoid even the document-wide eligibility scan in that case.
            if stopped() {
                return;
            }
            if !tracedraw_render::moves_as_a_layer(&shared, page, &moved_ids, visible) {
                let _ = tx.send(None);
                wake.request_repaint();
                return;
            }
            let draw = |o: &RenderOptions| {
                if stopped() {
                    return None;
                }
                let pixmap = render_page_cancellable(&shared, page, o, &gives_up)?;
                if stopped() {
                    return None;
                }
                try_to_image(&pixmap, lut.as_deref())
            };
            let out = draw(&without).and_then(|base| {
                let moved = draw(&alone)?;
                if stopped() {
                    return None;
                }
                let reach = painted_reach(&moved);
                Some((base, moved, reach))
            });
            if tx.send(out).is_ok() {
                wake.request_repaint();
            }
        });
        if started.is_err() {
            return None;
        }
        Some(MoveLayersState::Drawing { rx, cancel })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn detail_stationary(&mut self, view: &View, rect: Rect, now: f64) -> bool {
        if let Some((old, screen, since)) = self.detail_pose {
            if old.zoom == view.zoom && old.origin == view.origin && rect == screen && since <= now {
                return now - since >= BACKDROP_REST;
            }
        }
        self.detail_pose = Some((*view, rect, now));
        false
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
            // Dropping the pending handles signals their workers. Keep
            // finished strips and layers for a return to this page.
            if self.pan_ahead.as_ref().is_some_and(|p| p.rx.is_some()) {
                self.pan_ahead = None;
            }
            if self.move_layers.as_ref().is_some_and(|l| matches!(&l.state, MoveLayersState::Drawing { .. })) {
                self.move_layers = None;
            }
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

    fn large_close_view(zoom: f32, viewport: Rect, ppp: f32) -> bool {
        zoom * ppp >= 64. && viewport.area() * ppp * ppp >= 4_000_000.
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn bounded_pan_target(viewport: Rect, prediction: egui::Vec2, ppp: f32) -> Option<Rect> {
        if !ppp.is_finite() || ppp <= 0. || !viewport.is_positive() || !prediction.is_finite() {
            return None;
        }
        let fits = |r: Rect| r.area() * ppp * ppp < (PAN_PATCH_PIXELS - 16384) as f32;
        let target = |fraction: f32| viewport.union(viewport.translate(prediction * fraction));
        let whole = target(1.);
        if fits(whole) { return Some(whole); }
        if !fits(viewport) { return None; }
        // Keep the same diagonal and reduce only the speculative extension.
        let (mut low, mut high) = (0., 1.);
        for _ in 0..10 {
            let mid = (low + high) * 0.5;
            if fits(target(mid)) { low = mid; } else { high = mid; }
        }
        (low > 0.).then(|| target(low))
    }

    /// All callers share the same eligibility gate. Demand for the current
    /// camera always wins over speculation or a recently replaced document.
    #[cfg(not(target_arch = "wasm32"))]
    fn scheduled_pan(&self, key: &Key, view: &View, fixed_or_zooming: bool, ppp: f32, now: f64) -> Option<Rect> {
        let v = self.main_viewport?;
        if fixed_or_zooming || !self.strict_sharp || self.follows_zoom || self.awaiting_page
            || key.preview.is_some() || key.focus.is_some() || key.zoom != view.zoom
            || !matches!(self.retention_budget, RetentionBudget::Expanded | RetentionBudget::Shared)
            || !Self::large_close_view(view.zoom, v, ppp) || !self.pan.predicts(view, v, now)
            || !self.key.as_ref().is_some_and(|old| old.zoom == key.zoom && old.same_but_view(key, true))
        {
            return None;
        }
        Self::bounded_pan_target(v, self.pan.prediction, ppp)
    }

    #[cfg(test)]
    fn pan_render_rect(
        &mut self, view: &View, viewport: Rect, margin: f32, reserve: f32, now: f64,
    ) -> Rect {
        self.pan_render_rect_at_scale(view, viewport, margin, reserve, now, 1.)
    }

    /// Extend the render margin only on the edge being exposed.
    pub(crate) fn pan_render_rect_at_scale(
        &mut self,
        view: &View,
        viewport: Rect,
        margin: f32,
        reserve: f32,
        now: f64,
        ppp: f32,
    ) -> Rect {
        #[cfg(not(target_arch = "wasm32"))]
        let extend_diagonal = matches!(self.retention_budget, RetentionBudget::Expanded | RetentionBudget::Shared)
            && Self::large_close_view(view.zoom, viewport, ppp);
        #[cfg(target_arch = "wasm32")]
        let extend_diagonal = false;
        self.pan.observe(view, viewport, now, self.last_seconds, self.zoom_target.is_some(), extend_diagonal);
        // Split the two-step target into a bounded display surface and
        // optional strips. A long vertical step can use spare horizontal
        // capacity, instead of clipping both axes to a fixed 320 pixels.
        let normal = reserve.min(320. / ppp);
        #[cfg(not(target_arch = "wasm32"))]
        if extend_diagonal && reserve > normal && self.pan.prediction != egui::Vec2::ZERO {
            let clipped = self.pan.prediction.clamp(-egui::Vec2::splat(reserve), egui::Vec2::splat(reserve));
            if let Some(goal) = Self::bounded_pan_target(viewport, clipped, ppp) {
                let advance = (goal.min - viewport.min) + (goal.max - viewport.max);
                self.pan.prediction = advance;
                let limit = (advance.abs().max(egui::Vec2::splat(normal)) - egui::Vec2::splat(margin))
                    .max(egui::Vec2::ZERO);
                self.pan.lead = self.pan.lead.clamp(-limit, limit);
                return self.pan.backing(viewport, margin, reserve);
            }
        }
        self.pan.backing(viewport, margin, normal)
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
        if self.focus_session.as_ref().is_some_and(|s| s.source != source) {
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

    /// Drop the cached texture so the next frame re-renders (and the
    /// proofed colours, which the colour settings decide).
    pub fn invalidate(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.focus_cover = None;
            if let Some(session) = &mut self.focus_session {
                session.normal = None;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.restore_pan_texture();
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
            self.backgrounds = BackdropLevels::default();
            self.detail_pose = None;
            self.detail_motion = None;
            self.pan_pixels = None;
            self.drag_backdrop = None;
            self.drag_backdrop_blocked = false;
            self.backdrop_job = None;
            self.failed_backdrop = None;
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
    #[cfg(test)]
    pub fn drawing(&self) -> bool {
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

    /// The zoom the picture shown was rendered at, for tests.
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

    /// Simulate a warmed-up desktop cache without polling host memory in tests.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn set_test_retention_expanded(&mut self) {
        self.retention_budget = RetentionBudget::Expanded;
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
        let at = view.rect_to_screen(self.page_rect?);
        Some((self.texture.as_ref()?.id(), at))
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
            quality: ViewQuality::current(draft, false),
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

    #[cfg(not(target_arch = "wasm32"))]
    fn stale_pan_target(backing: Rect, wanted: Rect, has_tiles: bool) -> bool {
        // A diagonal jump can leave the centre on the old sheet while
        // most of the new viewport is outside it. Let a fresh worker
        // publish useful tiles before preempting an overlapping sheet.
        let overlap = backing.intersect(wanted).area();
        if has_tiles {
            !backing.contains(wanted.center()) || overlap < wanted.area() * 0.5
        } else {
            // A centre crossing alone can throw away a nearly half-full
            // viewport before the first tile has even reached the UI.
            !backing.contains(wanted.center()) && overlap < wanted.area() * 0.35
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn fixed_picture(&self, view: &View, key: &Key, cover: Rect) -> Option<(TextureId, Rect)> {
        if self.picture_failed {
            return None;
        }
        let at = sharp_region(self.key.as_ref()?, key, self.page_rect?, view, key.ppp, cover)?;
        Some((self.texture.as_ref()?.id(), at))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn waiting_picture(&self, view: &View, key: &Key, fixed: Option<Rect>, screen: Rect) -> Option<(TextureId, Rect)> {
        fixed.and_then(|v| self.fixed_picture(view, key, v)).or_else(|| self.shown_meanwhile(view, screen))
    }

    /// Keep a running job through a burst of edits or wheel events. Moving the
    /// camera at the landing zoom must not postpone the wheel deadline.
    #[cfg(not(target_arch = "wasm32"))]
    fn update_job_deadline(&mut self, ctx: &Context, key: &Key) {
        let Some(job) = &self.job else { return };
        let edit = !self.follows_zoom && job.key.revision != key.revision;
        if !edit && !(self.zooms_at_once(&job.key, key) && job.key.same_but_view(key, true)) {
            return;
        }
        let now = ctx.input(|i| i.time);
        let due = if edit {
            let since = match self.revision_since {
                Some((rev, t)) if rev == key.revision => t,
                _ => {
                    self.revision_since = Some((key.revision, now));
                    now
                }
            };
            since + REVISION_REST
        } else {
            match &self.settle {
                Some((k, due)) if k == key || (self.strict_sharp
                    && key.preview.is_none() && key.focus.is_none()
                    && k.zoom == key.zoom && k.same_but_view(key, true)) => *due,
                _ => {
                    let gap = self.zoom_step.map_or(0.0, |t| (now - t).max(0.0));
                    self.zoom_step = Some(now);
                    let max_wait = if self.strict_sharp && self.retention_budget == RetentionBudget::Expanded {
                        (self.last_seconds * 1.5).clamp(ZOOM_SETTLE_MIN, SETTLE_SECONDS)
                    } else { SETTLE_SECONDS };
                    now + (gap * ZOOM_SETTLE_PACE).clamp(ZOOM_SETTLE_MIN, max_wait)
                }
            }
        };
        if now < due {
            if !edit {
                self.settle = Some((key.clone(), due));
            }
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(due - now));
        } else {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Reject obsolete pixels before polling. Polling itself may publish a
    /// viewport, so check the remaining reserve against the same request.
    #[cfg(not(target_arch = "wasm32"))]
    fn poll_requested_job(
        &mut self, ctx: &Context, key: &Key, view: &View, fixed: Option<Rect>,
        zooming: bool, reversed: bool,
    ) -> bool {
        use std::sync::atomic::Ordering;
        let Some(job) = &self.job else { return false };
        if (self.awaiting_page && &job.key != key)
            || (job.key.preview.is_some() && key.preview.is_none())
            || !job.key.same_display(key)
        {
            job.cancel.store(true, Ordering::Relaxed);
        }
        let same_grid = !zooming && job.key.zoom == key.zoom && job.key.same_but_view(key, true);
        let wanted = self.main_viewport;
        let outside = |area| wanted.is_some_and(|v|
            !view.rect_to_screen(area).expand(0.5 / key.ppp).contains_rect(v));
        // A step beyond the viewport is precisely when a completed reserve
        // is useful. Poll it before dropping the job, but never wait for it.
        if job.pan_viewport_ready.is_some() && (!same_grid || reversed || wanted.is_none())
            && !job.cancel.swap(true, Ordering::Relaxed) && edge_trace_enabled()
        {
            log::info!(target: "tracedraw::edge_trace", "pan reserve cancelled ms={}", edge_trace_ms());
        }

        let mut retarget = false;
        if same_grid && self.strict_sharp && exact_pan_patches_enabled() {
            if let (Some(v), Some(area)) = (wanted, job.page_rect) {
                let backing = view.rect_to_screen(area);
                let partial = job.uploaded_parts().is_some_and(|parts| !parts.is_empty());
                if Self::stale_pan_target(backing, v, partial) {
                    retarget = job.pan_parts.is_some() && backing.intersect(v).area() >= v.area() * 0.25;
                    if !retarget {
                        job.cancel.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
        if fixed.is_some_and(|v| (reversed || self.fixed_picture(view, key, v).is_some())
            && job.key.zoom == key.zoom && job.key.same_but_view(key, false)
            && job.page_rect.is_some_and(|area| !view.rect_to_screen(area).contains_rect(v)))
        {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.update_job_deadline(ctx, key);
        if !self.poll_job_for_view(ctx, retarget) {
            return false;
        }
        if self.job.as_ref().is_some_and(|job| job.pan_viewport_ready.is_some_and(|area|
            !same_grid || reversed || job.cancel.load(Ordering::Relaxed) || wanted.is_none() || outside(area)))
        {
            if same_grid && !reversed && wanted.is_some() && !retarget {
                // Both ordered messages may have arrived between frames.
                self.poll_job(ctx);
            }
            self.job = None; // Drop cancels the obsolete reserve.
            return false;
        }
        true
    }

    /// Patch an interactive move at the displayed quality, falling back to
    /// the normal worker preview if the region is too large (#4483, #5757).
    #[cfg(not(target_arch = "wasm32"))]
    fn try_live_move(
        &mut self, ctx: &Context, doc: &Document, key: &mut Key, vt: ViewTransform,
        screen: Rect, preview: Option<&(Vec<ShapeId>, Affine)>,
    ) -> Option<(TextureId, Rect)> {
        let page = key.page;
        let no_window = key.pixels.is_none();
        let draft = key.draft;
        if preview.is_some() && self.key.as_ref().is_some_and(|shown| !shown.draft) {
            key.set_draft(false);
        }
        let patch_view = self.page_rect.map_or(vt, |area| ViewTransform {
            origin_x: -area.x0 * vt.zoom,
            origin_y: area.y1 * vt.zoom,
            ..vt
        });
        let drag = self.drag_region(doc, key, no_window, patch_view, preview);
        if preview.is_some() && drag.is_none() && self.key.as_ref() != Some(key) {
            key.set_draft(draft);
        }
        // A nested focus can change without changing the revision.
        if self.job.as_ref().is_some_and(|job| job.key.focus != key.focus) {
            self.job = None;
            self.progressive_page = None;
            self.rested = None;
        }
        self.requested_picture = Some(key.clone());
        if let Some((region, pv)) = drag {
            self.job = None;
            let (w, h) = key.size;
            let px = sub_view(patch_view, w, h, region)
                .map_or(0, |(_, _, rw, rh, _)| u64::from(rw) * u64::from(rh));
            if let Some(out) = self.live_frame(doc, page, region, key, patch_view, screen, Some(pv)) {
                self.part_rate = (px > 0).then(|| self.last_seconds / px as f64);
                return Some(out);
            }
        }
        if let Some(out) = self.layered_move_frame(ctx, doc, page, key, no_window, vt, screen, preview) {
            return Some(out);
        }
        self.move_without_preview(ctx, doc, page, key, no_window, vt);
        // On release redraw the union of the old and new positions (#4556).
        let moved = self.moved_region(doc, key, no_window, vt);
        self.move_source = self.snapshot.as_ref()
            .filter(|shared| !self.strict_sharp && no_window && std::ptr::eq(shared.as_ref(), doc))
            .map(|shared| (key.revision, std::sync::Arc::downgrade(shared)));
        let region = moved?;
        self.job = None;
        self.levels.clear();
        self.live_frame(doc, page, region, key, vt, screen, None)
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
        if self.main_viewport.is_some()
            || self.retention_budget != RetentionBudget::Separate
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
        #[cfg(not(target_arch = "wasm32"))]
        pan_atlas::configure(ctx, self.retention_budget == RetentionBudget::Expanded,
            self.strict_sharp && rect.area()*ppp*ppp >= 4_000_000.);
        // The first picture has no overlap to protect. Start on the visible
        // device grid, including for effects that require a whole surface.
        #[cfg(not(target_arch = "wasm32"))]
        let cold_viewport = self.main_viewport.filter(|_| self.texture.is_none()
            && self.snapshot.is_some() && !quick_page_turn && self.strict_sharp
            && exact_pan_patches_enabled() && preview.is_none() && focus.is_none()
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
        // A slow page turn always launches a fine job. Compare against that
        // same quality while polling, or each frame cancels its own job.
        let draft = !self.awaiting_page && (draft || (!self.strict_sharp && preview.is_none() && pixel_dpi.is_none()
            && focus.is_none() && !wireframe && !self.fixed_pan_sheet && !self.follows_zoom
            && !self.defer && self.page_has_draft_fills(doc, page, revision)));
        let mut key = Key {
            revision,
            page,
            zoom: key_view.zoom,
            ppp,
            offset: key_view.origin - rect.min,
            size: (w, h),
            draft,
            quality: ViewQuality::current(draft, wireframe),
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
            job.key.quality != ViewQuality::current(job.key.draft, job.key.wireframe)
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
            if self.strict_sharp && preview.is_none() {
                vt.origin_x = f64::from((key_view.origin.x * ppp).round() - (rect.min.x * ppp).round()) + f64::from(m);
                vt.origin_y = f64::from((key_view.origin.y * ppp).round() - (rect.min.y * ppp).round()) + f64::from(m);
            } else {
                vt.origin_x = vt.origin_x.round();
                vt.origin_y = vt.origin_y.round();
            }
        }
        // A fill or an outline colour dragged in a colour picker changes
        // only the selection's look: the part of the page it covers is
        // rendered anew into the picture shown, the rest of which still
        // is the page as it stands (each move only takes the move before
        // back and colours the same objects again, #3559). Skipped while
        // the picture shown is of another view or drawing state: the
        // usual render brings it up to date first.
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(out) = self.try_live_move(ctx, doc, &mut key, vt, screen, preview.as_ref()) {
            return Some(out);
        }
        let live = self.live_region.filter(|r| {
            !self.strict_sharp && window.is_none()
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
            self.pan.fixed_target(view, viewport, rect, ctx.input(|i| i.time), ppp)
        });
        #[cfg(not(target_arch = "wasm32"))]
        let future = self.scheduled_pan(&key, view, fixed_view.is_some() || zoom_target.is_some(),
            ppp, ctx.input(|i| i.time));
        #[cfg(not(target_arch = "wasm32"))]
        if !self.awaiting_page && self.strict_sharp && key.preview.is_none()
            && key.focus.is_none() && window.is_none()
        {
            if let Some(picture) = future.or(self.main_viewport).and_then(|viewport|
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
            if self.fixed_picture(view, &key, viewport).is_none() {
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
        #[cfg(not(target_arch = "wasm32"))]
        if self.job.is_some() {
            if self.poll_requested_job(ctx, &key, view, fixed_view, zoom_target.is_some(), pan_reversed) {
                return self.main_viewport.and_then(|wanted| self.ready_exact_pan(&key, view, ppp, wanted))
                    .or_else(|| self.waiting_picture(view, &key, fixed_view, screen));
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
                if let Some(picture) = future.or(self.main_viewport).and_then(|wanted|
                    self.ready_exact_pan(&key, &key_view, ppp, wanted))
                {
                    return Some(picture);
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !self.awaiting_page && self.pan_viewport_request.as_ref() == Some(&key) {
            if let Some(picture) = self.main_viewport.and_then(|viewport| self.fixed_picture(view, &key, viewport)) {
                self.rested = rested.or_else(|| Some(ctx.input(|i| i.time)));
                return Some(picture);
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        let fixed_prefetch = if let Some(viewport) = fixed_view {
            if let Some(picture) = self.fixed_picture(view, &key, viewport) {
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
            { self.job = None; }
        }
        if self.failed_key.as_ref() == Some(&key) {
            #[cfg(not(target_arch = "wasm32"))]
            return self.shown_meanwhile(view, screen);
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
                // Start refreshing while sharp pixels still cover the canvas.
                let uncovered_pan = old.zoom == key.zoom
                    && key_view.zoom == view.zoom
                    && !self.follows_zoom
                    && self.main_viewport.is_some_and(|viewport| {
                        let ahead = viewport.union(viewport.translate(self.pan.lead * 0.5));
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
        // program draws on a thread whatever the zoom (#3440).
        #[cfg(any(target_arch = "wasm32", not(test)))]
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
            // A failed refinement is recorded against the fine key. The
            // earlier draft check cannot see it. Keep the usable draft.
            #[cfg(not(target_arch = "wasm32"))]
            if self.failed_key.as_ref() == Some(&key) {
                return self.shown_meanwhile(view, screen);
            }
        }
        let opts = RenderOptions {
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
            paper: true,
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
        // Pixel view also uses nearest sampling when shrinking the pixels.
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
        // Only the main canvas has a shared immutable snapshot on its
        // first frame. Open it on a worker even before a texture exists.
        #[cfg(not(target_arch = "wasm32"))]
        let cold_canvas = self.texture.is_none() && self.snapshot.is_some()
            && self.main_viewport.is_some();
        #[cfg(not(target_arch = "wasm32"))]
        if self.awaiting_page || (threaded && self.texture.is_some()) || (cold_canvas && !quick_page_turn) {
            if !self.worker_ready(ctx) {
                return self.waiting_picture(view, &key, fixed_view, screen);
            }
            // The Pixels view's picture shows where its document pixels
            // now are while the next one is drawn.
            let page_rect = Some(picture_rect);
            // Another page's job (or a stale one) is running: the last
            // picture shows meanwhile, and the job holding the turn
            // repaints when it ends. A page beside the current one
            // yields to it.
            let turns = self.turns.unwrap_or_else(program_turns);
            let turn = match turns.take_or_retry(!self.follows_zoom) {
                Ok(turn) => turn,
                Err(retry) => {
                    if let Some(wait) = retry {
                        ctx.request_repaint_after(wait);
                    }
                    return self.waiting_picture(view, &key, fixed_view, screen);
                }
            };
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
            let gives_up = cancel.clone();
            // Reveal finished rows only when zooming the same drawing. A
            // changed revision must replace the picture in one piece (#3562).
            let zoom_bands = self.key.as_ref().is_some_and(|old| {
                self.zooms_at_once(old, &key) && old.same_but_view(&key, true)
            });
            let settled_scale_pan = zoom_target.is_none() && self.strict_view.is_some_and(|old|
                old.zoom == view.zoom && (old.origin != view.origin || self.strict_pan));
            let auto_preview = !self.strict_sharp && self.stroke_preview_allowed && !opts.wireframe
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
            let progressive_pan = (strict_exact || auto_preview)
                && self.main_viewport.is_some()
                && window.is_none() && opts.preview.is_none() && opts.focus.is_none()
                && (cold_viewport.is_some() || quality_landing || self.key.as_ref().is_some_and(|old|
                    old.same_but_view(&key, true)
                    && (canonical_zoom || settled_scale_pan
                        || (old.zoom == key.zoom && !zoom_now && !zoom_bands))));
            let progressive_zoom = zoom_bands && !progressive_pan;
            // Keep the actual screen distinct from the bounded GPU forecast.
            let placement = self.main_viewport.filter(|_| progressive_pan).map(|v| {
                let placed = if strict_exact {
                    grid_picture(&key_view, picture_rect, (w, h), ppp)
                } else {
                    snap_picture(key_view.rect_to_screen(picture_rect), (w, h), ppp)
                };
                (v, placed)
            });
            let (priority, visible_now) = placement.map(|(v, placed)| {
                let x = |p: f32| ((p - placed.min.x) * ppp).clamp(0.0, w as f32);
                let y = |p: f32| ((p - placed.min.y) * ppp).clamp(0.0, h as f32);
                let bounds = |r: Rect| [
                    x(r.left()).floor() as u32, y(r.top()).floor() as u32,
                    x(r.right()).ceil() as u32, y(r.bottom()).ceil() as u32,
                ];
                let visible = bounds(v);
                (future.map(bounds).unwrap_or(visible), visible)
            }).unzip();
            if self.progressive_page.as_ref().is_some_and(|p| !p.matches(&doc, page)) {
                self.progressive_page = None;
            }
            let keep_still = !progressive_zoom && !progressive_pan && !auto_preview
                && window.is_none() && !opts.wireframe
                && doc.page(page).is_ok_and(|p| p.layers.iter().any(|l| l.shapes.len() >= 4096));
            let prepared = ((progressive_zoom || progressive_pan || auto_preview || keep_still)
                && opts.preview.is_none() && opts.focus.is_none())
                .then(|| self.progressive_page.get_or_insert_with(|| {
                    let prepared = if exact_pan_patches_enabled() || auto_preview {
                        tracedraw_render::ProgressivePage::new_stable_pan_with_geometry(
                            doc.clone(), page, self.stable_pan_geometry.clone(),
                        )
                    } else {
                        tracedraw_render::ProgressivePage::new(doc.clone(), page)
                    };
                    std::sync::Arc::new(prepared)
                }).clone());
            if let Some(p) = &prepared {
                p.set_expanded_pan_cache(self.retention_budget == RetentionBudget::Expanded);
            }
            let (still, prepared) = if keep_still { (prepared, None) } else { (None, prepared) };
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
            // The strict streaming path owns its tiles, including on failure.
            // Do not retain a second full-frame cache reference it cannot use.
            let reuse = if !(strict_exact && progressive_pan)
                && (auto_preview || (!self.strict_sharp && !self.fixed_pan_sheet)
                    || (strict_exact && !zoom_now && !progressive_zoom))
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
            let reserve_direction = if fixed_view.is_some() { self.pan.fixed_direction } else { self.pan.lead };
            let pan_plan = priority.filter(|_| strict_exact && move_reuse.is_none()).map(|bounds| {
                let mut plan = pan_parts::Plan::new(self, &key, &opts, bounds);
                if let Some(visible) = visible_now.filter(|_| future.is_some()) {
                    plan.set_forecast(visible, self.pan.step * ppp);
                }
                plan
            });
            let reserve_direction = if pan_plan.is_some() {
                PanMotion::axis(reserve_direction)
            } else {
                reserve_direction
            };
            // A jump past all cached pixels needs the same first useful
            // tile as a zoom landing. Keep the ordinary queue for thin edges.
            let prioritize_focus = canonical_zoom || (settled_scale_pan
                && pan_plan.as_ref().is_some_and(|plan| plan.pieces.is_empty()));
            let slots = landing_slots(pan_plan.as_ref().and(priority), self.retention_budget, prioritize_focus);
            let focus = priority.zip(placement).map(|([l, t, r, b], (v, placed))| {
                let pointer = ctx.input(|i| i.pointer.hover_pos())
                    .filter(|p| v.contains(*p))
                    .unwrap_or_else(|| v.center());
                let at = (pointer - placed.min) * ppp;
                [(at.x as u32).clamp(l, r.saturating_sub(1).max(l)),
                 (at.y as u32).clamp(t, b.saturating_sub(1).max(t))]
            });
            // Reserve one existing slot for the cursor. A burst of cheap
            // empty tiles must not crowd the most useful preview out.
            let (cursor_tx, cursor) = if prioritize_focus && pan_plan.is_some() && focus.is_some() {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            let (bands_tx, bands) = if cold_viewport.is_some() || (!fine_pass && (progressive_zoom || progressive_pan)) {
                let (tx, regular) = std::sync::mpsc::sync_channel(slots - usize::from(cursor.is_some()));
                (Some(tx), Some(PreviewInbox { regular, cursor, expanded_landing: slots > 24 }))
            } else {
                (None, None)
            };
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
                        "render start ms={} job={trace_id} revision={trace_revision} zoom={trace_zoom:.4} area={picture_rect:?} progressive={progressive_zoom}",
                        edge_trace_ms());
                }
                let publish_viewport = |bounds, reused, image| {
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
                let viewport_ready = |bounds, reused, image| {
                    publish_viewport(bounds, reused, pan_parts::Viewport::Full(image))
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
                            if queue_preview_sized(slots, tx, at, try_to_image(&p, lut.as_deref())?, true) {
                                wake.request_repaint();
                            }
                            Some(())
                        },
                    );
                }
                let mut turn = turn;
                let streamed = pan_plan.is_some();
                let reused = pan_plan.and_then(|plan| plan.paint(
                    &doc, page, &opts, prepared.as_deref(), lut.as_deref(), &gives_up, reserve_direction,
                    prioritize_focus, focus, &mut turn,
                    |at, pixels| {
                        let size = pixels.resolution();
                        let cursor_tile = focus.is_some_and(|[x, y]| {
                        x >= at[0] && y >= at[1] && ((x - at[0]) as usize) < size[0]
                            && ((y - at[1]) as usize) < size[1]
                    });
                    let sender = cursor_tx.as_ref().filter(|_| cursor_tile).or(bands_tx.as_ref());
                    if sender.is_some_and(|tx| queue_preview_sized(slots, tx, at, pixels, false)) {
                            if edge_trace_enabled() {
                                log::info!(target: "tracedraw::edge_trace",
                                    "exact patch queued ms={} job={trace_id} pos={at:?} size={size:?}", edge_trace_ms());
                            }
                            wake.request_repaint();
                        }
                    }, &publish_viewport,
                )).or_else(|| reuse.filter(|_| !streamed).and_then(|(pixels, rect)| {
                    let patch = |at, rows: ColorImage| {
                        if let Some(tx) = bands_tx.as_ref().filter(|_| progressive_pan) {
                            let [width, height] = rows.resolution();
                            if queue_preview_sized(slots, tx, at, rows, false) {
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
                        prepared.as_deref(), PanSchedule { visible: priority, reserve_direction }, patch, &viewport_ready)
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
                let from_move = moved.is_some();
                let from_patches = reused.is_some();
                // When a jump leaves no reusable pixels, the visible
                // rectangle still wins over the reserve around it.
                let reused = reused.or_else(|| {
                    if streamed { return None; }
                    let priority = priority?;
                    fresh_pan_picture(&doc, page, &opts, priority, lut.as_deref(),
                        &gives_up, prepared.as_deref(), reserve_direction, |at, pixels| {
                            if bands_tx.as_ref().is_some_and(|sender| queue_preview_sized(slots, sender, at, pixels, false)) {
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
                    PanPicture::Reserve(ready) => JobPicture::PanReserve(ready),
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
                            visit_display_rows(y0, rows, lut, first_row, |y, part| {
                                if queue_preview_sized(slots, bands_tx, [0, y], part.clone(), false) {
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
                        None if still.is_some() => still.as_ref()?.render_still(&opts, &gives_up),
                        None => render_page_cancellable(&doc, page, &opts, &gives_up),
                    }.filter(|_| !gives_up.load(std::sync::atomic::Ordering::Relaxed))
                        .and_then(|pm| try_to_image(&pm, lut.as_deref())).map(JobPicture::Whole),
                }));
                if edge_trace_enabled() {
                    log::info!(target: "tracedraw::edge_trace",
                        "render end ms={} job={trace_id} revision={trace_revision} ready={} pan_patches={from_patches} move_patches={from_move}", edge_trace_ms(), image.is_some());
                }
                let complete = image.is_some() && !gives_up.load(std::sync::atomic::Ordering::Relaxed);
                let _ = tx.send(image.map(|i| (i, t.elapsed().as_secs_f64(), stable_picture)));
                drop(doc);
                drop(stale);
                drop(turn);
                wake.request_repaint();
                if let Some((p, token)) = warm.filter(|_| complete) {
                    p.warm_stroke_preview(opts.view.zoom, &token);
                }
            }) {
                self.worker_failed(ctx, error);
                return self.waiting_picture(view, &key, fixed_view, screen);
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
            return self.waiting_picture(view, &key, fixed_view, screen);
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

    /// The wide level is part of the shared history budget in the smaller
    /// modes. Reserve its planned footprint before the upload can arrive.
    #[cfg(not(target_arch = "wasm32"))]
    fn shared_backdrop_bytes(&self) -> u64 {
        let resident = self.backgrounds.wide.as_ref().map_or(0, |b| b.texture.byte_size() as u64);
        let pending = self.backdrop_job.as_ref().filter(|j| j.kind == BackKind::Wide)
            .map_or(0, |j| u64::from(j.size.0) * u64::from(j.size.1) * 4);
        resident + pending
    }

    /// Apply memory changes even on frames which skip the backdrop pass.
    /// Shared borrows room for the sheet texture from parked views.
    /// Separate can finish an existing sheet but never starts a new one.
    #[cfg(not(target_arch = "wasm32"))]
    fn trim_backdrops(&mut self) {
        self.limit_backdrops(true, usize::MAX);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn limit_backdrops(&mut self, strict: bool, side: usize) -> (bool, bool) {
        let budget = self.retention_budget;
        let wide = strict && side >= 4096 && budget >= RetentionBudget::Separate
            && (budget >= RetentionBudget::Shared || self.backgrounds.wide.is_some()
                || self.backdrop_job.as_ref().is_some_and(|j| j.kind == BackKind::Wide));
        let detail = strict && side >= 2048 && (budget == RetentionBudget::Expanded
            || (budget == RetentionBudget::Separate && !wide));
        if !wide { self.backgrounds.wide = None; }
        if !detail {
            self.backgrounds.detail = None;
            self.detail_motion = None;
        }
        if self.backdrop_job.as_ref().is_some_and(|j| match j.kind {
            BackKind::Overview => false,
            BackKind::Wide => !wide,
            BackKind::Detail => !detail,
        }) {
            self.backdrop_job = None;
        }
        (wide, detail)
    }

    /// The low-resolution overview covers the drawing, including the
    /// pasteboard (#2048). Refine it only when more density is useful.
    /// Wide and overview wait for rest. A small motion crop can use a
    /// snapshot already shared with the foreground worker.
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
        // A fully cached pan can keep "rested" true for the entire
        // gesture. Local crops need a stationary camera as well.
        let now = ctx.input(|i| i.time);
        let stationary = self.detail_stationary(view, rect, now);
        let quality = ViewQuality::current(true, wireframe);
        let side = ctx.input(|i| i.max_texture_side);
        let (allow_wide, can_detail) = self.limit_backdrops(self.strict_sharp, side);
        // Borrow only an existing snapshot during a stable pan. Never
        // clone a document on the input thread to speculate.
        let moving = can_detail && allow_wide && self.snapshot.is_some() && self.zoom_target.is_none()
            && !self.follows_zoom && self.pan.predicts(view, rect, now);
        let keep_motion = self.detail_motion.is_some_and(|(start, zoom, dir)| {
            zoom == view.zoom && (0.0..=0.35).contains(&(now - start))
                && dir.dot(self.pan.prediction) >= 0.0
        });
        let ppp = ctx.pixels_per_point();
        let (aw, ah) = (area.width(), area.height());
        if !(aw.is_finite() && ah.is_finite() && aw > 0.0 && ah > 0.0) {
            return None;
        }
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
        // Validate even the overview before uploading a completed texture.
        if self.backdrop_job.as_ref().is_some_and(|job| !job.key.same_content(&key) ||
            (job.kind == BackKind::Detail && !keep_motion
                && (!stationary || self.job.is_some() || self.rested.is_none()))) {
            self.backdrop_job = None;
        }
        // The one on its thread: taken when ready.
        if let Some(job) = &self.backdrop_job {
            match job.rx.try_recv() {
                Ok(Some(image)) => {
                    let job = self.backdrop_job.take()?;
                    self.failed_backdrop = None;
                    self.backgrounds.install(ctx, &job, image);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    let job = self.backdrop_job.take()?;
                    self.failed_backdrop = Some((job.key.clone(), job.kind, job.page_rect));
                }
            }
        }
        if self.backgrounds.detail.as_ref().is_some_and(|b| !b.key.same_content(&key)) {
            self.backgrounds.detail = None;
        }
        if self.backgrounds.wide.as_ref().is_some_and(|b| !b.key.same_content(&key)) {
            self.backgrounds.wide = None;
        }
        let overview = self.backgrounds.overview.as_ref().filter(|b| b.key.same_content(&key));
        let base = overview.map(|b| (b.texture.id(), view.rect_to_screen(b.page_rect)));
        // Hold the compatible sheet through resizes. Update it at rest, in
        // the same slot, without excluding the sharper compatible crops.
        let refresh = overview.is_some_and(|b| b.key.size != key.size)
            && stationary && self.job.is_none();
        let have = base.is_some() && !refresh;
        // Never wait for a pause to start the first fallback while navigating.
        // Only use a snapshot already shared by the foreground renderer.
        let urgent = base.is_none() && self.strict_sharp && self.snapshot.is_some()
            && self.strict_view.is_some_and(|old| old.zoom != view.zoom || old.origin != view.origin)
            && self.requested_picture.as_ref().is_some_and(|k| k.page == page && k.revision == revision
                && k.focus.is_none() && k.preview.is_none());
        // Avoid a new large allocation on a small display in Shared mode.
        let upgrade = if have && allow_wide && self.job.is_none()
            && (self.retention_budget == RetentionBudget::Expanded
                || (self.retention_budget == RetentionBudget::Shared
                    && rect.width().max(rect.height()) * ppp >= 2048.))
            && self.backgrounds.wide.is_none() && self.backdrop_job.is_none()
            && (view.zoom * ppp > 1.75 * scale as f32 || rect.width() * ppp >= 3000.)
        {
            doc.page(page).ok().and_then(|p| {
                let sheet = tracedraw_core::geometry::Rect::from_origin_size((0., 0.), p.size);
                // For workflows that use the pasteboard as the main work area,
                // keep the new scheduling but spread the wide level across it.
                let sheet = if std::env::var_os("TRACEDRAW_FULL_DRAWING_BACKDROP")
                    .is_some_and(|v| v == "1")
                {
                    area
                } else {
                    sheet
                };
                wide_plan(area, sheet, side)
            }).filter(|plan| plan.1 > scale * 1.2)
        } else { None };
        // A future strip beside the sheet may have only the overview.
        let candidate = moving && self.backgrounds.wide.is_some()
            && self.detail_motion.is_none_or(|(t, _, _)| now < t || now - t >= 0.24);
        let target_rect = if candidate { leading_strip(rect, self.pan.step) } else { rect };
        let base_scale = self.backgrounds.wide.as_ref()
            .filter(|b| view.rect_to_screen(b.page_rect).expand(0.5 / ppp).contains_rect(target_rect))
            .map_or(scale, |b| b.texture.size()[0] as f64 / b.page_rect.width());
        let ahead = candidate && f64::from(view.zoom * ppp) > 2.0 * base_scale;
        let plan = if upgrade.is_none() && have && can_detail && ((!moving && self.job.is_none()) || ahead) {
            detail_plan(view, target_rect, ppp, side, base_scale)
        } else { None };
        let detail = plan.as_ref().is_some_and(|(_, target, _, _)| {
            !self.backgrounds.detail.as_ref().is_some_and(|b| {
                let actual = b.texture.size()[0] as f64 / b.page_rect.width();
                actual >= *target * 0.99999
                    && view.rect_to_screen(b.page_rect).contains_rect(target_rect.shrink(1.0))
            })
        });
        let kind = if !have {
            BackKind::Overview
        } else if upgrade.is_some() {
            BackKind::Wide
        } else if detail {
            if !stationary && !ahead {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(BACKDROP_REST));
                return base;
            }
            BackKind::Detail
        } else {
            return base;
        };
        let forecast = kind == BackKind::Detail && ahead;
        if self.backdrop_job.is_none() && self.worker_ready(ctx) {
            // Not in a frame the hand is moving in: the copy of the
            // drawing made below may take that frame's time. (The
            // pointer's speed reads still for the first frames of a
            // move, so a move in this very frame counts too.)
            let idle = ctx.input(|i| {
                i.pointer.is_still()
                    && i.pointer.time_since_last_movement() > 0.0
                    && !i.pointer.any_down()
                    && i.keys_down.is_empty()
            });
            match self.rested {
                Some(since) if !urgent && !forecast && now - since >= BACKDROP_REST && !idle => {
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(BACKDROP_IDLE));
                }
                _ if urgent || forecast || self.rested.is_some_and(|since| now - since >= BACKDROP_REST) => {
                    // Motion forecasts are rate-limited and use a single worker.
                    // Keep the entire page available while this worker runs.
                    let (area, scale, w, h) = upgrade.or(plan).unwrap_or((area, scale, w, h));
                    if crate::pan_bench::enabled() {
                        let name = match kind {
                            BackKind::Wide => "wide", BackKind::Detail => "detail", BackKind::Overview => "overview",
                        };
                        eprintln!("PAN_LEVEL {name} {scale} {w} {h} {} {} {} {}", area.x0, area.y0, area.x1, area.y1);
                    }
                    let opts = RenderOptions {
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
                        // High-detail fallbacks should retain glyphs and thin curves.
                        draft_quality: Some(if kind != BackKind::Overview {
                            tracedraw_render::DraftQuality {
                                tiny_text_strips: false,
                                quick_curves: false,
                                ..key.quality.draft
                            }
                        } else { key.quality.draft }),
                        focus: None,
                        paper: true,
                        smooth_bitmaps: key.quality.smooth_bitmaps,
                        ..Default::default()
                    };
                    let page_rect = tracedraw_core::geometry::Rect::new(
                        area.x0,
                        area.y1 - h as f64 / scale,
                        area.x0 + w as f64 / scale,
                        area.y1,
                    );
                    if self.failed_backdrop.as_ref().is_some_and(|(k, previous, crop)| {
                        k == &key && *previous == kind && *crop == page_rect
                    }) {
                        return base;
                    }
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
                                .filter(|_| !gives_up.load(std::sync::atomic::Ordering::Relaxed))
                                .and_then(|pm| try_to_image(&pm, lut.as_deref()));
                        let _ = tx.send(image);
                        drop(doc);
                        drop(stale);
                        wake.request_repaint();
                    }) {
                        self.worker_failed(ctx, error);
                        return base;
                    }
                    self.worker_retry_until = None;
                    if kind == BackKind::Detail {
                        self.detail_motion = forecast.then_some((now, view.zoom, self.pan.prediction));
                    }
                    self.backdrops += 1;
                    self.backdrop_job = Some(BackJob {
                        kind, key, page_rect, size: (w, h), rx, cancel,
                    });
                    if kind == BackKind::Wide && self.retention_budget == RetentionBudget::Shared {
                        self.trim_retained_textures();
                    }
                    return base;
                }
                Some(since) => {
                    let wait = (BACKDROP_REST - (now - since)).max(0.0);
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
                }
                None => {}
            }
        }
        base
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn backdrop_upgrades(&self, view: &View) -> impl Iterator<Item = (TextureId, Rect)> + '_ {
        self.backgrounds.upgrades(*view)
    }

    /// True once the backdrop of the drawing at `revision` is there.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub fn has_backdrop(&self, revision: u64) -> bool {
        self.backgrounds.overview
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
        self.backgrounds.overview.as_ref().map(|b| b.texture.id())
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
            self.strict_sharp && key.preview.is_none()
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

    // Keep separate retention quotas where needed, but draw from one set
    // of compatible pictures. Exact placement still checks each tile.
    #[cfg(not(target_arch = "wasm32"))]
    fn parked_levels(&self) -> impl Iterator<Item = &Level> {
        self.pan_regions.iter().rev().chain(self.levels.iter().rev())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn parked_primary(&self, id: TextureId) -> Option<&Level> {
        self.parked_levels().find(|l| l.texture.id() == id)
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
        for level in self.parked_levels() {
            if let Some(region) = locate(&level.key, level.page_rect, &level.texture) {
                if region.1.contains_rect(wanted) {
                    return vec![region];
                }
                partial(region, level.pixels.is_some() || level.stable_gpu_tile, &mut regions);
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
        let at = Self::align_piece(old, view.rect_to_screen(self.page_rect?), view, wanted.ppp);
        Some((self.texture.as_ref()?.id(), at))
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


    /// Exact regions and compatible cached pictures behind them. The compositor
    /// normally prefers exact regions and finished bands over the fallback.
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
        let complete = regions_cover(wanted, &regions);
        if complete {
            self.focus_cover = None;
            self.zoom_bands = None;
            if edge_trace_enabled() && self.move_commit_revision == Some(key.revision) {
                log::info!(target: "tracedraw::edge_trace",
                    "move exact frame submitted ms={} revision={}", edge_trace_ms(), key.revision);
            }
            self.move_commit_revision = None;
            self.history_handoff = None;
            self.move_damage = None;
            // A pan or a repeated repaint can change only the destination
            // rectangles. Avoid rescanning every queue and cloning every
            // texture handle when the exact sources and order are unchanged.
            let prior = if live_move { self.move_frame.take() } else { self.sharp_frame.take() };
            let textures = match prior {
                Some(mut old) if old.textures.len() == regions.len()
                    && old.textures.iter().zip(&regions).all(|((t, _), (id, _))| t.id() == *id) =>
                {
                    for ((_, at), (_, next)) in old.textures.iter_mut().zip(&regions) {
                        *at = *next;
                    }
                    old.textures
                }
                _ => regions.iter().filter_map(|&(id, at)| {
                    self.region_texture(id).map(|t| (t.clone(), at))
                }).collect(),
            };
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
            // Layer switches can arrive between pan/zoom frames. The retained
            // picture is a backdrop only: never count it as current coverage.
            let compatible = frame.ppp == ppp && frame.key.page == key.page
                && frame.key.wireframe == key.wireframe
                && frame.key.simulate_overprints == key.simulate_overprints
                && frame.key.complex_effects == key.complex_effects && frame.key.proof == key.proof
                && frame.key.focus == key.focus;
            if compatible && self.history_handoff == Some(key.revision) && !live_move
                && frame.key.quality.smooth_bitmaps == key.quality.smooth_bitmaps
                && frame.key.pixels.is_none() && key.pixels.is_none()
            {
                if frame.view.zoom == view.zoom && frame.view.origin == view.origin {
                    ordinary.extend(frame.textures.iter().map(|(t, at)| (t.id(), *at)));
                } else {
                    ordinary.extend(frame.projected(*view, wanted));
                }
                return (regions, ordinary);
            }
            if compatible && frame.viewport == wanted
                && frame.view.zoom == view.zoom && frame.view.origin == view.origin
                && ((live_move && frame.key.revision == key.revision)
                    || self.move_commit_revision == Some(key.revision))
                && frame.key.quality == key.quality
            {
                let fallback = frame.textures.iter().map(|(t, at)| (t.id(), *at)).collect();
                return (if live_move { Vec::new() } else { regions }, fallback);
            }
            self.move_frame = None;
            self.history_handoff = None;
        }
        if !complete && !live_move {
            // A pan changes scheduling, never the validity of a compatible
            // picture. Reproject only into gaps left by exact pixels.
            // A recent low-resolution picture must not hide a closer cached scale.
            // Keep exact-region fallbacks first and preserve paint order within a scale.
            let device_zoom = view.zoom * ppp;
            let distance = |z| scale_distance(z, device_zoom);
            let mut candidates = Vec::new();
            if let Some(frame) = self.sharp_frame.as_ref() {
                let d = distance(frame.view.zoom * frame.ppp);
                candidates.extend(frame.projected(*view, wanted).map(|piece| (d, piece)));
            }
            // A zoom-out can reveal pixels outside the last picture. Use
            // older, wider pictures of this drawing in the remaining gaps.
            // These never count as exact coverage or trigger texture uploads.
            let mut append = |old: &Key, area, texture: &TextureHandle| {
                if old.same_but_view(key, true) {
                    let at = Self::align_piece(old, view.rect_to_screen(area), view, ppp);
                    if at.intersect(wanted).is_positive() {
                        candidates.push((distance(old.zoom * old.ppp), (texture.id(), at)));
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
            for level in self.parked_levels() {
                append(&level.key, level.page_rect, &level.texture);
                for (key, area, texture) in level.other_textures() {
                    append(key, area, texture);
                }
            }
            candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
            for (_, piece) in candidates {
                if !ordinary.contains(&piece) {
                    ordinary.push(piece);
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
        if complete {
            ordinary.clear();
            if !live_move {
                self.touch_exact_regions(&regions);
            }
        }
        (regions, ordinary)
    }

    // Strict hits bypass back_to_level. Keep every contributor to a returned
    // mosaic recent in both eviction queues, including GPU-only pieces.
    #[cfg(not(target_arch = "wasm32"))]
    fn touch_exact_regions(&mut self, regions: &[(TextureId, Rect)]) {
        let visible = |id| regions.iter().any(|r| r.0 == id);
        if regions.len() == 1 && self.texture.as_ref().is_some_and(|t| visible(t.id())) {
            return;
        }
        for queue in [&mut self.levels, &mut self.pan_regions] {
            let mut changed = false;
            for level in queue.iter_mut() {
                if level.textures().any(|t| visible(t.id())) {
                    self.retention_clock = self.retention_clock.saturating_add(1);
                    level.parked_at = self.retention_clock;
                    changed = true;
                }
            }
            if changed {
                queue.sort_by_key(|l| l.parked_at);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn region_texture(&self, id: TextureId) -> Option<&TextureHandle> {
        self.composite_pan.iter().flat_map(|r| r.pieces.iter().map(|p| &p.texture))
            .chain(self.pan_fragments.iter().map(|p| &p.texture))
            .chain(self.job.iter().filter_map(|job| job.pan_parts.as_ref()).flatten().map(|p| &p.texture))
            .chain(self.texture.iter())
            .chain(self.parked_levels().flat_map(Level::textures))
            .find(|t| t.id() == id)
    }

    /// A cold page or incomplete pan can have visible tiles but no complete
    /// sharp frame. Pin the already uploaded tiles before cancelling their job.
    /// Only run this scan at the edit boundary, never on every paint.
    #[cfg(not(target_arch = "wasm32"))]
    fn partial_history_frame(&self, revision: u64) -> Option<SharpFrame> {
        let key = self.requested_picture.as_ref()?;
        if !self.strict_sharp || key.revision != revision || key.preview.is_some()
            || key.focus.is_some() || key.pixels.is_some()
        {
            return None;
        }
        let view = self.strict_view?;
        let viewport = self.main_viewport?;
        let mut ordinary = Vec::new();
        let mut regions = self.exact_regions(key, &view, key.ppp, viewport, Some(&mut ordinary));
        if let Some(parts) = self.job.as_ref().and_then(Job::uploaded_parts) {
            regions.extend(parts.iter().filter_map(|piece| {
                let at = exact_placement(&piece.key, key, piece.area, &view, key.ppp)?;
                at.intersect(viewport).is_positive().then_some((piece.texture.id(), at))
            }));
        }
        regions.extend(ordinary);
        if !self.picture_failed {
            if let (Some(old), Some(area), Some(texture)) = (&self.key, self.page_rect, &self.texture) {
                let at = view.rect_to_screen(area);
                if old.same_cache_family(key, true) && at.intersect(viewport).is_positive()
                    && !regions.iter().any(|&(id, _)| id == texture.id())
                {
                    regions.push((texture.id(), at));
                }
            }
        }
        let mut textures: Vec<_> = regions.into_iter().filter_map(|(id, at)| {
            self.region_texture(id).map(|t| (t.clone(), at))
        }).collect();
        // A strip-only cold render has no full picture yet. Its unfilled
        // pixels are transparent, so only use it as the last backdrop.
        if textures.is_empty() {
            let (_, at, bands) = self.incoming(&view, key.ppp)?;
            if bands.iter().any(|band| band.intersect(viewport).is_positive()) {
                textures.push((self.job.as_ref()?.incoming.as_ref()?.clone(), at));
            }
        }
        (!textures.is_empty()).then(|| SharpFrame {
            key: key.clone(), viewport, ppp: key.ppp, view, textures,
        })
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
    pub(crate) fn retain_text_viewport(&mut self, page: PageId, after: u64) {
        let Some(old) = self.requested_picture.as_ref() else { return };
        if !self.strict_sharp || self.picture_failed || old.page != page
            || old.revision == after || old.preview.is_some()
            || old.focus.is_some() || old.pixels.is_some()
        {
            return;
        }
        let before = old.revision;
        self.retain_before_move_commit(before);
        if self.move_frame.is_none() {
            self.move_frame = self.partial_history_frame(before);
        }
        // Do not cancel a running text-background worker. The completed
        // frame clears the handoff and only exact pieces count as coverage.
        if self.move_frame.as_ref().is_some_and(|frame| frame.key.page == page) {
            self.history_handoff = Some(after);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn retain_across_history(&mut self, before: u64, after: u64) {
        self.retain_before_move_commit(before);
        if self.move_frame.is_none() {
            self.move_frame = self.partial_history_frame(before);
        }
        self.history_handoff = self.move_frame.as_ref().map(|_| after);
        self.move_commit_revision = None;
        self.move_damage = None;
        if let Some(job) = self.job.as_ref().filter(|job| job.key.revision != after) {
            job.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn has_move_seed(&self, page: PageId, revision: u64) -> bool {
        self.move_seed.as_ref().is_some_and(|(key, _)| key.page == page && key.revision == revision)
    }

    /// The last picture, where its part of the page now is on screen
    /// (while a new one is drawn on its thread).
    #[cfg(not(target_arch = "wasm32"))]
    fn shown_meanwhile(&self, view: &View, screen: Rect) -> Option<(TextureId, Rect)> {
        let t = self.texture.as_ref()?;
        // A kept picture of a zoom nearer the view's, covering what the
        // window shows, is sharper than the last one scaled (#3894).
        if let (Some(cur), Some(cur_rect)) = (self.key.as_ref(), self.page_rect) {
            if !self.follows_zoom && (!self.levels.is_empty() || !self.pan_regions.is_empty()) {
                let a = view.to_page(screen.left_top());
                let b = view.to_page(screen.right_bottom());
                let visible = tracedraw_core::geometry::Rect::new(
                    a.x.min(b.x),
                    a.y.min(b.y),
                    a.x.max(b.x),
                    a.y.max(b.y),
                );
                let retained = self.parked_levels()
                    .filter(|l| l.key.same_but_view(cur, true))
                    .map(|l| (Some(l), l.key.zoom, l.page_rect));
                let pictures = std::iter::once((None, cur.zoom, cur_rect)).chain(retained);
                if let Some(l) = nearest_level(pictures, view.zoom, visible).flatten() {
                    return Some((l.texture.id(), view.rect_to_screen(l.page_rect)));
                }
            }
        }
        Some((
            t.id(),
            self.page_rect.map_or(screen, |r| view.rect_to_screen(r)),
        ))
    }

    /// Draw a same-scale cached picture one texel per device pixel.
    /// A fractional pan otherwise interpolates neighbouring texels.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn align_pan_picture(&self, tex: TextureId, at: Rect, view: &View, ppp: f32) -> Rect {
        let key = if self.texture.as_ref().is_some_and(|t| t.id() == tex) {
            self.key.as_ref()
        } else {
            self.parked_primary(tex).map(|level| &level.key)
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
        let parked = self.parked_primary(primary);
        let pieces = active.into_iter().flat_map(|frame| &frame.pieces)
            .map(|p| (&p.key, p.area, &p.texture))
            .chain(parked.into_iter().flat_map(Level::other_textures));
        let mut covered = std::borrow::Cow::Borrowed(covered);
        for (key, area, texture) in pieces.filter(|(_, _, texture)| texture.id() != primary) {
            let at = Self::align_piece(key, view.rect_to_screen(area), view, ppp);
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
        let level = self.parked_primary(fallback)?;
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
            self.park_composite_before_replace(&key, page_rect);
            self.composite_pan = None;
            if self.cache_pan_regions && self.fixed_pan_sheet && page_rect.is_some() {
                self.stash_pan_region(&key);
            } else {
                // Wheel targets use a compact sheet. Preserve compatible
                // stationary pan regions so a reverse wheel turn can reuse them.
                self.pan_regions.retain(|r| r.key.same_cache_family(&key, true));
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
                if !self.parked_texture_id(old.id()) {
                    let level = self.parked_front_texture(k, old, r);
                    self.levels.push(level);
                }
            }
        }
        if let Some(incoming) = incoming {
            self.texture = Some(incoming);
        } else if let Some(image) = &image {
            if self.texture.as_ref().is_some_and(|t|
                self.sharp_frame_owns(t.id(), key.zoom) || self.parked_texture_id(t.id()))
            {
                self.texture = Some(ctx.load_texture("page", image.clone(), filter));
            } else if let Some(t) = &mut self.texture {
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
    pub(crate) fn exact_zoom_ready(&self, target: &View, page: PageId, revision: u64, ppp: f32) -> bool {
        let (Some(key), Some(viewport)) = (&self.requested_picture, self.main_viewport) else { return false };
        if !self.strict_sharp || self.awaiting_page || self.picture_failed || key.page != page
            || key.revision != revision || key.ppp != ppp || key.preview.is_some()
            || key.focus.is_some() || key.draft || key.pixels.is_some()
        {
            return false;
        }
        let mut landing = key.clone();
        landing.zoom = target.zoom;
        self.ready_exact_pan(&landing, target, ppp, viewport).is_some()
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
            bytes = bytes.saturating_add(pixels.pixels().len() as u64 * 4);
            updates.push((edge_key, edge_area, pixels));
        }
        // Limit retained textures under repeated, tiny diagonal pans.
        // Fall back to one exact picture rather than silently dropping
        // a contributing strip and showing an uncovered seam.
        if pieces.len() + updates.len() > 24 || bytes > KEPT_TEXTURE_BYTES / 2 {
            return Err(image);
        }
        let uploaded: usize = updates.iter().map(|(_, _, p)| p.pixels().len()).sum();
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
        // A strip leaving the current crop can be needed on the very next
        // change of direction. Keep it under the normal pan cache budget.
        if self.cache_pan_regions {
            if let Some(previous) = self.composite_pan.take() {
                for piece in previous.pieces {
                    let id = piece.texture.id();
                    if !compatible(&piece.key) || pieces.iter().any(|p| p.texture.id() == id)
                        || self.parked_texture_id(id)
                    {
                        continue;
                    }
                    let mut level = self.parked_texture(piece.key, piece.texture, piece.area);
                    level.bytes += piece.pixels.pixels().len() as u64 * 4;
                    level.pixels = Some(piece.pixels);
                    self.pan_regions.push(level);
                }
                self.trim_retained_textures();
            }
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
        let pixels = image.pixels().len() as u64;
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
            || pixels.resolution() != [old.size.0 as usize, old.size.1 as usize] || texture.size() != pixels.resolution()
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
            || pixels.resolution() != [base.key.size.0 as usize, base.key.size.1 as usize]
        {
            return false;
        }
        let Some(texture) = self.texture.as_mut().filter(|t|
            t.id() == base.texture && t.size() == pixels.resolution())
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
            f.view.zoom != _new_zoom && f.textures.iter().any(|(t, _)| t.id() == _id))
            || (self.history_handoff.is_some() && self.move_frame.as_ref().is_some_and(|f|
                f.textures.iter().any(|(t, _)| t.id() == _id)));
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
            stable_gpu_tile: false,
            #[cfg(not(target_arch = "wasm32"))]
            parked_at: {
                self.retention_clock = self.retention_clock.saturating_add(1);
                self.retention_clock
            },
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn parked_texture_id(&self, id: TextureId) -> bool {
        self.levels.iter().any(|level| level.texture.id() == id)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn parked_texture_id(&self, id: TextureId) -> bool {
        self.pan_fragments.iter().any(|p| p.texture.id() == id)
            || self.parked_levels().any(|l| l.textures().any(|t| t.id() == id))
    }

    fn parked_front_texture(&mut self, key: Key, texture: TextureHandle, rect: tracedraw_core::geometry::Rect) -> Level {
        let level = self.parked_texture(key, texture, rect);
        #[cfg(not(target_arch = "wasm32"))]
        let level = {
            let mut level = level;
            if let Some((pixels, true)) = &self.pan_pixels {
                level.bytes += pixels.pixels().len() as u64 * 4;
                level.pixels = Some(pixels.clone());
            }
            level
        };
        level
    }

    /// Keep the texture handles of a completed viewport after a zoom or jump.
    /// A fragmented viewport counts as one parked level, with all its bytes.
    #[cfg(not(target_arch = "wasm32"))]
    fn park_composite(&mut self, next: &Key) {
        self.park_composite_before_replace(next, None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn park_composite_before_replace(&mut self, next: &Key, next_area: Option<tracedraw_core::geometry::Rect>) {
        if !self.composite_pan.as_ref()
            .is_some_and(|f| f.key.same_cache_family(next, true)
                && (f.key.zoom != next.zoom || f.key.quality != next.quality || f.key.draft != next.draft
                    || (self.strict_sharp && next_area.is_some_and(|a|
                        a.x0 >= f.area.x1 || a.x1 <= f.area.x0 || a.y0 >= f.area.y1 || a.y1 <= f.area.y0))))
        {
            return;
        }
        let Some(frame) = self.composite_pan.take() else { return };
        let mut pieces = frame.pieces;
        if let Some(piece) = pieces.pop() {
            let mut level = self.parked_texture(piece.key, piece.texture, piece.area);
            level.bytes += piece.pixels.pixels().len() as u64 * 4;
            level.pixels = Some(piece.pixels);
            level.bytes += pieces.iter().map(|p| p.texture.byte_size() as u64 + p.pixels.pixels().len() as u64 * 4).sum::<u64>();
            level.pieces = pieces;
            level.committed_viewport = true;
            self.levels.push(level);
            self.trim_retained_textures();
        }
    }

    fn trim_retained_textures(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.trim_backdrops();
            let max_bytes = match self.retention_budget {
                RetentionBudget::Separate => {
                    let budget = KEPT_TEXTURE_BYTES.saturating_sub(self.shared_backdrop_bytes().div_ceil(2));
                    trim_kept_levels(&mut self.levels, ZOOM_PICTURES_KEPT, budget);
                    trim_kept_levels(&mut self.pan_regions, PAN_PICTURES_KEPT, budget);
                    return;
                }
                RetentionBudget::Critical => {
                    if edge_trace_enabled() {
                        if self.zoom_bands.is_some() || !self.pan_fragments.is_empty() {
                            log::info!(target: "tracedraw::edge_trace",
                                "texture discard ms={} reason=critical-memory zoom_bands={} pan_fragments={}",
                                edge_trace_ms(), self.zoom_bands.is_some(), self.pan_fragments.len());
                        }
                        for level in &self.pan_regions {
                            level.trace_eviction("pan", "critical-memory", 0);
                        }
                        let keep = self.levels.iter().rposition(|level| level.committed_viewport);
                        for (i, level) in self.levels.iter().enumerate() {
                            if Some(i) != keep {
                                level.trace_eviction("zoom", "critical-memory", KEPT_TEXTURE_BYTES / 2);
                            }
                        }
                    }
                    self.zoom_bands = None;
                    self.pan_fragments.clear();
                    self.pan_regions.clear();
                    // The immediately previous viewport can be shown using
                    // its texture handles alone. Pressure can arrive while
                    // rendering the new zoom, so keep that return available
                    // even when the rest of the cache must go.
                    self.levels.retain(|level| level.committed_viewport);
                    let older = self.levels.len().saturating_sub(1);
                    self.levels.drain(..older);
                    if let Some(level) = self.levels.last_mut() {
                        level.discard_cpu_pixels();
                    }
                    trim_kept_levels(&mut self.levels, 1, KEPT_TEXTURE_BYTES / 2);
                    return;
                }
                RetentionBudget::Reduced => KEPT_TEXTURE_BYTES / 2,
                RetentionBudget::Shared => (KEPT_TEXTURE_BYTES * 2).saturating_sub(self.shared_backdrop_bytes()),
                RetentionBudget::Expanded => KEPT_TEXTURE_BYTES * 3,
            };
            let expanded = self.retention_budget == RetentionBudget::Expanded;
            let threshold = if expanded { max_bytes * 3 / 4 } else { max_bytes };
            let mut usage = ParkedUsage::new(self.levels.iter().chain(&self.pan_regions), threshold);
            let max_count = if expanded {
                // Count narrow 4K strips by their footprint. Keep the byte
                // cap and a hard upper bound on traversal cost.
                let small = self.pan_regions.iter().filter(|level|
                    level.bytes < (6 << 20) && level.pieces.len() + level.display_pieces.len() <= 12).count();
                let pieces = self.pan_regions.iter()
                    .map(|l| 1 + l.pieces.len() + l.display_pieces.len()).sum::<usize>();
                let bonus = if pieces <= 256 && usage.bytes <= u128::from(threshold) {
                    small.min(16)
                } else {
                    (small / 2).min(8)
                };
                16 + bonus
            } else {
                ZOOM_PICTURES_KEPT + PAN_PICTURES_KEPT
            };
            // Release optional pan seeds first, even for mosaics. Exact GPU
            // coverage survives without a CPU copy at every retention tier.
            if usage.bytes > u128::from(max_bytes) {
                for level in self.pan_regions.iter_mut().chain(self.levels.iter_mut()) {
                    if usage.bytes <= u128::from(max_bytes) { break; }
                    usage.discard_cpu(level);
                }
            }
            while usage.bytes > u128::from(max_bytes)
                || self.levels.len() + self.pan_regions.len() > max_count
            {
                let (store, oldest) = match (self.levels.first(), self.pan_regions.first()) {
                    // A long pan should not displace the only return zoom.
                    (Some(_), Some(_)) if self.levels.len() == 1 && self.pan_regions.len() > 1 =>
                        ("pan", &mut self.pan_regions),
                    (Some(zoom), Some(pan)) if zoom.parked_at <= pan.parked_at => ("zoom", &mut self.levels),
                    (_, Some(_)) => ("pan", &mut self.pan_regions),
                    (Some(_), None) => ("zoom", &mut self.levels),
                    (None, None) => break,
                };
                let reason = if usage.bytes > u128::from(max_bytes) { "byte-limit" } else { "count-limit" };
                oldest[0].trace_eviction(store, reason, max_bytes);
                usage.evict(oldest.remove(0));
            }
        }
        #[cfg(target_arch = "wasm32")]
        trim_kept_levels(&mut self.levels, ZOOM_PICTURES_KEPT, KEPT_TEXTURE_BYTES);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn stash_pan_region(&mut self, key: &Key) {
        let compatible = |old: &Key| old.zoom == key.zoom && old.same_cache_family(key, true);
        self.pan_regions.retain(|level| level.key.same_cache_family(key, true));
        if self.picture_failed || !self.key.as_ref().is_some_and(compatible)
            || self.texture.as_ref().is_some_and(|t| self.parked_texture_id(t.id()))
        {
            return;
        }
        if let (Some(texture), Some(key), Some(page_rect)) =
            (self.texture.take(), self.key.take(), self.page_rect)
        {
            self.pan_regions.retain(|region| region.key.zoom != key.zoom || region.page_rect != page_rect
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
    }

    /// A kept picture of exactly the view asked for (the view came back
    /// to a zoom it showed): made the picture shown, the one it replaces
    /// kept in its place (#3894). True when there was one.
    fn back_to_level(&mut self, key: &Key) -> bool {
        let Some(i) = self.levels.iter().position(|l| {
            #[cfg(not(target_arch = "wasm32"))]
            if l.other_textures().next().is_some() {
                // A fragment cannot restore the whole view on its own.
                return false;
            }
            l.key.matches_view(key)
        }) else {
            return false;
        };
        let level = self.levels.remove(i);
        if let (Some(t), Some(k), Some(r)) = (self.texture.take(), self.key.take(), self.page_rect)
        {
            if !self.picture_failed && k.same_cache_family(key, true) && !self.parked_texture_id(t.id()) {
                let entry = self.parked_front_texture(k, t, r);
                self.levels.push(entry);
            }
        }
        self.trim_retained_textures();
        self.picture_failed = false;
        self.texture = Some(level.texture);
        #[cfg(not(target_arch = "wasm32"))]
        {
            // matches_view accepts close wheel landings. Only an identical
            // pixel grid can be used as the source of later exact patches.
            self.pan_pixels = level.pixels.filter(|_| level.key == *key).map(|pixels| (pixels, true));
        }
        self.page_rect = Some(level.page_rect);
        self.key = Some(key.clone());
        self.shown_fine = false;
        true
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
        self.poll_job_for_view(ctx, false)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn poll_job_for_view(&mut self, ctx: &Context, retarget: bool) -> bool {
        let Some(job) = &mut self.job else {
            return false;
        };
        use std::sync::atomic::Ordering;

        // A matching, already published viewport can seed the next request.
        // Never wait for a stale one or accept an unrelated completion.
        let published = job.rx.try_recv();
        if retarget && !matches!(&published, Ok(Some((JobPicture::PanViewport { .. }, _, _)))) {
            job.cancel.store(true, Ordering::Relaxed);
        }
        let result = match published {
            Ok(Some((JobPicture::PanViewport { image, bounds, reused, ppp }, seconds, _))) => {
                if !job.cancel.load(Ordering::Relaxed) && ctx.pixels_per_point() == ppp
                    && self.requested_picture.as_ref().is_some_and(|wanted| {
                        wanted.zoom == job.key.zoom && wanted.same_but_view(&job.key, true)
                    })
                {
                    if let Some((key, area)) = job.page_rect.and_then(|r| pan_viewport_geometry(&job.key, r, bounds, ppp)) {
                        if image.resolution() == [key.size.0 as usize, key.size.1 as usize] {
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
                            } else {
                                match (kept, image) {
                                    (Some(kept), pan_parts::Viewport::Full(full)) =>
                                        self.accept_pan_viewport_shared(ctx, full, filter, &key, area, kept, ppp)
                                            .map_err(pan_parts::Viewport::Full),
                                    (_, image) => Err(image),
                                }
                            };
                            if let Err(image) = result {
                                let Some(full) = image.into_full() else {
                                    self.pan_viewport_request = None;
                                    ctx.request_repaint();
                                    return true;
                                };
                                self.accept_picture(ctx, full, filter, key, Some(area), None, true);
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
                                let incoming = job.finish_texture(image.resolution(), stable_pan);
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
                            Some((JobPicture::PanReserve(ready), _, _)) => {
                                self.accept_pan_reserve(ctx, &job, ready);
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

#[cfg(not(target_arch = "wasm32"))]
fn preview_slots(bounds: Option<[u32; 4]>, budget: RetentionBudget) -> usize {
    let Some([l, t, r, b]) = bounds else { return PREVIEW_QUEUE_SLOTS };
    let cap = match budget {
        RetentionBudget::Critical | RetentionBudget::Reduced => PREVIEW_QUEUE_SLOTS,
        RetentionBudget::Separate => 16,
        RetentionBudget::Shared | RetentionBudget::Expanded => 24,
    };
    let pixels = u64::from(r.saturating_sub(l)) * u64::from(b.saturating_sub(t));
    pixels.div_ceil(256 * 1024).clamp(PREVIEW_QUEUE_SLOTS as u64, cap as u64) as usize
}

// On a cold landing the queue carries entire 256px tiles. The ordinary
// pan queue is tuned for thin strips. Both obey the same 16 MiB byte cap.
#[cfg(not(target_arch = "wasm32"))]
fn landing_slots(bounds: Option<[u32; 4]>, budget: RetentionBudget, cold: bool) -> usize {
    let regular = preview_slots(bounds, budget);
    if cold && regular == 24 && budget == RetentionBudget::Expanded {
        48
    } else {
        regular
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn preview_queue_respects_pressure_and_byte_cap() {
    let bounds = Some([0, 0, 3840, 2160]);
    assert_eq!(preview_slots(bounds, RetentionBudget::Critical), 4);
    assert_eq!(preview_slots(bounds, RetentionBudget::Separate), 16);
    assert_eq!(preview_slots(bounds, RetentionBudget::Expanded), 24);
    let (tx, _rx) = std::sync::mpsc::sync_channel(24);
    assert!(!queue_preview_sized(24, &tx, [0, 0],
        ColorImage::filled([512, 512], egui::Color32::WHITE), false));
}

/// Preview messages are optional. The final image is never sent through this queue.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
fn queue_preview(
    tx: &std::sync::mpsc::SyncSender<PreviewUpdate>,
    at: [u32; 2],
    image: impl Into<std::sync::Arc<ColorImage>>,
    approximate: bool,
) -> bool {
    queue_preview_sized(PREVIEW_QUEUE_SLOTS, tx, at, image, approximate)
}

#[cfg(not(target_arch = "wasm32"))]
fn queue_preview_sized(
    slots: usize,
    tx: &std::sync::mpsc::SyncSender<PreviewUpdate>,
    at: [u32; 2],
    image: impl Into<std::sync::Arc<ColorImage>>,
    approximate: bool,
) -> bool {
    let image = image.into();
    // Keep the original 4 x 4 MiB ceiling even on a large display.
    image.pixels().len() <= PREVIEW_MAX_PIXELS * PREVIEW_QUEUE_SLOTS / slots && tx.try_send((at, image, approximate)).is_ok()
}

/// Prepare upload-sized exact pieces once, starting closest to the priority row.
#[cfg(not(target_arch = "wasm32"))]
fn visit_display_rows(
    y: u32,
    pixmap: &tiny_skia::Pixmap,
    lut: Option<&ProofLut>,
    priority: u32,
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
        let top = chunk * rows;
        let bottom = top.saturating_add(rows).min(h);
        let at = y.checked_add(u32::try_from(top).ok()?)?;
        let part = try_image_rows(pixmap, top..bottom, lut)?;
        visit(at, std::sync::Arc::new(part))?;
    }
    Some(())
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
    visit_display_rows(y, &band, None, y + rows as u32 + 2, |top, part| {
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
        assert!(part.pixels().len() <= PREVIEW_MAX_PIXELS);
        for (row, pixels) in part.pixels().chunks_exact(w).enumerate() {
            assert!(pixels.iter().all(|&pixel| pixel == color(top as usize + row)));
        }
        coverage.push([x, top, x + part.resolution()[0] as u32, top + part.resolution()[1] as u32]);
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
    visit_display_rows(0, &band, None, rows as u32, |top, part| {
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
    assert_eq!(part.resolution(), [w, 1]);
    assert!(std::sync::Arc::ptr_eq(part, &exact[0].1));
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
                || parts.last().map(|(y, part)| *y as usize + part.resolution()[1]) != Some(bottom as usize)
            {
                return false;
            }
            missing.extend_from_slice(parts);
            true
        }) {
            return None;
        }
        if edge_trace_enabled() && !missing.is_empty() {
            let pixels: usize = missing.iter().map(|(_, part)| part.pixels().len()).sum();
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
        // Only expanded cold landings have a larger queue.
        // Publish more ready tiles on those frames, without blocking for one.
        let (take, mut pixels_left) = match (self.pan_parts.is_some(), rx.expanded_landing) {
            (true, true) => (48, 2 * PREVIEW_MAX_PIXELS),
            (true, false) => (24, PREVIEW_MAX_PIXELS),
            _ => (PREVIEW_QUEUE_SLOTS, PREVIEW_MAX_PIXELS),
        };
        let mut batch = Vec::new();
        for index in 0..take {
            if pixels_left == 0 {
                ctx.request_repaint();
                break;
            }
            let Ok(([x0,y0], rows, approximate)) = rx.try_recv() else {
                break;
            };
            if self.pan_parts.is_some() {
                pixels_left = pixels_left.saturating_sub(rows.pixels().len());
                if index + 1 == take {
                    ctx.request_repaint();
                }
            }
            let (x0,y0) = (x0 as usize, y0 as usize);
            let (x1,y1) = (x0.saturating_add(rows.resolution()[0]), y0.saturating_add(rows.resolution()[1]));
            if x1 > w || y1 > h || x0 == x1 || y0 == y1 {
                continue;
            }
            let filter = self.filter;
            if self.pan_parts.is_some() {
                if !approximate && rows.resolution()[0] <= side && rows.resolution()[1] <= side {
                    batch.push(([x0 as u32, y0 as u32, x1 as u32, y1 as u32], rows));
                }
                continue;
            }
            if self.incoming.is_none() {
                let Some(pixels) = transparent_picture([w, h]) else {
                    // Only the preview failed. The final picture still
                    // goes through its own channel.
                    self.bands = None;
                    return;
                };
                self.incoming = Some(ctx.load_texture("page-bands", pixels, filter));
            }
            let Some(t) = self.incoming.as_mut() else {
                return;
            };
            t.set_partial([x0, y0], rows, filter);
            let area = [x0 as u32, y0 as u32, x1 as u32, y1 as u32];
            if approximate {
                self.approximate = Some(area);
            } else {
                self.arrived.push(area);
            }
        }
        let (Some(parts), Some(area)) = (self.pan_parts.as_mut(), self.page_rect) else { return };
        // On a cold start every part came from this queue. Preserve the
        // independent handles used by node autoscroll and local move patches.
        // Only a pan with a pre-existing overlap can combine incoming tiles.
        let batch = if parts.len() > self.arrived.len() {
            pan_parts::join_ready(batch, side)
        } else {
            batch
        };
        for (bounds, pixels) in batch {
            let Some((key, area)) = pan_viewport_geometry(&self.key, area, bounds, self.key.ppp)
            else { continue };
            let texture = ctx.load_texture("pan tile", pixels.clone(), self.filter);
            if edge_trace_enabled() {
                log::info!(target: "tracedraw::edge_trace", "pan tile upload ms={} bounds={bounds:?} bytes={}",
                    edge_trace_ms(), pixels.pixels().len() * 4);
            }
            parts.push(PanPiece { key, area, texture, pixels });
            self.arrived.push(bounds);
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
    let len = image.pixels().len();
    if offset > 0 {
        image.pixels_mut().copy_within(..len - offset as usize, offset as usize);
    } else if offset < 0 {
        image.pixels_mut().copy_within((-offset) as usize.., 0);
    }
    for &(x, y, width, height) in edges {
        for row in y..y + height {
            let at = row as usize * w + x as usize;
            image.pixels_mut()[at..at + width as usize].fill(egui::Color32::TRANSPARENT);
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
    fn same_display(&self, other: &Key) -> bool {
        self.ppp == other.ppp
            && self.wireframe == other.wireframe
            && self.simulate_overprints == other.simulate_overprints
            && self.complex_effects == other.complex_effects
            && self.proof == other.proof
    }

    fn set_draft(&mut self, draft: bool) {
        self.draft = draft;
        self.quality = ViewQuality::current(draft, self.wireframe);
    }

    fn with_draft(mut self, draft: bool) -> Self {
        self.set_draft(draft);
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
            && self.same_display(other)
            && self.zoom == other.zoom
            && self.offset == other.offset
            && self.size == other.size
            && self.draft == other.draft
            && self.quality == other.quality
            && self.preview == other.preview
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
            && self.same_display(other)
            && self.page == other.page
            && (any_size || self.size == other.size)
            && self.preview == other.preview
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
    mod camera_queue {
        use super::*;

        #[test]
        fn pan_after_a_notch_does_not_postpone_zoom_cancellation() {
            static TURNS: Turns = Turns::new();
            let ctx = Context::default();
            let doc = Document::new("camera", Size::new(100., 50.));
            let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320., 200.));
            let hold = std::sync::Arc::new(std::sync::Mutex::new(()));
            let mut raster = Raster {
                strict_sharp: true, turns: Some(&TURNS), hold: Some(hold.clone()),
                ..Default::default()
            };
            let mut view = View::default();
            pass(&ctx, &mut raster, &doc, &view, rect, 0.0);
            let gate = hold.lock().unwrap();
            view.zoom_at(rect.center(), 1.15);
            pass(&ctx, &mut raster, &doc, &view, rect, 0.01);
            let token = raster.job.as_ref().unwrap().cancel.clone();
            view.zoom_at(rect.center(), 1.15);
            pass(&ctx, &mut raster, &doc, &view, rect, 0.03);
            let due = raster.settle.as_ref().unwrap().1;
            view.pan(egui::vec2(8., 0.));
            pass(&ctx, &mut raster, &doc, &view, rect, 0.04);
            assert_eq!(raster.settle.as_ref().unwrap().1, due);
            assert!(!token.load(std::sync::atomic::Ordering::Relaxed));
            view.pan(egui::vec2(8., 0.));
            pass(&ctx, &mut raster, &doc, &view, rect, due + 0.001);
            assert!(token.load(std::sync::atomic::Ordering::Relaxed));
            drop(gate);
        }

        #[test]
        fn pan_retargets_diagonal_jumps_after_progress() {
            let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100., 100.));
            let jumped = screen.translate(egui::vec2(40., 40.));
            assert!(!Raster::stale_pan_target(screen, jumped, false));
            assert!(Raster::stale_pan_target(screen, jumped, true));
        let crossing = screen.translate(egui::vec2(53., 0.));
        assert!(!Raster::stale_pan_target(screen, crossing, false));
        assert!(Raster::stale_pan_target(screen, crossing, true));
        assert!(Raster::stale_pan_target(screen, screen.translate(egui::vec2(60., 60.)), false));
            assert!(!Raster::stale_pan_target(screen, screen.translate(egui::vec2(7., 8.)), true));
            assert!(Raster::stale_pan_target(screen, screen.translate(egui::vec2(130., 0.)), false));
        }

        #[test]
        fn tiny_drift_only_warms_the_dominant_edge() {
            let axis = PanMotion::axis;
            assert_eq!(axis(egui::vec2(-64., 2.)), egui::vec2(-64., 0.));
            assert_eq!(axis(egui::vec2(1., -64.)), egui::vec2(0., -64.));
            let diagonal = egui::vec2(32., -11.);
            assert_eq!(axis(diagonal), diagonal);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parked_mosaics_charge_shared_seeds_and_gpu_handles_until_the_last_owner() {
        let ctx = Context::default();
        let doc = Document::new("shared tiles", Size::new(100., 50.));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(32., 32.));
        let mut raster = Raster::default();
        pass(&ctx, &mut raster, &doc, &View::default(), screen, 0.);
        let key = raster.key.clone().unwrap();
        let area = raster.page_rect.unwrap();
        let seed = std::sync::Arc::new(ColorImage::filled([8, 8], egui::Color32::WHITE));
        let make = || ctx.load_texture("shared", seed.clone(), CANVAS_FILTER);
        let shared = make();
        let tile_bytes = 8 * 8 * 4;
        let mut pan = raster.parked_texture(key.clone(), shared.clone(), area);
        pan.pixels = Some(seed.clone());
        pan.bytes += tile_bytes;
        let mut zoom = raster.parked_texture(key.clone(), make(), area);
        zoom.committed_viewport = true;
        zoom.pieces.push(PanPiece { key, area, texture: shared, pixels: seed });
        zoom.bytes += 2 * tile_bytes;
        raster.pan_regions.push(pan);
        raster.levels.push(zoom);

        // Two textures and one Arc. Dropping one of the two CPU handles
        // cannot make room for a third texture.
        let mut usage = ParkedUsage::new(raster.levels.iter().chain(&raster.pan_regions), 0);
        let bytes = u128::from(tile_bytes);
        assert_eq!(usage.bytes, 3 * bytes);
        usage.discard_cpu(&mut raster.pan_regions[0]);
        assert_eq!(usage.bytes, 3 * bytes);
        usage.discard_cpu(&mut raster.levels[0]);
        assert_eq!(usage.bytes, 2 * bytes);
        assert_eq!(raster.levels[0].display_pieces.len(), 1);
        assert_eq!(ParkedUsage::new(raster.levels.iter().chain(&raster.pan_regions), 0).bytes, usage.bytes);
        usage.evict(raster.pan_regions.pop().unwrap());
        assert_eq!(usage.bytes, 2 * bytes);
        usage.evict(raster.levels.pop().unwrap());
        assert_eq!(usage.bytes, 0);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn shared_and_separate_reserve_the_wide_sheet_in_their_byte_limits() {
        let ctx = Context::default();
        let doc = Document::new("sheet", Size::new(100., 50.));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(32., 32.));
        let mut raster = Raster::default();
        pass(&ctx, &mut raster, &doc, &View::default(), screen, 0.);
        let key = raster.key.clone().unwrap();
        let area = raster.page_rect.unwrap();
        let make = || ctx.load_texture("wide", ColorImage::filled([8, 8], egui::Color32::WHITE), CANVAS_FILTER);
        raster.backgrounds.wide = Some(Backdrop {
            key: BackKey {
                revision: 1, page: key.page, area: [0, 0, 100000, 50000], size: (8, 8),
                wireframe: false, simulate_overprints: false, complex_effects: false,
                proof: false, quality: ViewQuality::current(true, false),
            },
            page_rect: area, texture: make(),
        });
        for (tier, total, cost) in [
            (RetentionBudget::Shared, 2 * KEPT_TEXTURE_BYTES, 256),
            (RetentionBudget::Separate, KEPT_TEXTURE_BYTES, 128),
        ] {
            raster.retention_budget = tier;
            let mut level = raster.parked_texture(key.clone(), make(), area);
            level.bytes = total - cost;
            raster.pan_regions.push(level);
            raster.trim_retained_textures();
            assert_eq!(raster.pan_regions.len(), 1);
            assert_eq!(raster.shared_backdrop_bytes(), 256);
            raster.pan_regions[0].bytes += 1;
            raster.trim_retained_textures();
            assert!(raster.pan_regions.is_empty());
            assert!(raster.backgrounds.wide.is_some());
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn expanded_retention_requires_stable_headroom_and_yields_immediately() {
        use RetentionBudget::{Critical, Expanded, Reduced, Separate, Shared};
        let mut p = RetentionPressure::default();
        for _ in 0..3 {
            assert_eq!(p.sample(Some(8 << 30), false), Separate);
        }
        for _ in 0..2 {
            assert_eq!(p.sample(Some(4 << 30), true), Separate);
        }
        assert_eq!(p.sample(Some(4 << 30), true), Expanded);
        assert_eq!(p.sample(Some(3 << 30), true), Expanded);
        assert_eq!(p.sample(Some(2 << 30), true), Shared);
        assert_eq!(p.sample(Some(700 << 20), true), Reduced);
        assert_eq!(p.sample(Some(300 << 20), true), Critical);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn expanded_retention_preserves_more_views_but_still_caps_bytes_and_count() {
        let ctx = Context::default();
        let doc = Document::new("cached", Size::new(100.0, 50.0));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        let mut raster = Raster::default();
        let (active, _) = pass(&ctx, &mut raster, &doc, &View::default(), screen, 0.0);
        let key = raster.key.clone().expect("picture key");
        let page = raster.page_rect.expect("page");
        raster.retention_budget = RetentionBudget::Expanded;
        for _ in 0..17 {
            let texture = ctx.load_texture(
                "retained",
                ColorImage::filled([1, 1], egui::Color32::WHITE),
                TextureOptions::LINEAR,
            );
            let mut entry = raster.parked_texture(key.clone(), texture, page);
            entry.bytes = 8 << 20;
            raster.pan_regions.push(entry);
            raster.trim_retained_textures();
        }
        assert_eq!(raster.pan_regions.len(), 16);
        for entry in &mut raster.pan_regions {
            entry.bytes = 2 << 20;
        }
        for _ in 0..24 {
            let texture = ctx.load_texture("strip", ColorImage::filled([1, 1], egui::Color32::WHITE),
                TextureOptions::LINEAR);
            let mut entry = raster.parked_texture(key.clone(), texture, page);
            entry.bytes = 2 << 20;
            raster.pan_regions.push(entry);
            raster.trim_retained_textures();
        }
        assert_eq!(raster.pan_regions.len(), 32);
        for entry in &mut raster.pan_regions {
            entry.bytes = 32 << 20;
        }
        raster.trim_retained_textures();
        assert_eq!(raster.pan_regions.len(), 9);
        raster.retention_budget = RetentionBudget::Reduced;
        raster.trim_retained_textures();
        assert_eq!(raster.pan_regions.len(), 1);
        assert_eq!(raster.texture.as_ref().map(TextureHandle::id), Some(active));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn texture_retention_reduces_at_once_but_recovers_only_after_stable_headroom() {
        use RetentionBudget::{Critical, Reduced, Separate, Shared};
        let mut pressure = RetentionPressure::default();
        assert_eq!(pressure.sample(None, true), Separate);
        assert_eq!(pressure.sample(Some(2 << 30), true), Separate);
        assert_eq!(pressure.sample(None, true), Separate);
        assert_eq!(pressure.sample(Some(2 << 30), true), Separate);
        assert_eq!(pressure.sample(Some(2 << 30), true), Separate);
        assert_eq!(pressure.sample(Some(2 << 30), true), Shared);
        assert_eq!(pressure.sample(Some(1536 << 20), true), Shared);
        assert_eq!(pressure.sample(Some(700 << 20), true), Reduced);
        assert_eq!(pressure.sample(Some(0), true), Critical);
        assert_eq!(pressure.sample(Some(2 << 30), false), Critical);
        assert_eq!(pressure.sample(Some(2 << 30), false), Critical);
        assert_eq!(pressure.sample(Some(2 << 30), false), Separate);
        assert_eq!(pressure.sample(Some(2 << 30), false), Separate);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn reduced_retention_keeps_a_four_k_zoom_without_cpu_copies_or_uploads() {
        four_k_zoom_survives_pressure(RetentionBudget::Reduced, RetentionBudget::Reduced);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn critical_retention_keeps_the_last_exact_four_k_zoom() {
        four_k_zoom_survives_pressure(RetentionBudget::Separate, RetentionBudget::Critical);
        four_k_zoom_survives_pressure(RetentionBudget::Critical, RetentionBudget::Critical);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn four_k_zoom_survives_pressure(while_parking: RetentionBudget, while_returning: RetentionBudget) {
        let ctx = Context::default();
        let doc = Document::new("4K pressure", Size::new(100.0, 50.0));
        let page = doc.pages[0].id;
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3840.0, 2160.0));
        let a = View { zoom: 1.0, origin: egui::pos2(0.0, 2160.0) };
        let area = a.visible_page_rect(viewport);
        let mut raster = Raster { strict_sharp: true, main_viewport: Some(viewport), ..Default::default() };
        let small = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64.0, 64.0));
        pass(&ctx, &mut raster, &doc, &a, small, 0.0);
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
        assert_eq!(cached.bytes, 3840 * 2160 * 4);
        ctx.tex_manager().write().take_delta().clear();

        let count = raster.render_count();
        let output = test_frame(&ctx, egui::RawInput::default(), |ui| {
            assert!(raster.texture(ui.ctx(), &doc, page, &a, viewport, None, 1,
                false, false, false, false, None, None).is_some());
            let regions = raster.strict_regions(&a, 1.0, viewport);
            assert!(regions_cover(viewport, &regions));
            assert!(ids.iter().all(|id| regions.iter().any(|region| region.0 == *id)));
            assert!(raster.exact_zoom_ready(&a, page, 1, 1.0));
            assert!(!raster.exact_zoom_ready(&a, page, 2, 1.0));
        });
        assert!(output.textures_delta.set.is_empty());
        assert_eq!(raster.render_count(), count);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn compact_zoom_preserves_pan_regions_and_pressure_drops_cpu_first() {
        let ctx = Context::default();
        let doc = Document::new("park", Size::new(100., 50.));
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64., 64.));
        let mut raster = Raster::default();
        pass(&ctx, &mut raster, &doc, &View::default(), screen, 0.);
        let key = raster.key.clone().unwrap();
        let area = raster.page_rect.unwrap();
        let image = ColorImage::filled([64, 64], egui::Color32::WHITE);
        let texture = ctx.load_texture("park", image.clone(), CANVAS_FILTER);
        let mut level = raster.parked_texture(key.clone(), texture, area);
        level.bytes = KEPT_TEXTURE_BYTES * 2 + 1;
        level.pixels = Some(std::sync::Arc::new(image.clone()));
        raster.retention_budget = RetentionBudget::Shared;
        raster.pan_regions.push(level);
        let zoom = Key { zoom: 2. * key.zoom, ..key.clone() };
        raster.trim_retained_textures();
        assert_eq!(raster.pan_regions.len(), 1);
        assert!(raster.pan_regions[0].pixels.is_none());
        assert!(raster.pan_regions[0].stable_gpu_tile);
        raster.pan_regions[0].bytes = 64 * 64 * 4;
        raster.take_picture(&ctx, image, CANVAS_FILTER, zoom, Some(area));
        assert_eq!(raster.pan_regions.len(), 1);
        assert_eq!(raster.pan_regions[0].key.zoom, key.zoom);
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
            None, &cancel, None, PanSchedule { visible: Some(viewport), reserve_direction: egui::vec2(1.0, 0.0) },
            |[x, y], patch| {
                patches.set(patches.get() + 1);
                assert!(x >= 32 && y >= 16);
                assert!(x as usize + patch.resolution()[0] <= 48 && y as usize + patch.resolution()[1] <= 40);
            },
            |bounds, reused, image| {
                assert_eq!(bounds, viewport);
                assert_eq!(reused, Some([48, 16, 56, 40]));
                assert_eq!(image.resolution(), [24, 24]);
                assert!(patches.get() > 0);
                for row in image.pixels().chunks_exact(24) {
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
    fn pending_pan_for_test() -> (
        Raster, Key, std::sync::mpsc::Sender<Option<(JobPicture, f64, bool)>>,
    ) {
        use tracedraw_core::geometry::Rect as R;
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
        let raster = Raster {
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
        (raster, key, tx)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pan_poll_rechecks_the_reserve_after_viewport_delivery() {
        use std::sync::atomic::Ordering;
        let ctx = Context::default();
        for (shift, zooming, reversed, keep) in [
            (0., false, false, true),
            (2., false, false, false),
            (0., true, false, false),
            (0., false, true, false),
        ] {
            let (mut raster, key, tx) = pending_pan_for_test();
            let view = View { zoom: 1., origin: egui::pos2(8. + shift, 44.) };
            let cancel = raster.job.as_ref().unwrap().cancel.clone();
            tx.send(Some((JobPicture::PanViewport {
                image: ColorImage::filled([32, 24], egui::Color32::BLUE).into(),
                bounds: [12, 8, 44, 32], reused: None, ppp: ctx.pixels_per_point(),
            }, 0.25, true))).unwrap();
            assert_eq!(raster.poll_requested_job(&ctx, &key, &view, None, zooming, reversed), keep);
            assert_eq!(cancel.load(Ordering::Relaxed), !keep);
            assert!(raster.texture.is_some(), "a cancelled reserve cannot erase the viewport");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn changed_display_cancels_before_accepting_a_completed_picture() {
        let ctx = Context::default();
        let (mut raster, mut key, tx) = pending_pan_for_test();
        key.proof = true;
        tx.send(Some((JobPicture::Whole(ColorImage::filled([64, 64], egui::Color32::BLUE)), 0.1, true))).unwrap();
        assert!(!raster.poll_requested_job(&ctx, &key, &View::default(), None, false, false));
        assert!(raster.texture.is_none());
        assert!(raster.failed_key.is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn retarget_accepts_only_a_published_matching_viewport() {
        use std::sync::atomic::Ordering;
        let ctx = Context::default();
        for (published, same) in [(false, true), (true, false), (true, true)] {
            let (mut raster, _, tx) = pending_pan_for_test();
            raster.job.as_mut().unwrap().pan_parts = Some(Vec::new());
            if !same {
                raster.requested_picture.as_mut().unwrap().revision += 1;
            }
            if published {
                tx.send(Some((JobPicture::PanViewport {
                    image: ColorImage::filled([32, 24], egui::Color32::BLUE).into(),
                    bounds: [12, 8, 44, 32], reused: None, ppp: ctx.pixels_per_point(),
                }, 0.25, true))).unwrap();
            }
            assert!(raster.poll_job_for_view(&ctx, true));
            let job = raster.job.as_ref().unwrap();
            assert_eq!(job.cancel.load(Ordering::Relaxed), !(published && same));
            assert_eq!(job.pan_viewport_ready.is_some(), published && same);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn narrow_pan_pieces_fit_one_batch_without_starving_the_last_eight() {
        let ctx = Context::default();
        let (mut raster, _, _tx) = pending_pan_for_test();
        let job = raster.job.as_mut().unwrap();
        job.pan_parts = Some(Vec::new());
        let (sender, regular) = std::sync::mpsc::sync_channel(24);
        job.bands = Some(PreviewInbox { regular, cursor: None, expanded_landing: false });
        for x in 0..24 {
            assert!(queue_preview_sized(24, &sender, [x, 0],
                ColorImage::filled([1, 64], egui::Color32::BLUE), false));
        }
        job.take_bands(&ctx);
        assert_eq!(job.arrived.len(), 24);
        assert_eq!(job.uploaded_parts().unwrap().len(), 24);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pan_reserve_completion_preserves_the_already_accepted_viewport() {
        use std::sync::atomic::Ordering;
        use tracedraw_core::geometry::Rect as R;

        let ctx = Context::default();
        let (mut raster, key, tx) = pending_pan_for_test();
        tx.send(Some((JobPicture::PanViewport {
            image: ColorImage::filled([32, 24], egui::Color32::BLUE).into(),
            bounds: [12, 8, 44, 32], reused: None, ppp: ctx.pixels_per_point(),
        }, 0.25, true))).expect("viewport delivery");
        assert!(raster.poll_job(&ctx));
        let accepted = raster.key.as_ref().expect("viewport key");
        assert_eq!(accepted.size, (32, 24));
        assert_eq!(accepted.offset, egui::vec2(12.0, 8.0));
        assert_eq!(raster.page_rect, Some(R::new(-8.0, 20.0, 24.0, 44.0)));
        assert!(raster.pan_pixels.as_ref().is_some_and(|(image, stable)| *stable && image.resolution() == [32, 24]));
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

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn failed_refinement_keeps_the_draft_without_launching_again() {
        static TURNS: Turns = Turns::new();
        let ctx = Context::default();
        let doc = Document::new("draft", Size::new(100.0, 50.0));
        let view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let mut r = Raster {
            turns: Some(&TURNS),
            draft_fills: Some((1, doc.pages[0].id, tracedraw_render::DraftQuality::current(), true)),
            ..Default::default()
        };
        let (texture, _) = pass(&ctx, &mut r, &doc, &view, rect, 0.0);
        let draft = r.key.clone().expect("draft");
        assert!(draft.draft);
        let fine = draft.clone().with_draft(false);
        r.failed_key = Some(fine.clone());
        for step in 1..=6 {
            assert_eq!(pass(&ctx, &mut r, &doc, &view, rect, step as f64).0, texture);
            assert!(r.job.is_none() && r.renders == 1);
        }
        assert!(r.key.as_ref() == Some(&draft));
        // Page turns must request the fine key even before polling.
        r.awaiting_page = true;
        pass(&ctx, &mut r, &doc, &view, rect, 7.0);
        assert!(r.requested_picture.as_ref() == Some(&fine));
        assert!(r.job.is_none() && r.renders == 1);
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

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn only_one_pan_reserve_and_its_release_cannot_free_the_new_viewport() {
        static TURNS: Turns = Turns::new();
        let mut first = TURNS.take(true).unwrap();
        assert!(first.begin_pan_reserve());
        assert!(!first.begin_pan_reserve());
        let mut next = TURNS.take(true).expect("the viewport can start immediately");
        assert!(!next.begin_pan_reserve(), "do not queue another reserve");
        let mut third = TURNS.take(true).unwrap();
        drop(next);
        assert!(TURNS.state().busy);
        assert!(TURNS.state().pan_reserve);
        drop(first);
        assert!(TURNS.state().busy);
        assert!(third.begin_pan_reserve());
        drop(third);
        assert!(!TURNS.state().pan_reserve);
        assert!(TURNS.take(true).is_some());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pan_reserve_yields_to_an_already_waiting_page() {
        static TURNS: Turns = Turns::new();
        let mut previous = TURNS.take(false).unwrap();
        assert!(TURNS.take(true).is_none());
        assert!(!previous.begin_pan_reserve());
        assert!(TURNS.take(false).is_none());
        let current = TURNS.take(true).expect("the current page goes first");
        drop(previous);
        assert!(TURNS.state().busy);
        assert!(!TURNS.state().pan_reserve);
        drop(current);
        assert!(TURNS.take(false).is_some());
    }

    /// Tests running at the same time do not share the program's turns:
    /// a job of another test holding its turn leaves this test's pages
    /// free to start theirs, while the pages of one test (one window)
    /// still take turns.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn contended_render_turn_schedules_a_retry_without_waiting() {
        static TURNS: Turns = Turns::new();
        let held = TURNS.state();
        assert!(matches!(TURNS.take_or_retry(true), Err(Some(wait)) if !wait.is_zero()));
        drop(held);
        let job = TURNS.take(true).expect("free");
        assert!(matches!(TURNS.take_or_retry(true), Err(None)));
        drop(job);
        assert!(matches!(TURNS.take_or_retry(false), Err(Some(wait)) if !wait.is_zero()));
        assert!(TURNS.take(true).is_some());
    }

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
            // ColorImage enforces its own pixel count. Check an incomplete band set.
            let incomplete = ColorImage::filled([4, 3], egui::Color32::WHITE);
            assert!(BandedPicture::new([4, 4], vec![(0, incomplete.clone().into())]).is_none());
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
        // The other page takes the turn first.
        draw(&mut other, 1);
        assert!(other.job.is_some());
        // From the first time the current page waits, no other page may
        // take a turn before it.
        let mut given = None;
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
        assert_eq!(kept.resolution(), whole.resolution());
        let differ = kept.pixels().iter().zip(whole.pixels()).filter(|(a, b)| a != b).count();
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
            kept.pixels().iter().zip(w.pixels()).filter(|(a, b)| a != b).count()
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
        assert_eq!(moved.pixels(), vec![t, t, t, t, px(0), px(1)]);
        let mut moved = img.clone();
        shift_pan_overlap(&mut moved, -2, 0, &pan_edges(3, 2, -2, 0));
        assert_eq!(moved.pixels(), vec![px(2), t, t, px(5), t, t]);
        for dx in -2..=2 {
            for dy in -1..=1 {
                let mut moved = img.clone();
                shift_pan_overlap(&mut moved, dx, dy, &pan_edges(3, 2, dx, dy));
                for (i, &pixel) in moved.pixels().iter().enumerate() {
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

    /// #6865: greys of a picture, which go to black ink alone with Map
    /// gray to CMYK black, are proofed along the greys themselves: taken
    /// between the grid's colours they mixed the grey's black-only proof
    /// with its colour neighbours', and a smooth grey ramp showed bands.
    #[test]
    fn proofed_greys_follow_the_greys() {
        use tracedraw_core::color::engine;
        let was = engine::map_gray_to_black();
        engine::set_map_gray_to_black(true);
        let lut = ProofLut::new();
        let mut worst = 0.0f32;
        for i in 0..=255u8 {
            let v = i as f32 / 255.0;
            let (got, want) = (lut.apply([v, v, v]), tracedraw_core::color::proof_rgb([v, v, v]));
            for (a, b) in got.iter().zip(want) {
                worst = worst.max((a - b).abs());
            }
        }
        engine::set_map_gray_to_black(was);
        assert!(worst < 0.004, "a grey proofed {worst} away from its own proof");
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
        (out.expect("texture"), full.textures_delta)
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

        raster.pan.lead = egui::vec2(-10.0, 0.0);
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
    fn pan_prediction_filters_drift_before_saturation_and_keeps_diagonals() {
        let mut raster = Raster { last_seconds: 0.2, ..Default::default() };
        let mut view = View { zoom: 24., origin: egui::pos2(0., 80.) };
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3408., 1893.));
        raster.pan_render_rect(&view, rect, 64., 128., 0.);
        view.pan(egui::vec2(-120., -8.));
        raster.pan_render_rect(&view, rect, 64., 128., 0.01);
        assert_eq!(raster.pan.lead, egui::vec2(64., 0.));
        view.pan(egui::vec2(120., -80.));
        raster.pan_render_rect(&view, rect, 64., 128., 0.02);
        assert_eq!(raster.pan.lead, egui::vec2(-64., 64.));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn layer_visibility_retains_partial_mosaic_across_two_clicks_and_camera_motion() {
        let ctx = Context::default();
        let doc = Document::new("visibility", Size::new(100., 80.));
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100., 80.));
        let mut view = View { zoom: 1., origin: egui::pos2(0., 80.) };
        let mut raster = Raster { strict_sharp: true, ..Default::default() };
        pass(&ctx, &mut raster, &doc, &view, rect, 0.);
        let mut request = raster.requested_picture.clone().expect("page");
        raster.main_viewport = Some(rect);
        raster.texture = None;
        let area = view.visible_page_rect(rect);
        for x in [0, 40] {
            let (key, area) = pan_viewport_geometry(&request, area, [x, 0, x + 40, 80], 1.).unwrap();
            let pixels = std::sync::Arc::new(ColorImage::filled([40, 80], egui::Color32::BLUE));
            let texture = ctx.load_texture("partial", pixels.clone(), CANVAS_FILTER);
            raster.pan_fragments.push(PanPiece { key, area, texture, pixels });
        }
        let (shown, _) = raster.strict_frame(&view, 1., rect);
        assert_eq!(shown.len(), 2);
        assert!(!regions_cover(rect, &shown));
        assert!(raster.sharp_frame.is_none());
        for step in 0..2 {
            raster.retain_across_history(request.revision, request.revision + 1);
            raster.pan_fragments.clear();
            request.revision += 1;
            raster.requested_picture = Some(request.clone());
            if step == 1 {
                view.pan(egui::vec2(3., 0.));
            }
            let (exact, fallback) = raster.strict_frame(&view, 1., rect);
            assert!(exact.is_empty());
            assert_eq!(fallback.len(), shown.len());
            for (&(id, at), &(old, location)) in fallback.iter().zip(&shown) {
                assert_eq!(id, old);
                assert_eq!(at, location.translate(egui::vec2(3. * step as f32, 0.)));
            }
        }
        // The handoff cannot outlive an unrelated edit.
        request.revision += 1;
        raster.requested_picture = Some(request);
        assert!(raster.strict_frame(&view, 1., rect).1.is_empty());
        assert!(raster.move_frame.is_none());
    }
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn repeated_internal_paste_holds_previous_picture() {
        let ctx = Context::default();
        let mut app = crate::app::App::headless();
        let id = app.new_shape(tracedraw_core::ShapeKind::Rect {
            rect: tracedraw_core::geometry::Rect::new(10., 10., 30., 30.),
            radius: 0., corners: None,
        }).expect("rectangle");
        app.select(vec![id]);
        app.copy();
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
        for _ in 0..3 {
            let revision = app.engine.revision();
            app.paste();
            assert_ne!(revision, app.engine.revision());
            let mut raster = app.raster.borrow_mut();
            let base = raster.texture.as_ref().expect("old picture").id();
            raster.requested_picture.as_mut().unwrap().revision = app.engine.revision();
            let (exact, old) = raster.strict_frame(&view, 1.0, rect);
            assert!(exact.is_empty());
            assert_eq!(old, vec![(base, rect)]);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn layer_deletion_holds_previous_picture() {
        let ctx = Context::default();
        let mut app = crate::app::App::headless();
        crate::ui::objects_docker::new_layer(&mut app);
        let layer = app.picked_layer.expect("layer");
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
        crate::ui::objects_docker::delete_current(&mut app);
        assert!(app.doc().layer(layer).is_err());
        let mut raster = app.raster.borrow_mut();
        let base = raster.texture.as_ref().expect("old picture").id();
        raster.requested_picture.as_mut().expect("request").revision = app.engine.revision();
        let (exact, old) = raster.strict_frame(&view, 1.0, rect);
        assert!(exact.is_empty());
        assert_eq!(old, vec![(base, rect)]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn text_edit_handoff_survives_without_the_single_front_texture() {
        let ctx = Context::default();
        let doc = Document::new("edit", Size::new(100., 50.));
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64., 64.));
        let view = View::default();
        let mut raster = Raster { strict_sharp: true, ..Default::default() };
        let (base, _) = pass(&ctx, &mut raster, &doc, &view, rect, 0.);
        assert!(!raster.strict_frame(&view, 1., rect).0.is_empty());
        let mut next = raster.requested_picture.clone().unwrap();
        next.revision ^= 1 << 59;
        raster.retain_text_viewport(next.page, next.revision);
        raster.requested_picture = Some(next);
        raster.texture = None;
        let (exact, old) = raster.strict_frame(&view, 1., rect);
        assert!(exact.is_empty());
        assert_eq!(old, vec![(base, rect)]);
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
        assert_eq!(sampling.magnification, egui::TextureFilter::Nearest);
        assert_eq!(sampling.minification, egui::TextureFilter::Linear);
        assert!(fallback[0].1.min.distance(egui::pos2(-20.0, -30.0)) < 0.01);
        assert!((fallback[0].1.size() - egui::vec2(200.0, 160.0)).length() < 0.01);
        assert!(view.to_screen(anchored_page_point).distance(anchor) < 0.01);
        // A small pan must not discard the only compatible picture.
        let mut shifted = view;
        shifted.origin.x += 3.0;
        let (ready, projected) = raster.strict_frame(&shifted, 1.0, rect);
        assert!(raster.strict_pan && ready.is_empty());
        assert!(regions_cover(rect, &projected));
        assert_eq!(projected[0].0, before[0].0);
        assert!((projected[0].1.left() - fallback[0].1.left() - 3.0).abs() < 0.01);
        raster.requested_picture.as_mut().unwrap().revision += 1;
        assert!(raster.strict_frame(&shifted, 1.0, rect).1.is_empty());
        raster.requested_picture.as_mut().unwrap().revision -= 1;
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

        // Near 100%, prefer the older 100% image over the most recent 200% one.
        returning.zoom = 1.05;
        key.zoom = returning.zoom;
        raster.requested_picture = Some(key.clone());
        let (_, fallback) = raster.strict_frame(&returning, 1.0, rect);
        assert_eq!(fallback.first().map(|piece| piece.0), Some(wide_id));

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
    fn a_same_scale_pan_keeps_projected_pixels_only_as_fallback() {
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
            for _ in 0..2 {
                let (exact, fallback) = raster.strict_frame(&view, 1.0, rect);
                assert!(exact.is_empty(), "a projected picture must never count as exact");
                assert!(regions_cover(rect, &fallback), "pan must preserve coverage");
                assert!(fallback.iter().all(|(id, _)| *id == raster.texture.as_ref().unwrap().id()));
            }
            view.zoom_at(rect.center(), 2.0);
            raster.requested_picture.as_mut().expect("request").zoom = view.zoom;
            assert!(!raster.strict_frame(&view, 1.0, rect).1.is_empty());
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
        let landing = View { zoom: f32::from_bits(view.zoom.to_bits() + 1), ..view };
        let request = Key { zoom: landing.zoom, ..key.clone() };
        assert_eq!(exact_placement(&key, &request, page, &landing, 1.0),
            exact_placement(&key, &key, page, &view, 1.0));
        assert!(exact_placement(&key, &key, page, &landing, 1.0).is_none());
        let distant = page + tracedraw_core::geometry::Vec2::new(1_000_000.0, 0.0);
        assert!(exact_placement(&key, &request, distant, &landing, 1.0).is_none());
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
            let (b_tex, _) = pass(&ctx, &mut raster, &doc, &b, sheet, time);
            assert_ne!(b_tex, a_tex);
            let renders = raster.render_count();
            let (restored, at) = pass(&ctx, &mut raster, &doc, &a, sheet, time + 0.01);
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
            assert_eq!(patched.pixels(), expected.pixels());
            assert_eq!(patched.pixels()[48 * 128 + 120], egui::Color32::from_rgb(20, 120, 220));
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
        for row in image.pixels().chunks_exact(64) {
            assert!(row[..48].iter().all(|p| *p == egui::Color32::TRANSPARENT));
            assert!(row[48..].iter().all(|p| *p == egui::Color32::RED));
        }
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
        let damage = translation_damage(&old, &new, page, id, transform).unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let patches = move_patches(&new, page, &opts, damage, None, &cancel, None).unwrap();
        assert_eq!(patches.len(), 1, "aligned overlapping damage is one upload");
        let mut patched = pixels;
        apply_move_patches(&mut patched, &patches).expect("move patches");
        let full = to_image(&tracedraw_render::render_page(&new, page, &opts).unwrap(), None);
        assert_eq!(patched.pixels(), full.pixels());
        new.pages[0].layers[0].shapes[0].opacity = 0.5;
        assert!(translation_damage(&old, &new, page, id, transform).is_none());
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
            for (i, color) in patch.pixels().iter().enumerate() {
                let out = (y as usize + i / patch.resolution()[0]) * 64 + x as usize + i % patch.resolution()[0];
                assert_eq!(*color, image.pixels()[out]);
            }
        }
        for y in 0..64 {
            for x in 0..64 {
                let expected = if x >= 12 && y < 56 {
                    egui::Color32::RED
                } else {
                    egui::Color32::TRANSPARENT
                };
                assert_eq!(image.pixels()[y * 64 + x], expected);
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
        // 3.9 is nearest to 4 but shows too little; 2 covers it all.
        let nearest = |items: &[(f32, R)], zoom| {
            nearest_level(items.iter().enumerate().map(|(i, &(z, r))| (i, z, r)), zoom, visible)
        };
        assert_eq!(nearest(&pictures, 4.0), Some(1));
        assert_eq!(nearest(&pictures, 1.2), Some(0));
        assert_eq!(nearest(&pictures[2..], 4.0), None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn covering_pan_picture_beats_coarse_zoom_only_for_the_same_document() {
        use tracedraw_core::geometry::Rect as R;
        let ctx = Context::default();
        let doc = Document::new("cover", Size::new(100., 50.));
        let view = View::default();
        let mut raster = Raster::default();
        let canvas = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(64., 64.));
        pass(&ctx, &mut raster, &doc, &view, canvas, 0.);
        let key = raster.key.clone().unwrap();
        let screen = view.rect_to_screen(R::new(20., 0., 60., 30.));
        raster.page_rect = Some(R::new(0., 0., 40., 30.));
        let cover = R::new(0., 0., 100., 100.);
        let make = || ctx.load_texture("cover", ColorImage::filled([4, 4], egui::Color32::WHITE), CANVAS_FILTER);
        let coarse = raster.parked_texture(Key { zoom: key.zoom * 0.5, ..key.clone() }, make(), cover);
        let pan = raster.parked_texture(key, make(), cover);
        let coarse_id = coarse.texture.id();
        let pan_id = pan.texture.id();
        raster.levels.push(coarse);
        raster.pan_regions.push(pan);
        assert_eq!(raster.shown_meanwhile(&view, screen).unwrap().0, pan_id);
        raster.pan_regions[0].key.revision ^= 1;
        assert_eq!(raster.shown_meanwhile(&view, screen).unwrap().0, coarse_id);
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
        for row in whole.pixels_mut().chunks_exact_mut(80) { row[40..].fill(egui::Color32::BLUE); }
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
        assert!(frame.pixels.as_ref().unwrap().pixels().chunks_exact(80)
            .all(|row| row[..40].iter().all(|p| *p == egui::Color32::BLUE)));
        let away = frame.area + tracedraw_core::geometry::Vec2::new(500.0, 0.0);
        let pan_key = frame.key.clone();
        raster.park_composite_before_replace(&pan_key, Some(away));
        assert!(raster.composite_pan.is_none());
        assert!(raster.ready_exact_pan(&pan_key, &pan, 1.25, viewport).is_some());
        let before = raster.retention_clock;
        let (exact, _) = raster.strict_frame(&a, 1.25, viewport);
        assert!(regions_cover(viewport, &exact));
        assert!(raster.levels.iter().any(|l| l.parked_at > before
            && (l.texture.id() == halves[0] || l.other_textures().any(|(_, _, t)| t.id() == halves[0]))));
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

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn failed_backdrop_does_not_requeue_the_same_view() {
        let ctx = Context::default();
        let doc = Document::new("failure", Size::new(100., 80.));
        let page = doc.pages[0].id;
        let area = tracedraw_core::geometry::Rect::new(0., 0., 100., 80.);
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100., 80.));
        for disconnect in [false, true] {
            let (tx, rx) = std::sync::mpsc::channel();
            if !disconnect { tx.send(None).unwrap(); }
            drop(tx);
            let mut raster = Raster::default();
            raster.rested = Some(-10.);
            raster.backdrop_job = Some(BackJob {
                key: BackKey {
                    revision: 1, page, area: [0, 0, 100000, 80000], size: (100, 80),
                    wireframe: false, simulate_overprints: false, complex_effects: false,
                    proof: false, quality: ViewQuality::current(true, false),
                },
                kind: BackKind::Overview, size: (100, 80), page_rect: area, rx,
                cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            });
            for _ in 0..3 {
                let _ = raster.backdrop(&ctx, &doc, page, area, &View::default(), rect, 1,
                    false, false, false, false);
                assert!(raster.failed_backdrop.is_some());
                assert_eq!(raster.backdrops, 0);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn wide_sheet_spends_the_same_budget_on_visible_paper() {
        use tracedraw_core::geometry::Rect as Area;
        let page = Area::new(0., 0., 210., 297.);
        for drawing in [
            Area::new(0., 0., 398.7, 297.),
            Area::new(-188.7, 0., 210., 297.),
            Area::new(0., -300., 210., 297.),
        ] {
            let (_, old_scale, _, _) = wide_plan(drawing, drawing, 8192).unwrap();
            let (crop, scale, w, h) = wide_plan(drawing, page, 8192).unwrap();
            assert_eq!(crop, page);
            assert!(scale > old_scale * 1.3);
            assert!(64. / scale < 3.92);
            assert!(w.max(h) <= 6144 && w * h <= 16_750_000);
            let (_, _, w, h) = wide_plan(drawing, page, 4096).unwrap();
            assert!(w.max(h) <= 4096 && w * h <= 16_750_000);
        }
        let small_overhang = Area::new(-1., 0., 210., 298.);
        assert_eq!(wide_plan(small_overhang, page, 8192).unwrap().0, small_overhang);
        assert_eq!(wide_plan(page, page, 8192).unwrap().0, page);
        assert!(wide_plan(Area::ZERO, page, 8192).is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn wide_sheet_keeps_the_overview_and_rejects_stale_uploads() {
        use tracedraw_core::geometry::Rect as Area;
        let ctx = Context::default();
        let doc = Document::new("sheet", Size::new(100., 80.));
        let page = doc.pages[0].id;
        let sheet = Area::new(0., 0., 100., 80.);
        let drawing = Area::new(-100., 0., 100., 80.);
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200., 80.));
        let view = View::default();
        let key = BackKey {
            revision: 1, page, area: [-100000, 0, 100000, 80000], size: (200, 80),
            wireframe: false, simulate_overprints: false, complex_effects: false,
            proof: false, quality: ViewQuality::current(true, false),
        };
        let pixels = || ColorImage::filled([2, 2], egui::Color32::BLUE);
        let build = |page_rect| Backdrop {
            texture: ctx.load_texture("test", pixels(), TextureOptions::LINEAR),
            key: key.clone(),
            page_rect,
        };
        let base = build(drawing);
        let base_id = base.texture.id();
        let wide = build(sheet);
        let wide_id = wide.texture.id();
        let mut raster = Raster {
            strict_sharp: true, retention_budget: RetentionBudget::Expanded,
            backgrounds: BackdropLevels {
                overview: Some(base), wide: Some(wide), ..Default::default()
            }, ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Some(pixels())).unwrap();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        raster.backdrop_job = Some(BackJob {
            key: BackKey { proof: true, ..key.clone() },
            kind: BackKind::Wide, size: (2, 2), page_rect: sheet, rx, cancel: cancelled.clone(),
        });
        let _frame = test_frame(&ctx, egui::RawInput {
            max_texture_side: Some(8192), ..Default::default()
        }, |ui| {
            let current = raster.backdrop(ui.ctx(), &doc, page, drawing, &view, rect,
                1, false, false, false, false);
            assert_eq!(current, Some((base_id, view.rect_to_screen(drawing))));
            assert_eq!(raster.backdrop_upgrades(&view).next(), Some((wide_id, view.rect_to_screen(sheet))));
            assert!(cancelled.load(std::sync::atomic::Ordering::Relaxed));
            assert!(raster.backdrop(ui.ctx(), &doc, page, drawing, &view, rect,
                2, false, false, false, false).is_none());
            assert!(raster.backdrop_upgrades(&view).next().is_none());
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn layout_change_keeps_same_sheet_and_does_not_reuse_edited_content() {
        use tracedraw_core::geometry::Rect as Area;
        let ctx = Context::default();
        let doc = Document::new("resize", Size::new(100., 80.));
        let page = doc.pages[0].id;
        let sheet = Area::new(0., 0., 100., 80.);
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800., 640.));
        let view = View::default();
        let key = BackKey {
            revision: 2, page, area: [0, 0, 100000, 80000], size: (400, 320),
            wireframe: false, simulate_overprints: false, complex_effects: false,
            proof: false, quality: ViewQuality::current(true, false),
        };
        let mut raster = Raster { strict_sharp: true, ..Default::default() };
        let build = |size| Backdrop {
            key: BackKey { size, ..key.clone() }, page_rect: sheet,
            texture: ctx.load_texture("sheet", ColorImage::filled([2,2], egui::Color32::BLUE), TextureOptions::LINEAR),
        };
        raster.backgrounds.overview = Some(build(key.size));
        raster.backgrounds.wide = Some(build((600, 480)));
        let id = raster.backdrop_texture().unwrap();
        let _frame = test_frame(&ctx, egui::RawInput {
            max_texture_side: Some(8192), ..Default::default()
        }, |ui| {
            let current = raster.backdrop(ui.ctx(), &doc, page, sheet, &view, rect,
                2, false,false,false,false);
            assert_eq!(current, Some((id, view.rect_to_screen(sheet))));
            assert_eq!(raster.backdrop_upgrades(&view).count(), 1);
            assert!(raster.backdrop(ui.ctx(), &doc, page, sheet, &view, rect,
                3, false,false,false,false).is_none());
            assert!(raster.backdrop(ui.ctx(), &doc, page, sheet, &view, rect,
                2, false,false,false,true).is_none());
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn wide_backdrop_survives_budget_changes_without_a_second_upload() {
        use tracedraw_core::geometry::Rect as Area;
        use RetentionBudget::{Critical, Expanded, Reduced, Separate, Shared};
        let ctx = Context::default();
        let doc = Document::new("sheet", Size::new(100., 80.));
        let page = doc.pages[0].id;
        let sheet = Area::new(0., 0., 100., 80.);
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100., 80.));
        let view = View::default();
        let key = BackKey {
            revision: 1, page, area: [0, 0, 100000, 80000], size: (100, 80),
            wireframe: false, simulate_overprints: false, complex_effects: false,
            proof: false, quality: ViewQuality::current(true, false),
        };
        let pixels = || ColorImage::filled([8, 4], egui::Color32::BLUE);
        let build = || Backdrop {
            texture: ctx.load_texture("test", pixels(), TextureOptions::LINEAR),
            key: key.clone(), page_rect: sheet,
        };
        let mut r = Raster {
            strict_sharp: true, retention_budget: Expanded,
            backgrounds: BackdropLevels {
                overview: Some(build()), wide: None, detail: Some(build()),
            }, ..Default::default()
        };
        let overview = r.backdrop_texture();
        let (tx, rx) = std::sync::mpsc::channel();
        r.backdrop_job = Some(BackJob {
            key: key.clone(), kind: BackKind::Wide, size: (8, 4), page_rect: sheet, rx,
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        r.retention_budget = Shared;
        r.trim_retained_textures();
        assert!(r.backgrounds.detail.is_none());
        assert_eq!(r.shared_backdrop_bytes(), 8 * 4 * 4);
        tx.send(Some(pixels())).unwrap();
        let _frame = test_frame(&ctx, egui::RawInput {
            max_texture_side: Some(8192), ..Default::default()
        }, |ui| {
            let mut saved = None;
            for budget in [Shared, Separate, Shared, Expanded, Shared] {
                r.retention_budget = budget;
                r.trim_retained_textures();
                let current = r.backdrop(ui.ctx(), &doc, page, sheet, &view, rect,
                    1, false, false, false, false);
                assert_eq!(current.map(|x| x.0), overview);
                let id = r.backdrop_upgrades(&view).next().unwrap().0;
                assert_eq!(id, *saved.get_or_insert(id));
                assert_eq!(r.shared_backdrop_bytes(), 8 * 4 * 4);
                assert_eq!(r.backdrops, 0, "reuse the very same wide texture");
            }
        });
        for budget in [Reduced, Critical] {
            r.backgrounds.wide = Some(build());
            r.backgrounds.detail = Some(build());
            r.retention_budget = budget;
            r.trim_retained_textures();
            assert_eq!(r.shared_backdrop_bytes(), 0);
            assert!(r.backdrop_upgrades(&view).next().is_none());
            assert_eq!(r.backdrop_texture(), overview);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn backdrop_policy_obeys_pressure_and_device_limits() {
        use RetentionBudget::{Critical, Expanded, Reduced, Separate, Shared};
        let mut r = Raster::default();
        for (budget, wide, detail) in [(Expanded, true, true), (Shared, true, false),
            (Separate, false, true), (Reduced, false, false), (Critical, false, false)]
        {
            r.retention_budget = budget;
            assert_eq!(r.limit_backdrops(true, 8192), (wide, detail));
            assert_eq!(r.limit_backdrops(true, 2048), (false, detail));
            assert_eq!(r.limit_backdrops(false, 8192), (false, false));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn detail_levels_fit_4k_and_reuse_the_same_step() {
        let mut view = View::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3840., 2160.));
        view.zoom = 64.;
        for side in [2048, 3072, 8192] {
            let (crop, z, w, h) = detail_plan(&view, rect, 1., side, 16.38).unwrap();
            assert!(w.max(h) as usize <= side.min(3072) && w * h <= 5_242_880);
            assert!(view.rect_to_screen(crop).contains_rect(rect));
            if side >= 3072 { assert!(64. / z <= std::f64::consts::SQRT_2); }
        }
        let small = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024., 768.));
        let z = detail_plan(&view, small, 1., 3072, 16.38).unwrap().1;
        view.zoom = 63.;
        assert_eq!(detail_plan(&view, small, 1., 3072, 16.38).unwrap().1, z);
        assert!(detail_plan(&view, small, 1., 3072, 50.).is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn detail_backdrop_never_crosses_proof_or_revision() {
        let ctx = Context::default();
        let doc = Document::new("detail", Size::new(100., 80.));
        let key = BackKey {
            revision: 1, page: doc.pages[0].id, area: [0; 4], size: (2, 2),
            wireframe: false, simulate_overprints: false, complex_effects: false,
            proof: false, quality: ViewQuality::default(),
        };
        let build = || Backdrop {
            texture: ctx.load_texture("test", ColorImage::filled([2, 2], egui::Color32::BLUE), TextureOptions::LINEAR),
            page_rect: tracedraw_core::geometry::Rect::new(0., 0., 2., 2.),
            key: key.clone(),
        };
        let mut raster = Raster::default();
        raster.backgrounds.detail = Some(build());
        let view = View::default();
        assert!(raster.backdrop_upgrades(&view).next().is_none());
        raster.backgrounds.overview = Some(build());
        let detail_id = raster.backgrounds.detail.as_ref().unwrap().texture.id();
        let wide = build();
        let wide_id = wide.texture.id();
        raster.backgrounds.wide = Some(wide);
        let ids = |r: &Raster| r.backdrop_upgrades(&view).map(|(id, _)| id).collect::<Vec<_>>();
        assert_eq!(ids(&raster), [detail_id, wide_id]);
        raster.backgrounds.wide.as_mut().unwrap().key.proof = true;
        assert_eq!(ids(&raster), [detail_id]);
        raster.backgrounds.wide.as_mut().unwrap().key.proof = false;
        raster.backgrounds.overview.as_mut().unwrap().key.revision += 1;
        assert!(raster.backdrop_upgrades(&view).next().is_none());
        raster.backgrounds.overview = Some(build());
        raster.backgrounds.overview.as_mut().unwrap().key.proof = true;
        assert!(raster.backdrop_upgrades(&view).next().is_none());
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
            kind: BackKind::Overview, size: (1, 1),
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
        doc.pages[0].layers[0].shapes = vec![square(7, 10.0, 4.0), square(8, 40.0, 30.0)].into();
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
        let sample = |x: usize, y: usize| patch.pixels()[(y - top) * patch.resolution()[0] + x - left];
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
        doc.pages[0].layers[0].shapes = vec![square(7, 10.0, 4.0), square(8, 40.0, 30.0)].into();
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
        ].into();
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
            let laid = laid_over(&base, &moved, reach, dx, dy, [0, 0, w as usize, h as usize]);
            let whole = draw(&RenderOptions {
                preview: Some(Preview {
                    shapes: ids.iter().copied().collect(),
                    transform: Affine::translate((tx, ty)),
                    scene: None,
                }),
                ..opts.clone()
            });
            let worst = laid
                .pixels()
                .iter()
                .zip(whole.pixels())
                .map(|(a, b)| a.to_array().iter().zip(b.to_array()).map(|(p, q)| (i32::from(*p) - i32::from(q)).abs()).max().unwrap_or(0))
                .max()
                .unwrap_or(0);
            let bad: Vec<(usize, [u8; 4], [u8; 4])> = laid.pixels().iter().zip(whole.pixels()).enumerate().filter(|(_, (a, b))| a.to_array().iter().zip(b.to_array()).any(|(p, q)| (i32::from(*p) - i32::from(q)).abs() > 3)).map(|(i, (a, b))| (i, a.to_array(), b.to_array())).collect();
            // A few edge pixels may cover a hair differently.
            assert!(worst <= 24 && bad.len() <= 20, "({tx}, {ty}): {worst} n={} {:?}", bad.len(), &bad[..bad.len().min(6)]);
            // Only part of the picture, the same pixels.
            let area = [100, 40, 300, 200];
            let part = laid_over(&base, &moved, reach, dx, dy, area);
            for y in 40..200 {
                for x in 100..300 {
                    assert_eq!(part.pixels()[(y - 40) * 200 + x - 100], laid.pixels()[y * w as usize + x]);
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
        doc.pages[0].layers[0].shapes = vec![big].into();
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
        doc.pages[0].layers[0].shapes = vec![big].into();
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
        // The colour at page point (x, y) of every whole picture set.
        let pass = |raster: &mut Raster, doc: &Document, revision: u64| {
            let mut sets = Vec::new();
            let mut full = ctx.run_ui(egui::RawInput::default(), |ui| {
                raster.texture(ui.ctx(), doc, page, &view, rect, None, revision, false, false, false, false, None, None);
            });
            for ds in full.textures_delta.set.values() {
                for d in ds.iter().filter(|d| d.pos.is_none()) {
                    let egui::ImageData::Color(c) = &d.image;
                    sets.push(c.clone());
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
        let picture = sets.first().expect("the picture laid together, set at once");
        let key = raster.key.clone().expect("a picture");
        let colour = |x: f64, y: f64| {
            // The page's origin is at `offset` from the canvas's corner.
            let px = (f64::from(key.offset.x) + x * 4.0) as usize;
            let row = (f64::from(key.offset.y) - y * 4.0) as usize;
            picture.pixels()[row * picture.resolution()[0] + px]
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

        for park in [true, false] {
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
            kind: BackKind::Overview, size: (1, 1),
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

            let strips = Arc::new(AtomicBool::new(false));
            let layers = Arc::new(AtomicBool::new(false));
            let key = raster.job.as_ref().unwrap().key.clone();
            raster.pan_ahead = Some(PanAhead {
                key: key.clone(), origin: (0., 0.), dir: (1, 0), parts: vec![],
                cancel: strips.clone(), rx: Some(mpsc::channel().1), images: None,
            });
            raster.move_layers = Some(Box::new(MoveLayers {
                key, ids: vec![], last_move: None,
                state: MoveLayersState::Drawing { rx: mpsc::channel().1, cancel: layers.clone() },
            }));
            if park {
                raster.cancel_pending();
                assert!(raster.pan_ahead.is_none() && raster.move_layers.is_none());
                assert!(raster.job.is_none() && raster.backdrop_job.is_none());
            } else {
                drop(raster);
            }
            assert!(foreground.load(Ordering::Relaxed));
            assert!(backdrop.load(Ordering::Relaxed));
            assert!(strips.load(Ordering::Relaxed));
            assert!(layers.load(Ordering::Relaxed));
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
        assert_eq!(made.pixels(), to_image(&pm, None).pixels());
        assert_eq!(made.resolution(), [5, 6]);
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

// Keep logical TextureIds stable for the renderer and history. Only the output
// pass translates tile meshes into physical pages shared by the GPU.
#[cfg(not(target_arch = "wasm32"))]
mod pan_atlas {
    use super::*;
    use egui::epaint::{ImageData, ImageDelta};
    use std::{collections::HashMap, sync::Arc};

    const CELL: usize = 258;
    const SIDE: usize = CELL * 2;
    const LIMIT: usize = 32;
    // egui's managed allocator grows upwards from zero. Backend-private
    // pages grow down from the other end, leaving User IDs untouched.
    fn page(slot: usize) -> TextureId { TextureId::Managed(u64::MAX - (slot / 4) as u64) }
    fn pos(slot: usize) -> [usize; 2] { [(slot % 2) * CELL, (slot / 2 % 2) * CELL] }

    struct Tile {
        image: Arc<ColorImage>,
        refs: usize,
        used: u64,
        signature: [u32; 5],
    }

    impl Tile {
        // A long edge occupies its own page and keeps the original UVs.
        // The other three logical cells in such a page are never allocated.
        fn whole_page(&self) -> bool {
            let [w, h] = self.image.resolution();
            w > 256 || h > 256
        }
    }

    #[derive(Default)]
    pub(super) struct Atlas {
        tiles: Vec<Option<Tile>>,
        logical: HashMap<TextureId, usize>,
        clock: u64,
        enabled: bool,
        avoided: usize,
    }

    pub(super) fn configure(ctx: &Context, expanded: bool, large: bool) {
        static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *DISABLED.get_or_init(|| std::env::var_os("TRACEDRAW_NO_PAN_ATLAS").is_some()) { return; }
        if expanded && large && ctx.input(|i| i.max_texture_side >= SIDE) {
            ctx.plugin_or_default::<Atlas>().lock().enabled = true;
        } else if let Some(a) = ctx.plugin_opt::<Atlas>() {
            a.lock().enabled = false;
        }
    }

    fn cell_rows(image: &ColorImage) -> impl Iterator<Item = &[egui::Color32]> {
        let [w, h] = image.resolution();
        (0..h + 2).map(move |dy| {
            let start = dy.saturating_sub(1).min(h - 1) * w;
            &image.pixels()[start..start + w]
        })
    }

    fn write_cell(dst: &mut ColorImage, [x, y]: [usize; 2], image: &ColorImage) {
        let stride = dst.resolution()[0];
        let pixels = dst.pixels_mut();
        for (dy, row) in cell_rows(image).enumerate() {
            let at = (y + dy) * stride + x;
            pixels[at] = row[0];
            pixels[at + 1..at + 1 + row.len()].copy_from_slice(row);
            pixels[at + 1 + row.len()] = row[row.len() - 1];
        }
    }

    fn padded(image: &ColorImage) -> ColorImage {
        let [w, h] = image.resolution();
        let mut pixels = Vec::with_capacity((w + 2) * (h + 2));
        for row in cell_rows(image) {
            pixels.push(row[0]);
            pixels.extend_from_slice(row);
            pixels.push(row[w - 1]);
        }
        ColorImage::new([w + 2, h + 2], pixels)
    }

    fn upload_cell(delta: &mut egui::TexturesDelta, i: usize, image: &ColorImage) {
        // The first update for a new page has not reached GL yet. Populate
        // that allocation directly, including the bilinear sampling border.
        let pending = delta.set.get_mut(&page(i))
            .filter(|updates| updates.len() == 1)
            .and_then(|updates| updates.first_mut())
            .filter(|d| d.is_whole() && d.options == CANVAS_FILTER)
            .and_then(|d| {
                let ImageData::Color(full) = &mut d.image;
                Arc::get_mut(full)
            })
            .filter(|full| full.resolution() == [SIDE, SIDE]);
        if let Some(full) = pending {
            write_cell(full, pos(i), image);
        } else {
            delta.push(page(i), ImageDelta::partial(pos(i), padded(image), CANVAS_FILTER));
        }
    }

    impl Atlas {
        fn release(&mut self, id: TextureId) {
            if let Some(i) = self.logical.remove(&id) {
                if let Some(tile) = self.tiles[i].as_mut() {
                    tile.refs = tile.refs.saturating_sub(1);
                }
            }
        }

        fn bind(&mut self, id: TextureId, image: &Arc<ColorImage>, delta: &mut egui::TexturesDelta) -> bool {
            let [w,h] = image.resolution();
            if w == 0 || h == 0 { return false; }
            let edge = w > 256 || h > 256;
            let data = image.pixels();
            let n = data.len();
            if edge && !(32768..=2 * 1024 * 1024).contains(&n) { return false; }
            let sig = [w as u32,h as u32,u32::from_ne_bytes(data[0].to_array()),u32::from_ne_bytes(data[n/2].to_array()),u32::from_ne_bytes(data[n-1].to_array())];
            let mut victim = None;
            let mut oldest = u64::MAX;
            let mut dedicated = false;
            for (i,cell) in self.tiles.iter_mut().enumerate() {
                if i % 4 == 0 { dedicated = cell.as_ref().is_some_and(Tile::whole_page); }
                if edge != dedicated || (dedicated && i % 4 != 0) { continue; }
                let Some(tile) = cell else { victim = Some(i); oldest = 0; continue };
                // The signature is only a prefilter. Never display a hit
                // until every byte, including alpha, has been verified.
                if tile.signature == sig && (Arc::ptr_eq(image,&tile.image)
                    || bytemuck::cast_slice::<_,u8>(tile.image.pixels()) == bytemuck::cast_slice::<_,u8>(image.pixels())) {
                    self.avoided += n*4;
                    tile.refs += 1;
                    tile.used = self.clock;
                    self.logical.insert(id,i);
                    return true;
                }
                if tile.refs == 0 && tile.used < oldest && (!edge || tile.image.resolution() == [w,h]) {
                    victim = Some(i);
                    oldest = tile.used;
                }
            }
            let i = if let Some(i) = victim { i } else {
                // Charge variable pages against the same budget as tiled
                // pages. Keep half the budget available for square tiles.
                if self.tiles.len() >= LIMIT * 4 || (!self.tiles.is_empty() && n < 256 * 128) {
                    return false;
                }
                let unit = SIDE * SIDE;
                let mut used = 0;
                let mut long = 0;
                for first in self.tiles.iter().step_by(4) {
                    if let Some(tile) = first.as_ref().filter(|t| t.whole_page()) {
                        let pixels = tile.image.pixels().len();
                        used += pixels;
                        long += pixels;
                    } else {
                        used += unit;
                    }
                }
                if used + (if edge { n } else { unit }) > LIMIT * unit
                    || (edge && long + n > LIMIT * unit / 2)
                {
                    return false;
                }
                let i = self.tiles.len();
                self.tiles.resize_with(i+4,|| None);
                if !edge {
                    delta.push(page(i),ImageDelta::full(ColorImage::filled([SIDE,SIDE], egui::Color32::TRANSPARENT), CANVAS_FILTER));
                }
                i
            };
            if edge {
                let upload = if victim.is_some() {
                    ImageDelta::partial([0, 0], image.clone(), CANVAS_FILTER)
                } else {
                    ImageDelta::full(image.clone(), CANVAS_FILTER)
                };
                delta.push(page(i), upload);
            } else {
                upload_cell(delta, i, image);
            }
            self.tiles[i] = Some(Tile { image: image.clone(), refs: 1, used: self.clock, signature: sig });
            self.logical.insert(id,i);
            true
        }

        fn map(&self, shape: &mut egui::Shape) {
            match shape {
                egui::Shape::Vec(v) => for s in v { self.map(s); },
                egui::Shape::Mesh(m) => {
                    let Some(&i) = self.logical.get(&m.texture_id) else { return };
                    let Some(tile) = &self.tiles[i] else { return };
                    let [x,y] = pos(i);
                    let [w,h] = tile.image.resolution();
                    let m = Arc::make_mut(m);
                    m.texture_id = page(i);
                    if tile.whole_page() { return; }
                    for v in &mut m.vertices {
                        v.uv.x = ((x+1) as f32 + v.uv.x*w as f32) / SIDE as f32;
                        v.uv.y = ((y+1) as f32 + v.uv.y*h as f32) / SIDE as f32;
                    }
                }
                _ => {}
            }
        }
    }

    impl egui::Plugin for Atlas {
        fn debug_name(&self) -> &'static str { "TraceDraw pan atlas" }

        fn output_hook(&mut self, ctx: &Context, out: &mut egui::FullOutput) {
            self.clock = self.clock.saturating_add(1);
            let delta = &mut out.textures_delta;
            let manager = ctx.tex_manager();
            let candidates: Vec<_> = {
                let meta = manager.read();
                delta.set.keys().copied().filter(|&id| self.logical.contains_key(&id)
                    || (self.enabled && meta.meta(id).is_some_and(|m| matches!(m.name.as_str(), "pan tile" | "pan edge")))).collect()
            };
            self.avoided = 0;
            let mut bound = 0;
            for id in candidates {
                let Some(updates) = delta.set.remove(&id) else { continue };
                // A handle later reused for mutable output leaves the atlas.
                // Restore its complete base before replaying partial updates.
                if let Some(&i) = self.logical.get(&id) {
                    if let Some(first) = updates.first().filter(|d| d.pos.is_some()) {
                        if let Some(tile) = &self.tiles[i] {
                            delta.push(id, ImageDelta::full(tile.image.clone(), first.options));
                        }
                    }
                    self.release(id);
                }
                if self.enabled && updates.len() == 1 && updates[0].is_whole() && updates[0].options == CANVAS_FILTER {
                    let ImageData::Color(image) = &updates[0].image;

                    if self.bind(id,image,delta) {
                        bound += 1;

                        continue;
                    }
                }
                for d in updates { delta.push(id,d); }
            }
            if !self.logical.is_empty() {
                for s in &mut out.shapes { self.map(&mut s.shape); }
                // Free only after remapping the final draw of each handle.
                delta.free.retain(|id| {
                    if self.logical.contains_key(id) { self.release(*id); false } else { true }
                });
            }
            if !self.enabled || self.clock.is_multiple_of(60) {
                while !self.tiles.is_empty() && self.tiles.iter().rev().take(4).all(|t|
                    t.as_ref().is_none_or(|t| t.refs == 0 && (!self.enabled || self.clock.saturating_sub(t.used)>120))) {
                    self.tiles.truncate(self.tiles.len()-4);
                    delta.free(page(self.tiles.len()));
                }
            }
            if bound > 0 && edge_trace_enabled() {
                let saved = self.avoided;
                log::info!(target:"tracedraw::edge_trace","atlas bound={bound} avoided={saved} pages={}",self.tiles.len()/4);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use egui::Plugin;
        #[test]
        fn atlas_reuses_identical_pixels_and_detaches_partial_edits() {
            let ctx = Context::default();
            let mut a = Atlas { enabled: true, ..Default::default() };
            let src = ColorImage::filled([16,10], egui::Color32::RED);
            let first = ctx.load_texture("pan tile",src.clone(),CANVAS_FILTER);
            let second = ctx.load_texture("pan edge",src.clone(),CANVAS_FILTER);
            let mut out = egui::FullOutput::default();
            out.textures_delta = ctx.tex_manager().write().take_delta();
            a.output_hook(&ctx,&mut out);
            assert_eq!(a.logical.len(),2);
            assert_eq!(a.avoided,640);
            assert_eq!(out.textures_delta.set[&page(0)].len(),1);
            let mut mesh = egui::Mesh::with_texture(first.id());
            mesh.add_rect_with_uv(Rect::EVERYTHING,Rect::from_min_max(egui::pos2(0.,0.),egui::pos2(1.,1.)),egui::Color32::WHITE);
            let mut shape = egui::Shape::Mesh(Arc::new(mesh));
            a.map(&mut shape);
            let egui::Shape::Mesh(mesh) = shape else { panic!() };
            assert_eq!(mesh.texture_id,page(0));
            assert!(mesh.vertices.iter().all(|v| v.uv.x>=1./SIDE as f32 && v.uv.x<=17./SIDE as f32));
            out.textures_delta.clear();
            out.textures_delta.push(first.id(),ImageDelta::partial([0,0],ColorImage::filled([1,1],egui::Color32::BLUE),CANVAS_FILTER));
            out.textures_delta.free(second.id());
            a.output_hook(&ctx,&mut out);
            assert_eq!(out.textures_delta.set[&first.id()].len(),2);
            assert!(a.logical.is_empty());
            assert!(!out.textures_delta.free.contains(&second.id()));
            a.enabled=false;
            a.output_hook(&ctx,&mut out);
            assert!(out.textures_delta.free.contains(&page(0)));
            out.textures_delta.clear();
        }
        #[test]
        fn a_long_edge_shares_the_atlas_budget_and_reuses_only_free_pages() {
            let mut atlas = Atlas::default();
            let mut delta = egui::TexturesDelta::default();
            let edge = |color| Arc::new(ColorImage::filled([3407, 292], color));
            let a = TextureId::Managed(100);
            let b = TextureId::Managed(101);
            let c = TextureId::Managed(102);
            let d = TextureId::Managed(103);
            let red = edge(egui::Color32::RED);
            assert!(atlas.bind(a, &red, &mut delta));
            assert!(atlas.bind(b, &red, &mut delta));
            assert_eq!(atlas.logical[&a], atlas.logical[&b]);
            let first = atlas.logical[&a];
            atlas.release(a);
            assert!(atlas.bind(c, &edge(egui::Color32::BLUE), &mut delta));
            assert_ne!(atlas.logical[&c], first);
            let square = Arc::new(ColorImage::filled([256, 256], egui::Color32::BLACK));
            assert!(atlas.bind(TextureId::Managed(104), &square, &mut delta));
            assert_ne!(page(atlas.logical[&TextureId::Managed(104)]), page(first));
            atlas.release(b);
            delta.clear();
            assert!(atlas.bind(d, &edge(egui::Color32::WHITE), &mut delta));
            assert_eq!(atlas.logical[&d], first);
            assert_eq!(delta.set[&page(first)][0].pos, Some([0,0]));
            let mut mesh = egui::epaint::Mesh::with_texture(d);
            mesh.add_rect_with_uv(Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(10.,10.)),
                Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.,1.)), egui::Color32::WHITE);
            let mut shape = egui::Shape::mesh(mesh);
            atlas.map(&mut shape);
            let egui::Shape::Mesh(mapped) = shape else { panic!() };
            assert_eq!(mapped.texture_id, page(first));
            assert!(mapped.vertices.iter().any(|v| v.uv == egui::pos2(1.,1.)));
            delta.clear();
        }

        #[test]
        fn new_page_contains_all_four_cells_then_uses_partial_updates() {
            let mut atlas = Atlas::default();
            let mut delta = egui::TexturesDelta::default();
            for i in 0u8..4 {
                let image = Arc::new(ColorImage::filled([256, 256], egui::Color32::from_rgb(i + 1, 10, 25)));
                assert!(atlas.bind(TextureId::Managed(u64::from(i)), &image, &mut delta));
            }
            let updates = &delta.set[&page(0)];
            assert_eq!(updates.len(), 1);
            assert!(updates[0].is_whole());
            let ImageData::Color(full) = &updates[0].image;
            for (&id, &cell) in &atlas.logical {
                let TextureId::Managed(id) = id else { panic!() };
                let [x, y] = pos(cell);
                let c = egui::Color32::from_rgb(id as u8 + 1, 10, 25);
                assert_eq!(full.pixels()[y * SIDE + x], c);
                assert_eq!(full.pixels()[(y + CELL - 1) * SIDE + x + CELL - 1], c);
            }
            delta.clear();
            let thin = Arc::new(ColorImage::filled([8, 256], egui::Color32::RED));
            let id = TextureId::Managed(10);
            assert!(!atlas.bind(id, &thin, &mut delta));
            assert!(delta.set.is_empty());
            atlas.release(TextureId::Managed(0));
            assert!(atlas.bind(id, &thin, &mut delta));
            let updates = &delta.set[&page(0)];
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0].pos, Some(pos(atlas.logical[&id])));
            assert_eq!(updates[0].image.resolution(), [10, 258]);
            delta.clear();
        }

        #[test]
        fn a_shared_page_is_never_mutated_through_an_existing_alias() {
            let mut delta = egui::TexturesDelta::default();
            let borrowed = Arc::new(ColorImage::filled([SIDE, SIDE], egui::Color32::BLUE));
            delta.push(page(0), ImageDelta::full(borrowed.clone(), CANVAS_FILTER));
            upload_cell(&mut delta, 0, &ColorImage::filled([5, 5], egui::Color32::WHITE));
            assert_eq!(delta.set[&page(0)].len(), 2);
            assert_eq!(borrowed.pixels()[0], egui::Color32::BLUE);
            delta.clear();
        }

        #[test]
        fn atlas_rejects_sample_collision_and_replicates_edges() {
            let mut a = Atlas::default();
            let mut delta = egui::TexturesDelta::default();
            let mut img = ColorImage::filled([3,2],egui::Color32::RED);
            assert!(a.bind(TextureId::Managed(4),&Arc::new(img.clone()),&mut delta));
            img.pixels_mut()[2] = egui::Color32::BLUE;
            assert!(a.bind(TextureId::Managed(5),&Arc::new(img.clone()),&mut delta));
            assert_eq!(a.avoided,0);
            assert_eq!(padded(&img).pixels()[4],egui::Color32::BLUE);
            assert_eq!(padded(&img).pixels()[9],egui::Color32::BLUE);
            delta.clear();
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn cached_pan_cannot_schedule_detail_until_camera_stops() {
    let mut raster = Raster { rested: Some(0.), ..Default::default() };
    let mut view = View::default();
    let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3408., 1893.));
    for i in 0..60 {
        view.pan(egui::vec2(-179.,206.));
        assert!(!raster.detail_stationary(&view, rect, 1.0 + i as f64 / 60.));
    }
    assert!(!raster.detail_stationary(&view, rect, 2.1));
    assert!(raster.detail_stationary(&view, rect, 2.5));
    view.zoom *= 2.;
    assert!(!raster.detail_stationary(&view, rect, 2.6));
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn prediction_shrinks_without_losing_the_screen_or_the_direction() {
    for ppp in [1.0, 1.25, 1.5] {
        let view = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3840., 2160.) / ppp);
        let d = egui::vec2(-180., 306.) / ppp;
        let projected = Raster::bounded_pan_target(view, d, ppp).unwrap();
        assert!(projected.contains_rect(view));
        assert!(projected.area() * ppp * ppp < (PAN_PATCH_PIXELS - 16384) as f32);
        let x = (projected.min.x - view.min.x) / d.x;
        let y = (projected.max.y - view.max.y) / d.y;
        assert!(x > 0. && x < 1. && (x - y).abs() < 0.001);
        let smaller = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3407., 1893.) / ppp);
        assert_eq!(Raster::bounded_pan_target(smaller, d, ppp), Some(smaller.union(smaller.translate(d))));
        assert!(Raster::bounded_pan_target(view, d, 0.).is_none());
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn physical_diagonal_prediction_matches_at_three_ui_scales() {
    for ppp in [1.0, 1.25, 1.5] {
        let mut r = Raster::default();
        r.retention_budget = RetentionBudget::Expanded;
        let mut view = View::default();
        view.zoom = 64. / ppp;
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3840., 2160.) / ppp);
        assert!(Raster::large_close_view(view.zoom, rect, ppp));
        assert!(!Raster::large_close_view(24. / ppp, rect, ppp));
        for i in 0..3 {
            view.pan(egui::vec2(-120., 132.) / ppp);
            let backing = r.pan_render_rect_at_scale(&view, rect, 64. / ppp, 320. / ppp,
                i as f64 * 0.02, ppp);
            assert!(backing.contains_rect(rect.translate(r.pan.prediction)));
        }
        assert!((r.pan.prediction * ppp - egui::vec2(240., -264.)).length() < 0.1);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn diagonal_prediction_stays_inside_the_reserved_surface() {
    let mut r = Raster::default();
    r.retention_budget = RetentionBudget::Expanded;
    let mut view = View::default();
    view.zoom = 64.;
    let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3408., 1893.));
    for i in 0..3 {
        view.pan(egui::vec2(-179., 206.));
        let backing = r.pan_render_rect(&view, viewport, 64., 256., i as f64 * 0.02);
        assert!(backing.contains_rect(viewport.translate(r.pan.prediction)));
    }
    assert!(r.pan.prediction.x > 179. && r.pan.prediction.y < -206.);
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn pan_prediction_requires_stable_motion_and_resets_on_turn_pause_and_zoom() {
    let mut r = Raster::default();
    let mut view = View::default();
    let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3408., 1893.));
    let mut step = |d: egui::Vec2, t, zoom| {
        view.zoom = zoom;
        view.pan(d);
        let backing = r.pan_render_rect(&view, viewport, 64., 256., t);
        assert!(backing.contains_rect(viewport.translate(r.pan.prediction)));
        r.pan.prediction
    };
    let zero = egui::Vec2::ZERO;
    let d = egui::vec2(-179.,206.);
    assert_eq!(step(zero,0.,64.),zero);
    assert_eq!(step(d,0.02,64.),zero);
    assert_eq!(step(d,0.04,64.),-d);
    assert_eq!(step(-d,0.06,64.),zero);
    assert_eq!(step(-d,0.08,64.),d);
    assert_eq!(step(-d,0.4,64.),zero);
    assert_eq!(step(-d,0.42,24.),zero);
    assert_eq!(step(zero,0.44,24.),zero);
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn disjoint_jump_and_diagonal_reserve_share_a_bounded_schedule() {
    use egui::{pos2, vec2};
    for budget in [RetentionBudget::Expanded, RetentionBudget::Shared] {
        for dir in [vec2(1., 1.), vec2(-1., 1.), vec2(1., -1.), vec2(-1., -1.)] {
            for ppp in [1., 1.5, 2.] {
                let mut r = Raster { retention_budget: budget, ..Default::default() };
                let screen = Rect::from_min_size(pos2(0., 0.), vec2(3406.5, 1893.) / ppp);
                let mut view = View { zoom: 64. / ppp, origin: pos2(0., 0.) };
                let advance = |r: &mut Raster, view: &mut View, delta: egui::Vec2, t: f64| {
                    view.pan(-delta / ppp);
                    r.pan_render_rect_at_scale(view, screen, 64. / ppp, 640. / ppp, t, ppp)
                };
                advance(&mut r, &mut view, egui::Vec2::ZERO, 0.);
                let jumped = advance(&mut r, &mut view, vec2(0., 17115.), 0.016);
                assert_eq!(jumped, screen.expand(64. / ppp));
                assert_eq!(r.pan.prediction, egui::Vec2::ZERO);
                let step = vec2(179.17 * dir.x, 305.625 * dir.y);
                advance(&mut r, &mut view, step, 0.032);
                let backing = advance(&mut r, &mut view, step, 0.048);
                let forecast = r.pan.prediction;
                assert!(forecast.y.abs() * ppp > 320.);
                assert!(backing.expand(0.01).contains_rect(screen.translate(forecast)));
                let target = Raster::bounded_pan_target(screen, forecast, ppp).unwrap();
                assert!(target.area() * ppp * ppp < PAN_PATCH_PIXELS as f32);
                assert!(target.contains_rect(screen.translate(step / ppp)));
                advance(&mut r, &mut view, -step, 0.064);
                assert_eq!(r.pan.prediction, egui::Vec2::ZERO);
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn cold_4k_queue_obeys_existing_byte_limit() {
    let bounds = Some([0, 0, 3407, 1893]);
    let slots = landing_slots(bounds, RetentionBudget::Expanded, true);
    assert!(slots > preview_slots(bounds, RetentionBudget::Expanded));
    assert!(slots * 256 * 256 <= PREVIEW_MAX_PIXELS * PREVIEW_QUEUE_SLOTS);
    for budget in [RetentionBudget::Separate, RetentionBudget::Reduced, RetentionBudget::Critical] {
        assert_eq!(landing_slots(bounds, budget, true), preview_slots(bounds, budget));
    }
}

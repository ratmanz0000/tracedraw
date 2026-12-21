//! Broad phase for an immutable display list. Candidates are unique and in paint order.
//! Fine clipping and the final AABB check stay in the caller.
use super::Cmd;
use crate::kurbo::{BezPath, PathEl, Point, Rect};
use std::collections::HashMap;
use std::sync::Arc;

type Word = (usize, u64);
struct Grid {
    side: usize,
    cells: Vec<Vec<Word>>,
}
impl Grid {
    fn new(side: usize) -> Self {
        Self {
            side,
            cells: vec![Vec::new(); side * side],
        }
    }
    fn span(&self, bounds: Rect, r: Rect) -> [usize; 4] {
        let f = |a: f64, lo: f64, extent: f64| {
            (((a - lo) / extent * self.side as f64).floor() as usize).min(self.side - 1)
        };
        [
            f(r.x0, bounds.x0, bounds.width()),
            f(r.y0, bounds.y0, bounds.height()),
            f(r.x1, bounds.x0, bounds.width()),
            f(r.y1, bounds.y0, bounds.height()),
        ]
    }
    fn insert(&mut self, bounds: Rect, rect: Rect, id: usize, max_cells: usize) -> bool {
        let [x, y, u, v] = self.span(bounds, rect);
        if (u - x + 1) * (v - y + 1) > max_cells {
            return false;
        }
        let word = id / 64;
        let bit = 1u64 << (id % 64);
        for j in y..=v {
            for i in x..=u {
                let cell = &mut self.cells[j * self.side + i];
                if let Some(last) = cell.last_mut().filter(|p| p.0 == word) {
                    last.1 |= bit;
                } else {
                    cell.push((word, bit));
                }
            }
        }
        true
    }
}
fn end(el: PathEl) -> Option<Point> {
    match el {
        PathEl::MoveTo(p) | PathEl::LineTo(p) | PathEl::QuadTo(_, p) | PathEl::CurveTo(_, _, p) => {
            Some(p)
        }
        PathEl::ClosePath => None,
    }
}
fn overlaps(a: Rect, b: Rect) -> bool {
    a.x0 <= b.x1 && a.y0 <= b.y1 && a.x1 >= b.x0 && a.y1 >= b.y0
}
const BLOCK: usize = 32;
#[derive(Default)]
struct RoadLevels {
    round: std::sync::OnceLock<[Option<BezPath>; 3]>,
    thin: [std::sync::OnceLock<Option<BezPath>>; 3],
}

// Require every control edge to advance inside the same narrow cone.
// A subpixel road then has no long miter spikes. Keep both end tangents.
fn thin_level(path: &BezPath, limit: f64) -> Option<BezPath> {
    let (first, rest) = path.elements().split_first()?;
    let PathEl::MoveTo(mut p) = *first else {
        return None;
    };
    let axis = end(*rest.last()?)? - p;
    let mut edge = |q: Point| {
        let v = q - p;
        p = q;
        let forward = v.dot(axis);
        forward > 0. && v.cross(axis).abs() <= forward * 0.35
    };
    for &el in rest {
        if !match el {
            PathEl::LineTo(q) => edge(q),
            PathEl::CurveTo(a, b, q) => edge(a) && edge(b) && edge(q),
            _ => false,
        } {
            return None;
        }
    }
    fn reduce(out: &mut BezPath, start: Point, els: &[PathEl], eps: f64) -> Option<()> {
        let b = end(*els.last()?)?;
        if crate::lod::error2(start, b, els, eps) <= eps * eps {
            out.line_to(b);
        } else if els.len() == 1 {
            out.push(*els.first()?);
        } else {
            let (l, r) = els.split_at(els.len() / 2);
            reduce(out, start, l, eps)?;
            reduce(out, end(*l.last()?)?, r, eps)?;
        }
        (out.elements().len() <= 510).then_some(())
    }
    let (head, tail) = rest.split_first()?;
    let (last, middle) = tail.split_last()?;
    let mut out = BezPath::new();
    out.push(*first);
    out.push(*head);
    reduce(&mut out, end(*head)?, middle, 0.0625 / limit)?;
    out.push(*last);
    (out.elements().len() * 2 <= path.elements().len()).then_some(out)
}

struct Blocks {
    pointer: usize,
    rects: Vec<Rect>,
}
impl Blocks {
    fn new(path: &BezPath) -> Option<Self> {
        let (&PathEl::MoveTo(mut p), rest) = path.elements().split_first()? else {
            return None;
        };
        let mut rects = Vec::with_capacity(rest.len().div_ceil(BLOCK));
        for chunk in rest.chunks(BLOCK) {
            let mut b = Rect::from_points(p, p);
            for &el in chunk {
                match el {
                    PathEl::LineTo(_) => {}
                    PathEl::QuadTo(q, _) => b = b.union_pt(q),
                    PathEl::CurveTo(q, r, _) => b = b.union_pt(q).union_pt(r),
                    _ => return None,
                }
                p = end(el)?;
                b = b.union_pt(p);
            }
            rects.push(b);
        }
        Some(Self {
            pointer: path.elements().as_ptr() as usize,
            rects,
        })
    }
}
enum Source<'a> {
    Borrowed(&'a [Cmd]),
    Shared(Arc<[Cmd]>),
}
impl Source<'_> {
    fn commands(&self) -> &[Cmd] {
        match self {
            Self::Borrowed(v) => v,
            Self::Shared(v) => v,
        }
    }
}
pub struct Index<'a> {
    source: Source<'a>,
    bounds: Rect,
    grids: [Grid; 2],
    words: usize,
    blocks: HashMap<usize, Blocks>,
    roads: HashMap<usize, RoadLevels>,
}
impl Index<'static> {
    /// Retain the immutable display list, including its original path allocations.
    pub fn from_shared(cmds: Arc<[Cmd]>) -> Self {
        Self::build(Source::Shared(cmds))
    }
}
impl<'a> Index<'a> {
    pub fn new(cmds: &'a [Cmd]) -> Self {
        Self::build(Source::Borrowed(cmds))
    }
    /// Paths indexed by the ids returned from queries, in paint order.
    pub fn commands(&self) -> &[Cmd] {
        self.source.commands()
    }
    fn build(source: Source<'a>) -> Self {
        let cmds = source.commands();
        let padded = |c: &Cmd| c.bbox.inflate(2. * c.stroke, 2. * c.stroke);
        let bounds = cmds
            .iter()
            .map(padded)
            .reduce(|a, b| a.union(b))
            .unwrap_or(Rect::ZERO)
            .inflate(1., 1.);
        let mut grids = [Grid::new(64), Grid::new(8)];
        let mut blocks = HashMap::new();
        // Assign slots in paint order, never by the order of parallel tile draws.
        let mut budget = 524_288usize;
        let mut roads = HashMap::new();
        for (id, c) in cmds.iter().enumerate() {
            let b = padded(c);
            if !grids[0].insert(bounds, b, id, 16) {
                // The coarse grid accepts every span, still packing 64 ids per word.
                grids[1].insert(bounds, b, id, usize::MAX);
            }
            let n = c.path.elements().len();
            if c.stroke > 0. && n >= 1000 {
                if let Some(b) = Blocks::new(&c.path) {
                    blocks.insert(id, b);
                    if n <= budget && n <= 8192 {
                        budget -= n;
                        roads.insert(id, RoadLevels::default());
                    }
                }
            }
        }
        Self {
            roads,
            bounds,
            grids,
            words: cmds.len().div_ceil(64),
            blocks,
            source,
        }
    }
    /// Query the local camera and dimensions supplied to a render callback.
    /// Includes a two-pixel antialias guard. Set y_up for inverted world Y.
    /// Keep the final per-command bounds check and paint in returned order.
    pub fn query_tile(
        &self,
        camera: super::Camera,
        width: u16,
        height: u16,
        y_up: bool,
    ) -> Vec<usize> {
        if !camera.valid() || width == 0 || height == 0 {
            return Vec::new();
        }
        let super::Camera { x, y, zoom } = camera;
        let top = (-y - 2.) / zoom;
        let bottom = (f64::from(height) - y + 2.) / zoom;
        let (lo, hi) = if y_up { (-bottom, -top) } else { (top, bottom) };
        let view = Rect::new((-x - 2.) / zoom, lo, (f64::from(width) - x + 2.) / zoom, hi);
        if !view.is_finite() {
            return (0..self.commands().len()).collect();
        }
        self.query(view)
    }
    /// Caller supplies at least the antialias guard in world units. Stroke padding is indexed.
    pub fn query(&self, view: Rect) -> Vec<usize> {
        self.query_from(view, 0).collect()
    }
    /// Stream candidates in painter order, excluding a prefix already
    /// handled by another layer. No second array of command ids is needed.
    pub fn query_from(&self, view: Rect, first: usize) -> impl Iterator<Item = usize> + use<> {
        let start = first / 64;
        let mut mask = Vec::new();
        if first < self.commands().len()
            && view.is_finite()
            && view.x0 <= view.x1
            && view.y0 <= view.y1
            && overlaps(self.bounds, view)
        {
            mask.resize(self.words.saturating_sub(start), 0u64);
            for grid in &self.grids {
                let [x, y, u, v] = grid.span(self.bounds, view);
                for j in y..=v {
                    for cell in &grid.cells[j * grid.side + x..=j * grid.side + u] {
                        // Words follow paint order. Skip the immutable prefix once per cell.
                        let skip = if start == 0 {
                            0
                        } else {
                            cell.partition_point(|&(word, _)| word < start)
                        };
                        for &(word, bits) in cell.iter().skip(skip) {
                            mask[word - start] |= bits;
                        }
                    }
                }
            }
            if let Some(word) = mask.first_mut() {
                *word &= u64::MAX << (first % 64);
            }
        }
        mask.into_iter().enumerate().flat_map(move |(i, mut bits)| {
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let id = (i + start) * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(id)
            })
        })
    }
    /// Solid, centered, flat-capped miter strokes no wider than one pixel.
    pub fn thin_road_path(&self, id: usize, zoom: f64) -> Option<&BezPath> {
        let cmd = self.commands().get(id)?;
        let source = cmd.path();
        let limits = [0.5, 1., 2.];
        let Some(level) = limits
            .iter()
            .position(|&z| zoom > 0. && zoom <= z && cmd.stroke * zoom <= 1.)
        else {
            return Some(source);
        };
        let Some(slot) = self.roads.get(&id) else {
            return Some(source);
        };
        Some(
            slot.thin[level]
                .get_or_init(|| thin_level(source, limits[level]))
                .as_ref()
                .unwrap_or(source),
        )
    }

    /// Shared page-space geometry for solid round open strokes only.
    /// Choose a single level for every tile of a frame. Dense paths keep
    /// their original block index rather than scanning a long substitute.
    pub fn road_path(&self, id: usize, zoom: f64) -> Option<&BezPath> {
        let source = self.commands().get(id)?.path();
        let limits = [0.5, 1., 2.];
        let Some(level) = limits.iter().position(|&z| zoom > 0. && zoom <= z) else {
            return Some(source);
        };
        let Some(slot) = self.roads.get(&id) else {
            return Some(source);
        };
        let paths = slot.round.get_or_init(|| {
            let lod = crate::Lod::roads(source);
            limits.map(|z| {
                let path = lod.path(z);
                (path.elements().len() <= 512
                    && path.elements().len() * 2 <= source.elements().len())
                .then(|| path.clone())
            })
        });
        Some(paths.get(level).and_then(Option::as_ref).unwrap_or(source))
    }
    /// Retain complete blocks at the edges plus four adjacent segments for joins.
    /// Pointer identity only selects a matching immutable source, never dereferenced.
    pub fn clip(&self, id: usize, path: &BezPath, view: Rect) -> Option<BezPath> {
        let els = path.elements();
        let Some(blocks) = self
            .blocks
            .get(&id)
            .filter(|b| b.pointer == els.as_ptr() as usize)
        else {
            return super::clip::clip(path, view);
        };
        let Some(first) = blocks.rects.iter().position(|&r| overlaps(r, view)) else {
            return Some(BezPath::new());
        };
        let last = blocks.rects.iter().rposition(|&r| overlaps(r, view))?;
        let lo = (BLOCK * first).saturating_sub(4);
        let hi = (BLOCK * (last + 1) + 4).min(els.len() - 1);
        if lo == 0 && hi + 1 == els.len() {
            return None;
        }
        let mut out = Vec::with_capacity(hi - lo + 1);
        out.push(PathEl::MoveTo(end(els[lo])?));
        out.extend_from_slice(&els[lo + 1..=hi]);
        Some(BezPath::from_vec(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn thin_levels_keep_tangents_and_reject_sharp_turns() {
        let mut road = BezPath::new();
        road.move_to((0., 0.));
        for i in 1..1500 {
            road.line_to((i as f64, 0.));
        }
        let low = thin_level(&road, 1.).unwrap();
        assert_eq!(low.elements().len(), 4);
        assert_eq!(low.elements()[1], road.elements()[1]);
        assert_eq!(low.elements().last(), road.elements().last());
        road.line_to((1499., 12.));
        assert!(thin_level(&road, 1.).is_none());
    }
    #[test]
    fn road_levels_share_geometry_and_keep_fine_and_closed_paths() {
        let mut road = BezPath::new();
        road.move_to((0., 0.));
        for i in 1..1500 {
            road.line_to((i as f64, 0.));
        }
        let mut ring = road.clone();
        ring.close_path();
        let cmds = [Cmd::new(road, 1.).unwrap(), Cmd::new(ring, 1.).unwrap()];
        let index = Index::new(&cmds);
        let low = index.road_path(0, 0.7).unwrap();
        assert_eq!(low.elements().len(), 2);
        assert!(std::ptr::eq(low, index.road_path(0, 1.).unwrap()));
        assert!(std::ptr::eq(
            cmds[0].path(),
            index.road_path(0, 3.).unwrap()
        ));
        assert!(std::ptr::eq(
            cmds[1].path(),
            index.road_path(1, 1.).unwrap()
        ));
        assert!(index.road_path(2, 1.).is_none());
    }

    #[test]
    fn shared_display_list_keeps_original_paths_alive() {
        let mut path = BezPath::new();
        path.move_to((2., 2.));
        path.line_to((6., 6.));
        let shared: Arc<[Cmd]> = Arc::from([Cmd::new(path, 1.).unwrap()]);
        let ptr = shared[0].path().elements().as_ptr();
        let index = Index::from_shared(shared);
        assert_eq!(index.commands()[0].path().elements().as_ptr(), ptr);
        assert_eq!(index.query(Rect::new(1., 1., 4., 4.)), [0]);
    }
    #[test]
    fn translated_labels_share_local_geometry_and_query_in_world_space() {
        let mut path = BezPath::new();
        path.move_to((2., 2.));
        path.line_to((6., 6.));
        let path = Arc::new(path);
        let original = Cmd::from_shared(path.clone(), 0.).unwrap();
        let offset = crate::kurbo::Vec2::new(100., -50.);
        let shifted = original.translated_fill(offset).unwrap();
        assert!(std::ptr::eq(original.path(), shifted.path()));
        assert!(original.translated_fill(offset * f64::INFINITY).is_none());
        assert!(
            Cmd::from_shared(path, 1.)
                .unwrap()
                .translated_fill(offset)
                .is_none()
        );
        let cmds = [original, shifted];
        let index = Index::new(&cmds);
        let view = Rect::new(1., 1., 4., 4.);
        assert_eq!(index.query(view), [0]);
        assert_eq!(index.query(view + offset), [1]);
    }
    #[test]
    fn ordered_complete() {
        let cmds: Vec<_> = (0..519)
            .map(|i| {
                let x = ((i * 173) % 278) as f64;
                let y = ((i * 109) % 227) as f64;
                let bbox = if i % 61 == 0 {
                    Rect::new(-99., -99., 340., 340.)
                } else {
                    Rect::new(x, y, x + 1., y + 2.)
                };
                Cmd {
                    bbox,
                    path: Arc::new(BezPath::new()),
                    stroke: 1.,
                }
            })
            .collect();
        let idx = Index::new(&cmds);
        for i in -110..460 {
            let x = i as f64;
            let q = Rect::new(x, 76., x + 19., 80.);
            let ids = idx.query(q);
            assert!(ids.windows(2).all(|w| w[0] < w[1]));
            for (id, c) in cmds.iter().enumerate() {
                if overlaps(c.bbox.inflate(2., 2.), q) {
                    assert!(ids.binary_search(&id).is_ok());
                }
            }
        }
    }
    #[test]
    fn block_hull_and_endpoints() {
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        for i in 1..=2000 {
            let x = i as f64;
            if i == 1001 {
                path.curve_to((x, 100.), (x, 100.), (x, 0.));
            } else {
                path.line_to((x, 0.));
            }
        }
        let cmds = [Cmd {
            bbox: path.control_box(),
            path: Arc::new(path),
            stroke: 1.,
        }];
        let idx = Index::new(&cmds);
        let q = Rect::new(1000., 74., 1002., 76.);
        let p = idx.clip(0, &cmds[0].path, q).unwrap();
        assert_eq!(p.elements().len(), 41);
        assert!(p.elements().contains(&cmds[0].path.elements()[1001]));
    }
}

#[test]
fn streaming_skips_partial_and_whole_words() {
    let cmds: Vec<_> = (0..135)
        .map(|_| {
            let mut path = BezPath::new();
            path.move_to((0., 0.));
            path.line_to((1., 1.));
            Cmd::new(path, 0.).unwrap()
        })
        .collect();
    let idx = Index::new(&cmds);
    for start in [0, 1, 63, 64, 65, 134, 135, usize::MAX] {
        assert!(
            idx.query_from(Rect::new(-1., -1., 2., 2.), start)
                .eq(start..135)
        );
    }
}

#[test]
fn page_sized_commands_share_coarse_words_in_paint_order() {
    let cmds: Vec<_> = (0..135)
        .map(|_| {
            let mut path = BezPath::new();
            path.move_to((0., 0.));
            path.line_to((100., 100.));
            Cmd::new(path, 0.).unwrap()
        })
        .collect();
    let idx = Index::new(&cmds);
    for cell in &idx.grids[1].cells {
        assert_eq!(cell.as_slice(), &[(0, u64::MAX), (1, u64::MAX), (2, 127)]);
    }
    let view = Rect::new(50., 50., 51., 51.);
    for first in [0, 63, 64, 127, 128, 134, 135] {
        assert!(idx.query_from(view, first).eq(first..135));
    }
}

#[test]
fn tile_query_flips_y_and_preserves_guard() {
    let cmds = [-11., 11., 40.].map(|y| {
        let mut path = BezPath::new();
        path.move_to((0., y));
        path.line_to((0.1, y));
        Cmd::new(path, 0.).unwrap()
    });
    let idx = Index::new(&cmds);
    let camera = super::Camera {
        zoom: 2.,
        x: 0.,
        y: 0.,
    };
    assert_eq!(idx.query_tile(camera, 20, 20, false), [1]);
    assert_eq!(idx.query_tile(camera, 20, 20, true), [0]);
    assert!(idx.query_tile(camera, 0, 20, false).is_empty());
}

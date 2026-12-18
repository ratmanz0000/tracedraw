use super::{Rect, hit};

const SPLIT: usize = 256;
const MERGE: usize = 96;
pub struct Grid {
    side: usize,
    step: f64,
    x: f64,
    y: f64,
    cells: Vec<Vec<u32>>,
}
impl Grid {
    pub fn new(width: usize, step: usize, x: f64, y: f64) -> Self {
        let side = width.div_ceil(step);
        Self {
            side,
            step: step as f64,
            x,
            y,
            cells: vec![Vec::new(); side * side],
        }
    }
    fn keys(&self, r: Rect) -> impl Iterator<Item = usize> + use<> {
        let side = self.side;
        let slot = |x: f64| ((x / self.step) as usize).min(side - 1);
        let xs = slot(r.x0 - self.x)..=slot(r.x1 - self.x);
        (slot(r.y0 - self.y)..=slot(r.y1 - self.y))
            .flat_map(move |j| xs.clone().map(move |i| j * side + i))
    }
    pub fn insert(&mut self, i: u32, r: Rect) {
        for k in self.keys(r) {
            self.cells[k].push(i)
        }
    }
    fn erase(&mut self, k: usize, id: u32) {
        let cell = &mut self.cells[k];
        let Some(pos) = cell.iter().position(|&j| j == id) else {
            return;
        };
        cell.swap_remove(pos);
    }
    pub fn remove(&mut self, i: u32, r: Rect) {
        for k in self.keys(r) {
            self.erase(k, i)
        }
    }
    pub fn find(&self, q: Rect, b: &[Rect], out: &mut Vec<u32>) {
        for k in self.keys(q) {
            collect(&self.cells[k], q, b, out)
        }
    }
    pub fn bytes(&self) -> usize {
        self.cells.capacity() * size_of::<Vec<u32>>()
            + self
                .cells
                .iter()
                .map(|v| v.capacity() * size_of::<u32>())
                .sum::<usize>()
    }
}
fn collect(cell: &[u32], q: Rect, b: &[Rect], out: &mut Vec<u32>) {
    for &id in cell {
        if hit(b[id as usize], q) {
            out.push(id)
        }
    }
}

// Dense parent cells retain membership for merging. Long objects live
// exclusively in the coarse grid so they cannot trigger local subdivision.
pub struct Adaptive {
    base: Grid,
    coarse: Grid,
    tiles: Vec<Option<Box<Grid>>>,
}
fn long(r: Rect) -> bool {
    r.width().max(r.height()) > 32.
}
impl Adaptive {
    pub fn new(width: usize) -> Self {
        let base = Grid::new(width, 8, 0., 0.);
        let tiles = (0..base.cells.len()).map(|_| None).collect();
        Self {
            base,
            tiles,
            coarse: Grid::new(width, 32, 0., 0.),
        }
    }
    pub fn insert(&mut self, id: u32, r: Rect, b: &[Rect]) {
        if long(r) {
            self.coarse.insert(id, r);
            return;
        }
        for k in self.base.keys(r) {
            let cell = &mut self.base.cells[k];
            cell.push(id);
            if let Some(tile) = &mut self.tiles[k] {
                tile.insert(id, r)
            } else if cell.len() > SPLIT {
                let x = k % self.base.side;
                let y = k / self.base.side;
                let mut tile = Box::new(Grid::new(8, 2, (x * 8) as f64, (y * 8) as f64));
                for &j in cell.iter() {
                    tile.insert(j, b[j as usize])
                }
                self.tiles[k] = Some(tile);
            }
        }
    }
    pub fn remove(&mut self, id: u32, r: Rect) {
        if long(r) {
            self.coarse.remove(id, r);
            return;
        }
        for k in self.base.keys(r) {
            self.base.erase(k, id);
            if self.base.cells[k].len() < MERGE {
                self.tiles[k] = None
            } else if let Some(tile) = &mut self.tiles[k] {
                tile.remove(id, r)
            }
        }
    }
    pub fn find(&self, q: Rect, b: &[Rect], out: &mut Vec<u32>) {
        self.coarse.find(q, b, out);
        for k in self.base.keys(q) {
            if let Some(tile) = &self.tiles[k] {
                tile.find(q, b, out)
            } else {
                collect(&self.base.cells[k], q, b, out)
            }
        }
    }
    pub fn bytes(&self) -> usize {
        self.base.bytes()
            + self.coarse.bytes()
            + self.tiles.capacity() * size_of::<Option<Box<Grid>>>()
            + self
                .tiles
                .iter()
                .flatten()
                .map(|t| size_of::<Grid>() + t.bytes())
                .sum::<usize>()
    }
}

fn refs(grid: &Grid) -> usize {
    grid.cells.iter().map(Vec::len).sum()
}
impl Grid {
    pub fn references(&self) -> usize {
        refs(self)
    }
}
impl Adaptive {
    pub fn references(&self) -> usize {
        refs(&self.base)
            + refs(&self.coarse)
            + self.tiles.iter().flatten().map(|t| refs(t)).sum::<usize>()
    }
}

// A split cell has no parent list. A curve spanning at most two units per axis
// is indexed by its lower corner. Other bounds still use overlap insertion.
struct Tile {
    grid: Grid,
    // Each generated scene has at most five million IDs.
    members: u32,
    spread: u32,
}

pub struct Hybrid<const FINE: bool = false, const AUTO: bool = false> {
    base: Grid,
    coarse: Grid,
    tiles: Vec<Option<Box<Tile>>>,
    reach: [f64; 2],
    resizes: usize,
}

impl Grid {
    // The two cell widths are constants in the fine variant.
    fn key(&self, r: Rect, scale: f64) -> usize {
        let x = (((r.x0 - self.x) * scale) as usize).min(self.side - 1);
        let y = (((r.y0 - self.y) * scale) as usize).min(self.side - 1);
        y * self.side + x
    }
}

fn short(r: Rect) -> bool {
    r.width() <= 2. && r.height() <= 2.
}

fn anchor(r: Rect) -> Rect {
    if short(r) {
        Rect::new(r.x0, r.y0, r.x0, r.y0)
    } else {
        r
    }
}

// Short rectangles have one anchor. Wider ones are replicated in every
// overlapping child, so increasing the resolution can be expensive.
fn spread(r: Rect) -> u32 {
    if short(r) {
        0
    } else if r.width().max(r.height()) <= 4. {
        1
    } else {
        3
    }
}

fn choose_step(count: u32, weight: u32, previous: usize) -> usize {
    // Hysteresis keeps a small edit from immediately reversing a resize.
    let broad = match previous {
        4 => 4,
        0 => 6,
        _ => 7,
    };
    if weight * 4 >= count * broad {
        return 4;
    }
    let (minimum, limit) = match previous {
        1 => (384, 3),
        0 => (512, 2),
        _ => (640, 1),
    };
    if count >= minimum && weight * 8 <= count * limit {
        1
    } else {
        2
    }
}

impl<const FINE: bool, const AUTO: bool> Hybrid<FINE, AUTO> {
    pub fn new(width: usize) -> Self {
        let base = Grid::new(width, 8, 0., 0.);
        let tiles = (0..base.cells.len()).map(|_| None).collect();
        Self {
            base,
            coarse: Grid::new(width, 32, 0., 0.),
            tiles,
            reach: [0.; 2],
            resizes: 0,
        }
    }
    pub fn insert(&mut self, id: u32, r: Rect, b: &[Rect]) {
        if long(r) {
            self.coarse.insert(id, r);
            return;
        }
        if short(r) {
            self.reach[0] = self.reach[0].max(r.width());
            self.reach[1] = self.reach[1].max(r.height());
        }
        if FINE && short(r) {
            let k = self.base.key(r, 0.125);
            self.insert_cell(k, id, r, b);
        } else {
            for k in self.base.keys(anchor(r)) {
                self.insert_cell(k, id, r, b);
            }
        }
    }

    fn insert_child(grid: &mut Grid, id: u32, r: Rect) {
        if FINE && short(r) {
            let j = grid.key(r, if AUTO { 1. / grid.step } else { 1. });
            grid.cells[j].push(id);
        } else {
            grid.insert(id, anchor(r));
        }
    }

    fn insert_cell(&mut self, k: usize, id: u32, r: Rect, b: &[Rect]) {
        if let Some(tile) = &mut self.tiles[k] {
            tile.members += 1;
            if AUTO {
                tile.spread += spread(r);
            }
            Self::insert_child(&mut tile.grid, id, r);
            if AUTO {
                self.retune(k, b);
            }
            return;
        }
        let cell = &mut self.base.cells[k];
        cell.push(id);
        if cell.len() > SPLIT {
            self.split(k, b);
        }
    }

    fn split(&mut self, k: usize, b: &[Rect]) {
        let cell = &self.base.cells[k];
        let weight = if AUTO {
            cell.iter().map(|&i| spread(b[i as usize])).sum()
        } else {
            0
        };
        let step = if AUTO {
            choose_step(cell.len() as u32, weight, 0)
        } else if FINE {
            1
        } else {
            2
        };
        self.populate(k, b, step, weight);
    }

    fn populate(&mut self, k: usize, b: &[Rect], step: usize, weight: u32) {
        let cell = &mut self.base.cells[k];
        let x = k % self.base.side;
        let y = k / self.base.side;
        let mut grid = Grid::new(8, step, (x * 8) as f64, (y * 8) as f64);
        let members = cell.len() as u32;
        for j in std::mem::take(cell) {
            Self::insert_child(&mut grid, j, b[j as usize]);
        }
        self.tiles[k] = Some(Box::new(Tile {
            grid,
            members,
            spread: weight,
        }));
    }

    fn collapse(&mut self, k: usize) {
        let Some(tile) = self.tiles[k].take() else {
            return;
        };
        let cell = &mut self.base.cells[k];
        cell.reserve(tile.members as usize);
        for ids in &tile.grid.cells {
            cell.extend_from_slice(ids)
        }
        if !AUTO || tile.spread > 0 {
            cell.sort_unstable();
            cell.dedup();
        }
        debug_assert_eq!(cell.len(), tile.members as usize);
    }

    fn retune(&mut self, k: usize, b: &[Rect]) {
        let Some(tile) = &self.tiles[k] else { return };
        let old = tile.grid.step as usize;
        let weight = tile.spread;
        let step = choose_step(tile.members, weight, old);
        if step != old {
            self.collapse(k);
            self.populate(k, b, step, weight);
            self.resizes += 1;
        }
    }

    pub fn layout(&self) -> [usize; 4] {
        let mut counts = [0, 0, 0, self.resizes];
        for tile in self.tiles.iter().flatten() {
            match tile.grid.side {
                8 => counts[0] += 1,
                4 => counts[1] += 1,
                _ => counts[2] += 1,
            }
        }
        counts
    }

    pub fn replace(&mut self, id: u32, old: Rect, r: Rect, b: &[Rect]) {
        self.remove(id, old);
        self.insert(id, r, b);
        // Old parents can lose density even when no point is inserted there.
        if !long(old) {
            for k in self.base.keys(anchor(old)) {
                self.retune(k, b)
            }
        }
    }

    // Bulk loading groups IDs before touching any child grids. Each
    // dense parent is then processed in one pass, in input order.
    pub fn build(width: usize, b: &[Rect]) -> Self {
        let mut g = Self::new(width);
        for (i, &r) in b.iter().enumerate() {
            let id = i as u32;
            if long(r) {
                g.coarse.insert(id, r)
            } else if short(r) {
                g.reach[0] = g.reach[0].max(r.width());
                g.reach[1] = g.reach[1].max(r.height());
                let k = g.base.key(r, 0.125);
                g.base.cells[k].push(id);
            } else {
                g.base.insert(id, r)
            }
        }
        for k in 0..g.base.cells.len() {
            if g.base.cells[k].len() > SPLIT {
                g.split(k, b)
            }
        }
        g
    }
    pub fn remove(&mut self, id: u32, r: Rect) {
        if long(r) {
            self.coarse.remove(id, r);
            return;
        }
        let key = anchor(r);
        for k in self.base.keys(key) {
            let Some(tile) = &mut self.tiles[k] else {
                self.base.erase(k, id);
                continue;
            };
            if FINE && short(r) {
                let j = tile
                    .grid
                    .key(r, if AUTO { 1. / tile.grid.step } else { 1. });
                tile.grid.erase(j, id);
            } else {
                tile.grid.remove(id, key);
            }
            tile.members -= 1;
            if AUTO {
                tile.spread -= spread(r);
            }
            if (tile.members as usize) < MERGE {
                self.collapse(k);
            }
        }
    }
    pub fn find(&self, q: Rect, b: &[Rect], out: &mut Vec<u32>) {
        self.coarse.find(q, b, out);
        // Round both the stored span and the subtraction outwards. A stale
        // maximum after removal can only cause extra bounds checks.
        let area = Rect::new(
            (q.x0 - self.reach[0].next_up()).next_down(),
            (q.y0 - self.reach[1].next_up()).next_down(),
            q.x1,
            q.y1,
        );
        for k in self.base.keys(area) {
            if let Some(tile) = &self.tiles[k] {
                for j in tile.grid.keys(area) {
                    collect(&tile.grid.cells[j], q, b, out)
                }
            } else {
                collect(&self.base.cells[k], q, b, out)
            }
        }
    }
    pub fn bytes(&self) -> usize {
        self.base.bytes()
            + self.coarse.bytes()
            + self.tiles.capacity() * size_of::<Option<Box<Tile>>>()
            + self
                .tiles
                .iter()
                .flatten()
                .map(|t| size_of::<Tile>() + t.grid.bytes())
                .sum::<usize>()
    }
    pub fn references(&self) -> usize {
        refs(&self.base)
            + refs(&self.coarse)
            + self
                .tiles
                .iter()
                .flatten()
                .map(|t| refs(&t.grid))
                .sum::<usize>()
    }
}

// Bounds up to one parent wide have one lower-corner anchor. Larger
// objects follow a separate overlap grid and cannot inflate local scores.
#[derive(Default)]
struct Region {
    children: Option<Box<Grid>>,
    weight: u32,
    count: u32,
    reach: [f64; 2],
}

// The stress suite has at most five million objects. Larger batches
// beyond the 24-bit ID range use ordinary Local entries throughout.
#[inline]
fn exact(entry: u32, q: Rect, b: &[Rect], out: &mut Vec<u32>) {
    let id = entry & 0x00ff_ffff;
    if hit(b[id as usize], q) {
        out.push(id);
    }
}

// Saturation also covers out-of-domain anchors in the boundary cells.
#[inline]
fn anchor_slot(k: usize, side: usize, r: Rect) -> u32 {
    let x = (r.x0 - ((k % side) * 8) as f64) as u32;
    let y = (r.y0 - ((k / side) * 8) as f64) as u32;
    y.min(7) * 8 + x.min(7)
}

// Four inclusive occupancy bits per axis inside a coarse cell.
// A common bit on both axes is necessary, never sufficient, for a hit.
#[inline]
fn coverage(k: usize, side: usize, r: Rect) -> u32 {
    let bits = |lo: f64, hi: f64, i: usize| {
        let slot = |v: f64| (((v - (i * 32) as f64) * 0.125) as u32).min(3);
        (15 << slot(lo)) & (15 >> (3 - slot(hi)))
    };
    bits(r.x0, r.x1, k % side) | (bits(r.y0, r.y1, k / side) << 4)
}
// Four independent 7-bit lanes. Quantization is monotone even at
// saturated page edges. Equal lanes require an exact floating point test.
const GUARDS: u32 = 0x8080_8080;
const ONES: u32 = 0x0101_0101;
#[inline]
fn lanes(k: usize, side: usize, r: Rect, query: bool) -> u32 {
    let x = ((k % side) * 32) as f64;
    let y = ((k / side) * 32) as f64;
    let bin = |d: f64| ((d * 4.) as u32).min(127);
    let (a, b, c, d) = if query {
        (r.x1, r.y1, r.x0, r.y0)
    } else {
        (r.x0, r.y0, r.x1, r.y1)
    };
    bin(a - x) | (bin(b - y) << 8) | ((127 - bin(c - x)) << 16) | ((127 - bin(d - y)) << 24)
}

pub struct Local<const FAST: bool = false, const WIDE: bool = false> {
    packed: bool,
    base: Grid,
    coarse: Grid,
    regions: Vec<Region>,
    reach: [f64; 2],
    changes: usize,
}

impl<const FAST: bool, const WIDE: bool> Local<FAST, WIDE> {
    pub fn build(width: usize, b: &[Rect]) -> Self {
        let base = Grid::new(width, 8, 0., 0.);
        let mut g = Self {
            packed: FAST && b.len() <= 1 << 24,
            regions: (0..base.cells.len()).map(|_| Region::default()).collect(),
            base,
            coarse: Grid::new(width, 32, 0., 0.),
            reach: [0.; 2],
            changes: 0,
        };
        for (i, &r) in b.iter().enumerate() {
            g.add(i as u32, r);
        }
        for k in 0..g.regions.len() {
            if g.regions[k].count > SPLIT as u32 {
                g.tune(k, b);
            }
        }
        g.changes = 0;
        g
    }

    fn add(&mut self, id: u32, r: Rect) -> Option<usize> {
        if r.width().max(r.height()) > 8. {
            if WIDE {
                for k in self.coarse.keys(r) {
                    self.coarse.cells[k]
                        .extend_from_slice(&[id, lanes(k, self.coarse.side, r, false)]);
                }
            } else if self.packed {
                for k in self.coarse.keys(r) {
                    let mask = coverage(k, self.coarse.side, r);
                    self.coarse.cells[k].push(id | (mask << 24));
                }
            } else {
                self.coarse.insert(id, r);
            }
            return None;
        }
        let k = self.base.key(r, 0.125);
        let id = if self.packed {
            id | (anchor_slot(k, self.base.side, r) << 24)
        } else {
            id
        };
        let reg = &mut self.regions[k];
        reg.count += 1;
        reg.weight += spread(r);
        for (axis, len) in [r.width(), r.height()].into_iter().enumerate() {
            reg.reach[axis] = reg.reach[axis].max(len);
            self.reach[axis] = self.reach[axis].max(len);
        }
        if let Some(grid) = &mut reg.children {
            let j = grid.key(r, 1. / grid.step);
            grid.cells[j].push(id);
        } else {
            self.base.cells[k].push(id);
        }
        Some(k)
    }

    fn tune(&mut self, k: usize, b: &[Rect]) {
        let reg = &mut self.regions[k];
        let old = reg.children.as_ref().map_or(0, |g| g.step as usize);
        // Keep broad populations flat. Use different entry and exit
        // thresholds so an isolated move cannot toggle subdivision.
        let flat = if old == 0 {
            reg.count <= SPLIT as u32 || reg.weight * 2 >= reg.count * 5
        } else {
            reg.count < MERGE as u32 || reg.weight * 4 >= reg.count * 11
        };
        let step = if flat {
            0
        } else {
            choose_step(reg.count, reg.weight, old)
        };
        if step == old {
            return;
        }
        self.changes += 1;
        let cell = &mut self.base.cells[k];
        if let Some(grid) = reg.children.take() {
            cell.reserve(reg.count as usize);
            for ids in grid.cells {
                cell.extend(ids);
            }
        }
        if step != 0 {
            let mut grid = Grid::new(
                8,
                step,
                ((k % self.base.side) * 8) as f64,
                ((k / self.base.side) * 8) as f64,
            );
            for id in std::mem::take(cell) {
                let j = if self.packed {
                    let slot = (id >> 24) as usize;
                    (slot / 8 / step) * grid.side + (slot % 8) / step
                } else {
                    grid.key(b[id as usize], 1. / grid.step)
                };
                grid.cells[j].push(id);
            }
            reg.children = Some(Box::new(grid));
        }
    }

    pub fn replace(&mut self, id: u32, old: Rect, r: Rect, b: &[Rect]) {
        let prev = if old.width().max(old.height()) > 8. {
            if WIDE {
                for k in self.coarse.keys(old) {
                    let cell = &mut self.coarse.cells[k];
                    if let Some(j) = cell.chunks_exact(2).position(|pair| pair[0] == id) {
                        let end = cell.len() - 2;
                        cell.copy_within(end.., 2 * j);
                        cell.truncate(end);
                    }
                }
            } else if self.packed {
                for k in self.coarse.keys(old) {
                    self.coarse
                        .erase(k, id | (coverage(k, self.coarse.side, old) << 24));
                }
            } else {
                self.coarse.remove(id, old);
            }
            None
        } else {
            let k = self.base.key(old, 0.125);
            let id = if self.packed {
                id | (anchor_slot(k, self.base.side, old) << 24)
            } else {
                id
            };
            let reg = &mut self.regions[k];
            reg.count -= 1;
            reg.weight -= spread(old);
            if let Some(grid) = &mut reg.children {
                grid.erase(grid.key(old, 1. / grid.step), id);
            } else {
                self.base.erase(k, id);
            }
            if reg.count == 0 {
                reg.reach = [0.; 2];
            }
            Some(k)
        };
        let next = self.add(id, r);
        if let Some(k) = prev.filter(|_| prev != next) {
            self.tune(k, b);
        }
        if let Some(k) = next {
            self.tune(k, b);
        }
    }

    pub fn find(&self, q: Rect, b: &[Rect], out: &mut Vec<u32>) {
        if WIDE {
            for k in self.coarse.keys(q) {
                let upper = lanes(k, self.coarse.side, q, true) | GUARDS;
                for &[id, lower] in self.coarse.cells[k].as_chunks::<2>().0 {
                    // Guard bits prevent borrowing between adjacent lanes.
                    let delta = upper - lower;
                    if delta & GUARDS == GUARDS
                        && ((delta - ONES) & GUARDS == GUARDS || hit(b[id as usize], q))
                    {
                        out.push(id);
                    }
                }
            }
        } else if self.packed {
            for k in self.coarse.keys(q) {
                let mask = coverage(k, self.coarse.side, q);
                for &entry in &self.coarse.cells[k] {
                    let common = (entry >> 24) & mask;
                    if common & 15 != 0 && common & 240 != 0 {
                        exact(entry, q, b, out);
                    }
                }
            }
        } else {
            self.coarse.find(q, b, out);
        }
        let expand = |reach: [f64; 2]| {
            Rect::new(
                (q.x0 - reach[0].next_up()).next_down(),
                (q.y0 - reach[1].next_up()).next_down(),
                q.x1,
                q.y1,
            )
        };
        for k in self.base.keys(expand(self.reach)) {
            let reg = &self.regions[k];
            if reg.count == 0 {
                continue;
            }
            let area = expand(reg.reach);
            // The last row and column also hold out-of-domain anchors.
            let x = k % self.base.side + 1;
            let y = k / self.base.side + 1;
            if (x < self.base.side && area.x0 >= (x * 8) as f64)
                || (y < self.base.side && area.y0 >= (y * 8) as f64)
            {
                continue;
            }
            if let Some(grid) = &reg.children {
                for j in grid.keys(area) {
                    if self.packed {
                        for &entry in &grid.cells[j] {
                            exact(entry, q, b, out);
                        }
                    } else {
                        collect(&grid.cells[j], q, b, out);
                    }
                }
            } else {
                if self.packed {
                    let lo = anchor_slot(k, self.base.side, area);
                    let hi = anchor_slot(
                        k,
                        self.base.side,
                        Rect::new(area.x1, area.y1, area.x1, area.y1),
                    );
                    let xs = (255u64 << (lo % 8)) & (255u64 >> (7 - hi % 8));
                    let mask = (xs * 0x0101010101010101)
                        & (u64::MAX << (lo & 56))
                        & (u64::MAX >> (56 - (hi & 56)));
                    for &entry in &self.base.cells[k] {
                        if mask & (1u64 << (entry >> 24)) != 0 {
                            exact(entry, q, b, out);
                        }
                    }
                } else {
                    collect(&self.base.cells[k], q, b, out);
                }
            }
        }
    }

    pub fn layout(&self) -> [usize; 4] {
        let mut counts = [0, 0, 0, self.changes];
        for g in self.regions.iter().filter_map(|r| r.children.as_ref()) {
            counts[(g.step as usize).trailing_zeros() as usize] += 1;
        }
        counts
    }

    pub fn bytes(&self) -> usize {
        self.base.bytes()
            + self.coarse.bytes()
            + self.regions.capacity() * size_of::<Region>()
            + self
                .regions
                .iter()
                .filter_map(|r| r.children.as_ref())
                .map(|g| size_of::<Grid>() + g.bytes())
                .sum::<usize>()
    }

    pub fn references(&self) -> usize {
        refs(&self.base)
            + refs(&self.coarse) / if WIDE { 2 } else { 1 }
            + self
                .regions
                .iter()
                .filter_map(|r| r.children.as_ref())
                .map(|g| refs(g))
                .sum::<usize>()
    }
}

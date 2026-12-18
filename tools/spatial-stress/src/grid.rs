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

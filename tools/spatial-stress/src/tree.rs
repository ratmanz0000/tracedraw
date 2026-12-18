use super::{ArrayVec, Rect, hit};
const LEAF: usize = 16;
const NONE: usize = usize::MAX;
#[derive(Clone, Copy, Default)]
struct Node {
    b: Rect,
    parent: usize,
    start: usize,
    len: usize,
    leaf: bool,
}
pub struct Tree {
    binary: bool,
    nodes: Vec<Node>,
    ids: Vec<u32>,
    owner: Vec<u32>,
}
fn key(r: Rect, x: bool) -> f64 {
    if x { r.x0 + r.x1 } else { r.y0 + r.y1 }
}
fn hull(ids: &[u32], b: &[Rect]) -> Rect {
    ids.iter()
        .map(|&i| b[i as usize])
        .reduce(|a, b| a.union(b))
        .unwrap_or_default()
}
impl Tree {
    pub fn build(b: &[Rect]) -> Self {
        Self::build_tree(b, false)
    }
    pub fn build_tree(b: &[Rect], binary: bool) -> Self {
        let n = b.len();
        let mut t = Self {
            binary,
            nodes: vec![Node::default()],
            ids: (0..n as u32).collect(),
            owner: vec![0; n],
        };
        t.fill(0, NONE, 0, n, b);
        t.nodes.shrink_to_fit();
        t
    }
    fn fill(&mut self, idx: usize, parent: usize, start: usize, n: usize, b: &[Rect]) {
        let ids = &mut self.ids[start..start + n];
        let bounds = hull(ids, b);
        if n <= LEAF {
            for &i in ids.iter() {
                self.owner[i as usize] = idx as u32;
            }
            self.nodes[idx] = Node {
                b: bounds,
                parent,
                start,
                len: n,
                leaf: true,
            };
            return;
        }
        let first = self.nodes.len();
        let mut ranges = ArrayVec::<(usize, usize), 16>::new();
        let cmp = |axis| {
            move |&i: &u32, &j: &u32| key(b[i as usize], axis).total_cmp(&key(b[j as usize], axis))
        };
        if self.binary {
            let mid = n / 2;
            ids.select_nth_unstable_by(mid, cmp(bounds.width() >= bounds.height()));
            ranges.push((start, mid));
            ranges.push((start + mid, n - mid));
        } else {
            // Top-down packed R-tree: equal-rank x slices and y tiles, up to 16 children.
            let m = n.div_ceil(LEAF).min(16);
            let cols = m.isqrt().max(1);
            let mut tail = ids;
            let mut last = 0;
            for col in 0..cols {
                let a = m * col / cols;
                let z = m * (col + 1) / cols;
                let stop = n * z / m;
                let width = stop - last;
                if width < tail.len() {
                    tail.select_nth_unstable_by(width, cmp(true));
                }
                let (mut slice, rest) = tail.split_at_mut(width);
                for row in a..z {
                    let end = n * (row + 1) / m;
                    let count = end - last;
                    if count < slice.len() {
                        slice.select_nth_unstable_by(count, cmp(false));
                    }
                    ranges.push((start + last, count));
                    last = end;
                    slice = &mut slice[count..];
                }
                tail = rest;
            }
        }
        self.nodes[idx] = Node {
            b: bounds,
            parent,
            start: first,
            len: ranges.len(),
            leaf: false,
        };
        self.nodes.resize(first + ranges.len(), Node::default());
        for (i, (s, len)) in ranges.into_iter().enumerate() {
            self.fill(first + i, idx, s, len, b)
        }
    }
    pub fn update(&mut self, id: usize, b: &[Rect]) {
        let mut i = self.owner[id] as usize;
        while i != NONE {
            let v = self.nodes[i];
            let end = v.start + v.len;
            let r = if v.leaf {
                hull(&self.ids[v.start..end], b)
            } else {
                self.nodes[v.start..end]
                    .iter()
                    .map(|n| n.b)
                    .reduce(|a, b| a.union(b))
                    .unwrap_or_default()
            };
            if r == v.b {
                break;
            }
            self.nodes[i].b = r;
            i = v.parent;
        }
    }
    pub fn find(&self, i: usize, q: Rect, b: &[Rect], out: &mut Vec<u32>) {
        let v = self.nodes[i];
        if !hit(v.b, q) {
            return;
        }
        let range = v.start..v.start + v.len;
        if v.leaf {
            for &id in &self.ids[range] {
                if hit(b[id as usize], q) {
                    out.push(id)
                }
            }
        } else {
            for j in range {
                self.find(j, q, b, out)
            }
        }
    }
}
impl Tree {
    pub fn bytes(&self) -> usize {
        self.nodes.capacity() * size_of::<Node>()
            + (self.ids.capacity() + self.owner.capacity()) * size_of::<u32>()
    }
}

//! Reuse transparent backing storage after an exact crop. The crop scan
//! proves that every byte above and to the left of the retained rectangle
//! is zero. Only that rectangle needs clearing before the next checkout.
use std::cell::Cell;
use tiny_skia::{IntSize, Pixmap};

pub(super) const MIN: usize = 16 * 1024;
const LIMIT: usize = 1024 * 1024;

thread_local! {
    static SPARE: Cell<Vec<u8>> = const { Cell::new(Vec::new()) };
}

#[cfg(test)]
pub(super) mod probe {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    pub static ENABLED: AtomicBool = AtomicBool::new(true);
    pub static REQUESTED: AtomicUsize = AtomicUsize::new(0);
    pub static REUSED: AtomicUsize = AtomicUsize::new(0);
}

pub(super) fn layer(w: u32, h: u32) -> Option<Pixmap> {
    let bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    if !(MIN..=LIMIT).contains(&bytes) {
        return Pixmap::new(w, h);
    }
    #[cfg(test)]
    {
        use std::sync::atomic::Ordering::Relaxed;
        probe::REQUESTED.fetch_add(bytes, Relaxed);
        if !probe::ENABLED.load(Relaxed) {
            return Pixmap::new(w, h);
        }
    }
    let mut data = SPARE.with(Cell::take);
    if data.capacity() < bytes {
        SPARE.with(|slot| slot.set(data));
        return Pixmap::new(w, h);
    }
    #[cfg(test)]
    probe::REUSED.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    data.resize(bytes, 0);
    Pixmap::from_vec(data, IntSize::from_wh(w, h)?)
}

// Return only buffers for which the caller has already checked the clear
// prefix. No borrow survives drawing, including nested opacity layers.
pub(super) fn recycle(old: Pixmap, left: usize, top: u32) {
    #[cfg(test)]
    if !probe::ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let stride = old.width() as usize * 4;
    let mut data = old.take();
    if !(MIN..=LIMIT).contains(&data.capacity()) {
        return;
    }
    SPARE.with(|slot| {
        let other = slot.take();
        if other.capacity() > data.capacity() {
            slot.set(other);
            return;
        }
        for row in data.chunks_exact_mut(stride).skip(top as usize) {
            if let Some(ink) = row.get_mut(left..) {
                ink.fill(0);
            }
        }
        slot.set(data);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_layers_clear_sparse_ink_and_regrown_tail() {
        SPARE.with(|s| s.set(Vec::new()));
        let mut a = layer(320, 100).unwrap();
        let ptr = a.data().as_ptr();
        a.data_mut()[127999] = 255;
        a.data_mut()[80 * 1280 + 512] = 31;
        let b = layer(120, 48).unwrap();
        assert_ne!(ptr, b.data().as_ptr());
        recycle(b, 0, 0);
        recycle(a, 512, 80);
        let mut c = layer(200, 40).unwrap();
        assert_eq!(ptr, c.data().as_ptr());
        assert!(c.data().iter().all(|v| *v == 0));
        c.data_mut().fill(128);
        recycle(c, 0, 0);
        let d = layer(160, 200).unwrap();
        assert_eq!(ptr, d.data().as_ptr());
        assert!(d.data().iter().all(|v| *v == 0));
        recycle(d, 0, 0);
        recycle(layer(1024, 512).unwrap(), 0, 0);
        assert!(SPARE.with(Cell::take).capacity() <= LIMIT);
    }
}

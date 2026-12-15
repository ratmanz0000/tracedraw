//! Small draft silhouettes, shared across short-lived band workers.
use super::{shade_shadow, Affine, FillRule, Paint, Pixmap, Rect, SkPath};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use tracedraw_core::Shadow;

#[derive(PartialEq)]
struct Key {
    path: SkPath,
    shadow: Shadow,
    zoom: f64,
    width: u32,
    height: u32,
    rule: FillRule,
    aa: bool,
}

struct Tile {
    key: Key,
    pixels: Box<[u8]>,
}

// 8192 direct-mapped entries, at most 8 MiB of RGBA. The hash selects
// a slot only. Exact raster coordinates include clipping and pixel phase.
static SLOTS: LazyLock<Vec<Mutex<Option<Tile>>>> =
    LazyLock::new(|| (0..8192).map(|_| Mutex::new(None)).collect());

pub(super) fn paint(
    layer: &mut Pixmap,
    path: SkPath,
    sh: &Shadow,
    zoom: f64,
    rule: FillRule,
    aa: bool,
) -> bool {
    let mut hash = DefaultHasher::new();
    for point in path.points() {
        point.x.to_bits().hash(&mut hash);
        point.y.to_bits().hash(&mut hash);
    }
    let slot = SLOTS.get(hash.finish() as usize % SLOTS.len());
    let key = Key {
        path,
        shadow: *sh,
        zoom,
        width: layer.width(),
        height: layer.height(),
        rule,
        aa,
    };
    if let Some(guard) = slot.and_then(|s| s.try_lock().ok()) {
        if let Some(tile) = guard.as_ref().filter(|t| t.key == key) {
            layer.data_mut().copy_from_slice(&tile.pixels);
            return true;
        }
    }
    let mut paint = Paint::default();
    paint.anti_alias = aa;
    paint.set_color_rgba8(255, 255, 255, 255);
    layer.fill_path(&key.path, &paint, rule, super::Transform::identity(), None);
    // Flat shadows have no position-dependent fade.
    shade_shadow(layer, sh, Rect::default(), Affine::IDENTITY, zoom, true);
    if let Some(mut guard) = slot.and_then(|s| s.try_lock().ok()) {
        let previous = guard.take().map(|tile| tile.pixels);
        let pixels = replace_pixels(previous, layer.data());
        *guard = Some(Tile { key, pixels });
    }
    false
}

// The key is replaced on every miss, even when the byte count matches.
// Keep the slot's fixed-size allocation for equal-size silhouettes.
fn replace_pixels(previous: Option<Box<[u8]>>, data: &[u8]) -> Box<[u8]> {
    if let Some(mut pixels) = previous.filter(|p| p.len() == data.len()) {
        pixels.copy_from_slice(data);
        pixels
    } else {
        data.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_overwrite_reuses_equal_size_and_replaces_all_channels() {
        let old = replace_pixels(None, &[1, 2, 3, 4]);
        let address = old.as_ptr();
        let new = replace_pixels(Some(old), &[0, 0, 0, 0]);
        assert_eq!(new.as_ptr(), address);
        assert_eq!(&*new, &[0, 0, 0, 0]);
        let larger = replace_pixels(Some(new), &[3; 8]);
        assert_eq!(&*larger, &[3; 8]);
        let smaller = replace_pixels(Some(larger), &[4; 4]);
        assert_eq!(&*smaller, &[4; 4]);
    }

    #[test]
    fn exact_repeat_and_changed_opacity() {
        let mut sh = Shadow {
            opacity: 0.613,
            blur: 1.5,
            ..Default::default()
        };
        let draw = |sh: &Shadow| {
            let mut layer = Pixmap::new(16, 16).unwrap();
            let path = tiny_skia::PathBuilder::from_rect(
                tiny_skia::Rect::from_xywh(2.13, 3., 8., 8.).unwrap(),
            );
            let hit = paint(&mut layer, path, sh, 2., FillRule::Winding, true);
            (hit, layer)
        };
        let (_, first) = draw(&sh);
        let (hit, again) = draw(&sh);
        assert!(hit);
        assert_eq!(first.data(), again.data());
        sh.opacity = 0.2;
        let (hit, changed) = draw(&sh);
        assert!(!hit);
        assert_ne!(first.data(), changed.data());
    }
}

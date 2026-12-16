//! Share a bounded set of cold, full-resolution images across paint bands.
use super::{Cancel, SharedBytes, Slot, budget, cache, handed_over, try_rgba_pixmap};
use crate::{
    Affine, RenderOptions, Shape, ShapeKind, bitmap_level, bitmap_misses_target, is_cancelled,
};
use std::sync::Arc;
use tiny_skia::{ColorU8, Pixmap};

struct Source<'a> {
    png: &'a SharedBytes,
    width: u32,
    height: u32,
    bytes: usize,
}

fn source<'a>(shape: &'a Shape, opts: &RenderOptions) -> Option<Source<'a>> {
    let ShapeKind::Bitmap {
        rect,
        width_px,
        height_px,
        png,
        fx: None,
    } = &shape.kind
    else {
        return None;
    };
    let (width, height) = (*width_px, *height_px);
    if !shape.visible
        || shape.opacity <= 0.0
        || shape.bitmap_alpha_fill
        || shape.raster_fx.is_some()
        || !shape.effects.is_empty()
        || width == 0
        || height == 0
        || !png.starts_with(b"\x89PNG\r\n\x1a\n")
        || png.get(24) != Some(&8)
        || !matches!(png.get(25).copied(), Some(2 | 6))
        || png.get(28) != Some(&0)
        || png.get(16..20)? != width.to_be_bytes()
        || png.get(20..24)? != height.to_be_bytes()
    {
        return None;
    }
    let bytes = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    let (w, h) = (f64::from(width), f64::from(height));
    let full = opts.view.affine()
        * shape.transform
        * Affine::new([
            rect.width() / w,
            0.0,
            0.0,
            -rect.height() / h,
            rect.x0,
            rect.y1,
        ]);
    if !full.as_coeffs().iter().all(|v| v.is_finite())
        || bitmap_level(full) != 0
        || bitmap_misses_target(full, (w, h), (opts.width, opts.height))
    {
        return None;
    }
    Some(Source {
        png,
        width,
        height,
        bytes,
    })
}

/// Run before spawning the band workers, using their existing CPU reservation.
/// A single source, a busy slot or a failed job stays on the ordinary draw path.
pub(crate) fn prepare(
    lists: &[Vec<&Shape>],
    bands: &[(u32, u32, u32, u32)],
    opts: &RenderOptions,
    cancel: Cancel<'_>,
    threads: usize,
) {
    if threads < 2
        || opts.wireframe
        || opts.preview.is_some()
        || opts.focus.is_some()
        || is_cancelled(cancel)
    {
        return;
    }
    // Keep the cancellation delay bounded even on views with many images.
    let cap = if cancel.is_some() { 4 << 20 } else { 16 << 20 };
    let mut sources: Vec<Source<'_>> = Vec::new();
    let mut total = 0;
    for (list, &(_, _, start, end)) in lists.iter().zip(bands) {
        if is_cancelled(cancel) {
            return;
        }
        let mut view = opts.view;
        view.origin_y -= f64::from(start);
        // Avoid decoding lower layers before the opaque covering-image shortcut.
        if opts.draft
            && list
                .last()
                .is_some_and(|s| crate::covering_bitmap(s, view.affine(), opts.width, end - start))
        {
            continue;
        }
        // Bound lookahead on dense vector pages. The normal draw visits the rest.
        for shape in list.iter().take(512) {
            let Some(item) = source(shape, opts) else {
                continue;
            };
            if is_cancelled(cancel) {
                return;
            }
            if super::plan::window((item.png.buffer_id(), 0)).is_some()
                || item.bytes > cap - total
                || item.png.len() > item.bytes.saturating_add(64 << 10)
                || sources
                    .iter()
                    .any(|s| s.png.buffer_id() == item.png.buffer_id())
            {
                continue;
            }
            let key = (item.png.buffer_id(), 0);
            {
                let c = cache();
                if c.map.contains_key(&key) || c.failed.contains_key(&key) {
                    continue;
                }
            }
            if !static_image(item.png) {
                continue;
            }
            total += item.bytes;
            sources.push(item);
            if sources.len() == 8 {
                break;
            }
        }
        if sources.len() == 8 {
            break;
        }
    }
    if sources.len() < 2 || total < (256 << 10) {
        return;
    }
    let limit = budget();
    let Some(_claim) = super::memory::Claim::optional(total, limit) else { return };
    let slots: Vec<Slot> = {
        let mut c = cache();
        if total > limit.saturating_sub(c.bytes) {
            return;
        }
        sources
            .iter()
            .map(|s| c.slot((s.png.buffer_id(), 0)))
            .collect()
    };
    // Never wait for a second slot while holding another builder lock.
    // No global cache lock is held during decoding or alpha conversion.
    {
        let mut guards = Vec::new();
        let mut pending = Vec::new();
        for (item, slot) in sources.iter().zip(&slots) {
            if is_cancelled(cancel) {
                break;
            }
            let Ok(guard) = slot.build.try_lock() else {
                continue;
            };
            if slot.get().is_some() {
                continue;
            }
            if let Some(image) = handed_over(item.png) {
                let _ = slot.ready.set(Some(Arc::new(image)));
                continue;
            }
            if let Some(image) = try_rgba_pixmap(item.width, item.height) {
                guards.push(guard);
                pending.push((item, slot, image));
            }
        }
        if pending.len() >= 2 && !is_cancelled(cancel) {
            let mut jobs: Vec<_> = pending
                .iter_mut()
                .map(|(item, _, image)| {
                    let mut job = png::DecodeJob::new(item.png.as_slice(), image.data_mut());
                    // Expand RGB and its optional colour key into the final RGBA allocation.
                    job.transformations = png::Transformations::ALPHA;
                    job.limits.bytes = 2 << 20;
                    job
                })
                .collect();
            let results = png::decode_batch(&mut jobs, threads);
            drop(jobs);
            for ((item, slot, mut image), result) in pending.into_iter().zip(results) {
                let Ok(info) = result else { continue };
                if info.width != item.width
                    || info.height != item.height
                    || info.color_type != png::ColorType::Rgba
                    || info.bit_depth != png::BitDepth::Eight
                    || info.buffer_size() != item.bytes
                {
                    continue;
                }
                if !premultiply(&mut image, cancel) {
                    break;
                }
                #[cfg(test)]
                super::count_decode((item.png.buffer_id(), 0));
                let _ = slot.ready.set(Some(Arc::new(image)));
            }
        }
    }
    let mut c = cache();
    for (s, slot) in sources.iter().zip(slots) {
        c.finish_decode((s.png.buffer_id(), 0), slot, limit, None);
    }
}

fn premultiply(image: &mut Pixmap, cancel: Cancel<'_>) -> bool {
    let stride = image.width() as usize * 4;
    for row in image.data_mut().chunks_exact_mut(stride) {
        if is_cancelled(cancel) {
            return false;
        }
        for px in row.chunks_exact_mut(4) {
            if let [r, g, b, a] = px {
                if *a != 255 {
                    let c = ColorU8::from_rgba(*r, *g, *b, *a).premultiply();
                    *r = c.red();
                    *g = c.green();
                    *b = c.blue();
                }
            }
        }
    }
    true
}

// Leave animations and unusually long metadata chains to the normal reader.
fn static_image(bytes: &[u8]) -> bool {
    let Some(mut rest) = bytes.get(33..) else {
        return false;
    };
    for _ in 0..64 {
        match rest.get(4..8) {
            Some(b"IDAT") => return true,
            Some(b"acTL") | None => return false,
            _ => {}
        }
        let Some(&[a, b, c, d]) = rest.get(..4) else {
            return false;
        };
        let Some(next) = (u32::from_be_bytes([a, b, c, d]) as usize)
            .checked_add(12)
            .and_then(|n| rest.get(n..))
        else {
            return false;
        };
        rest = next;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::super::{decode, decodes_of};
    use super::*;
    use crate::{Rect, ShapeId};

    fn bitmap(shade: u8) -> Shape {
        let mut pm = Pixmap::new(256, 256).unwrap();
        pm.fill(tiny_skia::Color::from_rgba8(shade, 30, 50, 127));
        Shape::new(
            ShapeId(u64::from(shade)),
            ShapeKind::Bitmap {
                rect: Rect::new(0., 0., 256., 256.),
                width_px: 256,
                height_px: 256,
                png: pm.encode_png().unwrap().into(),
                fx: None,
            },
        )
    }

    fn bytes(shape: &Shape) -> &SharedBytes {
        let ShapeKind::Bitmap { png, .. } = &shape.kind else {
            unreachable!()
        };
        png
    }

    #[test]
    fn shared_bands_decode_each_picture_once_and_skip_bad_data() {
        let (a, b, mut bad) = (bitmap(70), bitmap(90), bitmap(110));
        if let ShapeKind::Bitmap { png, .. } = &mut bad.kind {
            let end = png.windows(4).position(|v| v == b"IDAT").unwrap() + 4;
            *png = png.get(..end).unwrap().to_vec().into();
        }
        let mut opts = RenderOptions {
            width: 512,
            height: 512,
            draft: false,
            ..Default::default()
        };
        opts.view.origin_y = 256.;
        let lists = vec![vec![&a, &bad, &a, &b], vec![&a, &b]];
        let bands = [(0, 256, 0, 256), (256, 512, 256, 512)];
        prepare(
            &lists,
            &bands,
            &opts,
            Some(&std::sync::atomic::AtomicBool::new(true)),
            2,
        );
        prepare(&lists, &bands, &opts, None, 1);
        assert_eq!(decodes_of(bytes(&a)), 0);
        prepare(&lists, &bands, &opts, None, 2);
        prepare(&lists, &bands, &opts, None, 2);
        assert!(!cache().map.contains_key(&(bytes(&bad).buffer_id(), 0)));
        for png in [bytes(&a), bytes(&b)] {
            assert_eq!(decodes_of(png), 1);
            assert_eq!(
                decode(png).unwrap().data(),
                Pixmap::decode_png(png).unwrap().data()
            );
            assert_eq!(decodes_of(png), 1);
        }
        opts.view.zoom = 0.1;
        assert!(source(&a, &opts).is_none());
    }
}

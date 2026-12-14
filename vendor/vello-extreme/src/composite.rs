/// Composite a completed, unscaled premultiplied RGBA8 layer onto a matching
/// surface. On a length mismatch or an incomplete pixel, leave the target intact.
pub fn composite_over(dst: &mut [u8], src: &[u8]) -> bool {
    if dst.len() != src.len() || !src.len().is_multiple_of(4) {
        return false;
    }
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        let Some(&a) = s.last() else { continue };
        match a {
            0 => continue,
            255 => d.copy_from_slice(s),
            _ => {
                let back = 255 - u16::from(a);
                for (v, &top) in d.iter_mut().zip(s) {
                    let scaled = (u16::from(*v) * back + 127) / 255;
                    *v = top.saturating_add(scaled as u8);
                }
            }
        }
    }
    true
}

#[test]
fn premultiplied_source_over_and_atomic_length_check() {
    let mut out = [0, 0, 128, 128, 1, 2, 3, 4, 3, 5, 7, 255];
    let old = out;
    assert!(!composite_over(&mut out, &[0; 4]));
    assert_eq!(out, old);
    assert!(composite_over(
        &mut out,
        &[128, 0, 0, 128, 0, 0, 0, 0, 14, 20, 10, 255]
    ));
    assert_eq!(out, [128, 0, 64, 192, 1, 2, 3, 4, 14, 20, 10, 255]);
}

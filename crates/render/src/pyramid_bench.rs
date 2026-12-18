//! One size and policy per process for independent memory peaks.
use super::*;
use std::time::Instant;

fn side() -> usize {
    let n: usize = std::env::var("TRACEDRAW_MIP_SIDE")
        .unwrap()
        .parse()
        .unwrap();
    assert!(matches!(n, 8000 | 10000 | 20000));
    n
}

#[test]
#[ignore = "prepare a synthetic PNG outside the measured process"]
fn pyramid_fixture() {
    let n = side();
    let path = std::env::var_os("TRACEDRAW_MIP_FIXTURE").unwrap();
    let mut png = std::io::BufWriter::new(File::create_new(path).unwrap());
    {
        let mut enc = png::Encoder::new(&mut png, n as u32, n as u32);
        enc.set_color(png::ColorType::Indexed);
        enc.set_palette(
            (0..256u32)
                .flat_map(|i| [(i * 59) as u8, (i * 31) as u8, (i * 13) as u8])
                .collect::<Vec<_>>(),
        );
        enc.set_deflate_compression(png::DeflateCompression::Level(1));
        enc.set_filter(png::Filter::NoFilter);
        let mut writer = enc.write_header().unwrap();
        let mut stream = writer.stream_writer().unwrap();
        let mut row = vec![0u8; n];
        for y in 0..n {
            for (x, p) in row.iter_mut().enumerate() {
                *p = if (x + y * 3) % 433 < 5 || (x * 7 + y) % 619 < 6 {
                    255
                } else if x % 251 < 2 || y % 257 < 2 {
                    0
                } else {
                    (x / 113 + y / 137 * 29) as u8
                };
            }
            stream.write_all(&row).unwrap();
        }
        stream.finish().unwrap();
        writer.finish().unwrap();
    }
    png.flush().unwrap();
}

#[test]
#[ignore = "large native pyramid benchmark"]
fn pyramid_trace() {
    let n = side();
    let path = std::env::var_os("TRACEDRAW_MIP_FIXTURE").unwrap();
    let png: SharedBytes = std::fs::read(path).unwrap().into();
    let probe = crate::RasterProbe::new(&png);
    let start = Instant::now();
    let (mut first, mut cold, mut checksum) = (0, 0, 0u64);
    let mut first_pixels = None;
    for level in [0, 1, 2, 0] {
        let side = n >> level;
        let bounds = [0, 0, 512, 512];
        let pixels = if side * side >= 16_000_000 {
            let store = source_store(&png, n as u32, n as u32, level, None).unwrap();
            let visible = store.window(bounds, None).unwrap();
            if first_pixels.is_none() {
                first = start.elapsed().as_micros();
                first_pixels = Some(visible.clone());
            } else if level == 0 {
                assert!(first_pixels.as_ref().unwrap().data() == visible.data());
            }
            store.wait_for_build(None).unwrap();
            assert_eq!(store.index.lock().unwrap().finished, Some(true));
            visible
        } else {
            crate::image_cache::decode_page_bitmap(&png, level, n as u32, n as u32, None)
                .unwrap()
                .clone_rect(tiny_skia::IntRect::from_xywh(0, 0, 512, 512).unwrap())
                .unwrap()
        };
        if cold == 0 {
            cold = start.elapsed().as_micros();
        }
        for p in pixels.data().chunks_exact(4) {
            checksum = checksum.wrapping_mul(16777619)
                ^ u64::from(u32::from_le_bytes(p.try_into().unwrap()));
        }
    }
    let total = start.elapsed().as_micros();
    let stats = probe.snapshot();
    assert_eq!(stats.tile_png_reads + stats.image_png_reads, 1);
    let disk: u64 = CACHE
        .lock()
        .unwrap()
        .iter()
        .map(|e| e.2.index.lock().unwrap().disk_bytes)
        .sum();
    println!(
        "MIP {n} {first} {cold} {total} {} {disk} {checksum} {stats:?}",
        stats.inflations
    );
}

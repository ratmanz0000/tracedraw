//! The artwork in a CDR file keeps an inner shadow without private metadata.

use std::io::Cursor;
use std::process::Command;

use tracedraw_core::live::{Effect, MergeMode};
use tracedraw_core::{Color, Document, Fill, Rect, Shape, ShapeKind, Size, Vec2};

fn without_trace_metadata(bytes: &[u8]) -> Vec<u8> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).expect("CDR package");
    let mut standard = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for index in 0..archive.len() {
        let member = archive.by_index(index).expect("CDR member");
        if !member
            .name()
            .expect("CDR member name")
            .starts_with("tracedraw/")
        {
            standard
                .raw_copy_file(member)
                .expect("copy standard member");
        }
    }
    standard
        .finish()
        .expect("standard CDR package")
        .into_inner()
}

fn color_distance(a: &[u8], b: &[u8]) -> u64 {
    a.iter()
        .zip(b)
        .take(3)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum()
}

#[test]
fn cdr_inner_shadow_draws_without_private_metadata_and_opens_editable() {
    let mut doc = Document::new("Inner shadow circle", Size::new(80.0, 80.0));
    let mut circle = Shape::new(
        doc.ids_mut().shape(),
        ShapeKind::Ellipse {
            rect: Rect::new(20.0, 20.0, 60.0, 60.0),
            arc: None,
        },
    );
    circle.fill = Fill::Solid(Color::rgb8(238, 170, 34));
    circle.stroke = None;
    let shadow = |merge| Effect::InnerShadow {
        offset: Vec2::new(5.0, -3.0),
        color: Color::rgb8(60, 100, 230),
        opacity: 0.82,
        blur: 2.0,
        spread: 0.23,
        merge,
    };
    circle.effects.push(shadow(MergeMode::Multiply));
    doc.pages[0].layers[0].shapes.push(circle.clone());

    let dir = std::env::temp_dir().join(format!("tracedraw-inner-shadow-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("test directory");
    let native = dir.join("circle.tdraw");
    let cdr = dir.join("circle.cdr");
    tracedraw_io::save_native(&doc, &native).expect("native circle");
    let result = Command::new(env!("CARGO_BIN_EXE_tracedraw-cli"))
        .env("TRACEDRAW_CDR_VERSION", "24")
        .arg("convert")
        .arg(&native)
        .arg(&cdr)
        .output()
        .expect("convert to CDR");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let bytes = std::fs::read(&cdr).expect("written CDR");

    let (editable, _) = tracedraw_cdr::open_bytes(&bytes, "editable circle").expect("editable CDR");
    let [restored] = editable.pages[0].layers[0].shapes.as_slice() else {
        panic!("only the original circle should be restored");
    };
    assert!(matches!(
        restored.kind,
        ShapeKind::Ellipse { arc: None, .. }
    ));
    assert_eq!(restored.effects, circle.effects);

    let standard = without_trace_metadata(&bytes);
    let (artwork, _) =
        tracedraw_cdr::open_bytes(&standard, "standard circle").expect("standard CDR");
    let [vector, picture] = artwork.pages[0].layers[0].shapes.as_slice() else {
        panic!("the standard artwork should carry an editable circle and a shadow overlay");
    };
    assert!(matches!(vector.kind, ShapeKind::Ellipse { arc: None, .. }));
    assert!(matches!(picture.kind, ShapeKind::Bitmap { .. }));
    assert!(picture.effects.is_empty());

    let mut plain = doc.clone();
    plain.pages[0].layers[0].shapes[0].effects.clear();
    let mut normal = doc.clone();
    normal.pages[0].layers[0].shapes[0].effects = vec![shadow(MergeMode::Normal)];
    let render = |d: &Document| {
        tracedraw_render::render_page_image(d, d.pages[0].id, 101.6).expect("render page")
    };
    let (expected, plain, normal, actual) = (
        render(&doc),
        render(&plain),
        render(&normal),
        render(&artwork),
    );
    assert_eq!(
        (actual.width(), actual.height()),
        (expected.width(), expected.height())
    );
    let (mut count, mut to_expected, mut to_plain, mut to_normal) = (0, 0, 0, 0);
    for (((expected, plain), normal), actual) in expected
        .data()
        .chunks_exact(4)
        .zip(plain.data().chunks_exact(4))
        .zip(normal.data().chunks_exact(4))
        .zip(actual.data().chunks_exact(4))
    {
        // Compare only pixels clearly affected by the shadow and its merge
        // mode, not the white page or small edge sampling differences.
        if color_distance(expected, plain) > 50 && color_distance(expected, normal) > 30 {
            count += 1;
            to_expected += color_distance(actual, expected);
            to_plain += color_distance(actual, plain);
            to_normal += color_distance(actual, normal);
        }
    }
    assert!(
        count > 100,
        "the control shows a visible multiply shadow: {count}"
    );
    assert!(
        to_expected * 3 < to_plain,
        "the circle must not lose its shadow: {to_expected} vs {to_plain}"
    );
    assert!(
        to_expected * 3 < to_normal,
        "the shadow must keep its merge mode: {to_expected} vs {to_normal}"
    );
    assert_eq!(
        actual.pixel(90, 90),
        expected.pixel(90, 90),
        "the shadow stays inside the circle"
    );

    std::fs::remove_file(native).expect("remove test input");
    std::fs::remove_file(cdr).expect("remove test output");
    std::fs::remove_dir(dir).expect("remove test directory");
}

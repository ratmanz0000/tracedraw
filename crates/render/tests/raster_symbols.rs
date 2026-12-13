use tiny_skia::{Color, Pixmap};
use tracedraw_core::{
    symbols, Affine, Command, Document, Engine, Rect, Shape, ShapeId, ShapeKind, Size, Symbol,
};

fn bitmap(id: ShapeId, rect: Rect, rgb: [u8; 3]) -> Shape {
    let mut pixmap = Pixmap::new(4, 4).expect("bitmap");
    pixmap.fill(Color::from_rgba8(rgb[0], rgb[1], rgb[2], 255));
    let mut shape = Shape::new(
        id,
        ShapeKind::Bitmap {
            rect,
            width_px: 4,
            height_px: 4,
            png: pixmap.encode_png().expect("PNG").into(),
            fx: None,
        },
    );
    shape.stroke = None;
    shape
}

fn canvas(engine: &Engine) -> Pixmap {
    let doc = engine.document();
    tracedraw_render::render_page_image(doc, doc.pages[0].id, 25.4).expect("page image")
}

#[test]
fn replacing_a_raster_symbol_draws_the_target_at_both_instances() {
    let mut engine = Engine::new(Document::new("raster symbols", Size::new(50.0, 40.0)));
    let layer = engine.document().pages[0].layers[0].id;
    let red = [230, 30, 20];
    let blue = [20, 80, 230];
    for (name, rect, rgb) in [
        ("red", Rect::new(0.0, 0.0, 10.0, 10.0), red),
        ("blue", Rect::new(400.0, 300.0, 410.0, 310.0), blue),
    ] {
        engine
            .run(&Command::AddSymbol {
                symbol: Symbol {
                    name: name.into(),
                    shape: bitmap(ShapeId(0), rect, rgb),
                },
            })
            .expect("add symbol");
    }
    for (index, offset) in [(0, (10.0, 10.0)), (1, (-370.0, -290.0))] {
        let mut shape = Shape::new(engine.new_shape_id(), ShapeKind::SymbolInstance { index });
        shape.transform = Affine::translate(offset);
        shape.stroke = None;
        engine
            .run(&Command::AddShape { layer, shape })
            .expect("add instance");
    }
    let pixel = |pixmap: &Pixmap, x: u32| {
        let p = pixmap.pixel(x, 25).expect("pixel");
        [p.red(), p.green(), p.blue()]
    };
    let original = canvas(&engine);
    assert_eq!(pixel(&original, 15), red);
    assert_eq!(pixel(&original, 35), blue);

    engine
        .run(&Command::MergeSymbols { from: 0, to: 1 })
        .expect("merge");
    assert_eq!(engine.document().symbols.len(), 1);
    let merged = canvas(&engine);
    assert_eq!(pixel(&merged, 15), blue);
    assert_eq!(pixel(&merged, 35), blue);

    engine.undo().expect("undo merge");
    assert_eq!(canvas(&engine).data(), original.data());
}

#[test]
fn symbolizing_equal_rasters_keeps_the_canvas_pixels() {
    let mut engine = Engine::new(Document::new("similar rasters", Size::new(50.0, 40.0)));
    let layer = engine.document().pages[0].layers[0].id;
    let red = [230, 30, 20];
    let blue = [20, 80, 230];
    let mut ids = Vec::new();
    for (x, rgb) in [(5.0, red), (20.0, red), (35.0, blue)] {
        let id = engine.new_shape_id();
        let shape = bitmap(id, Rect::new(x, 10.0, x + 10.0, 20.0), rgb);
        engine
            .run(&Command::AddShape { layer, shape })
            .expect("add bitmap");
        ids.push(id);
    }
    let original = canvas(&engine);
    let doc = engine.document();
    let sample = doc.find_shape(ids[0]).expect("sample");
    let plan = symbols::plan_with_text(doc, &[sample]).expect("plan similarity");
    assert_eq!(plan.matches.len(), 2);
    let commands = symbols::commands(&plan, || engine.new_shape_id());
    engine
        .run_batch("Symbolize Similar", &commands)
        .expect("replace bitmaps");
    assert_eq!(engine.document().symbols.len(), 1);
    assert_eq!(canvas(&engine).data(), original.data());
    assert!(matches!(
        engine
            .document()
            .find_shape(ids[2])
            .expect("different bitmap")
            .kind,
        ShapeKind::Bitmap { .. }
    ));
}

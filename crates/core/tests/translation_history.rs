use tracedraw_core::{Affine, Command, Document, Engine, Rect, Shape, ShapeId, ShapeKind};

fn rectangle(id: ShapeId) -> Shape {
    Shape::new(
        id,
        ShapeKind::Rect {
            rect: Rect::new(1., 2., 20., 15.),
            radius: 0.,
            corners: None,
        },
    )
}

fn fixture() -> (Engine, ShapeId, ShapeId, ShapeId) {
    let mut doc = Document::default();
    let object = doc.ids_mut().shape();
    let group = doc.ids_mut().shape();
    let child = doc.ids_mut().shape();
    let mut container = Shape::new(
        group,
        ShapeKind::Group {
            children: vec![rectangle(child)],
        },
    );
    container.transform = Affine::rotate(0.3);
    doc.pages[0].layers[0]
        .shapes
        .extend([rectangle(object), container]);
    (Engine::new(doc), object, group, child)
}

fn translate(id: ShapeId, dx: f64) -> Command {
    Command::TransformShapes {
        shapes: vec![id],
        transform: Affine::translate((dx, -0.27)),
    }
}

fn fade(id: ShapeId) -> Command {
    Command::SetOpacity {
        shapes: vec![id],
        opacity: 0.42,
    }
}

#[test]
fn translations_interleaved_with_snapshots_roundtrip_exactly() {
    let (mut e, object, group, child) = fixture();
    let mut states = vec![e.document().clone()];
    for cmd in [
        translate(object, 0.1),
        translate(group, -3.7),
        fade(object),
        translate(child, 2.3),
        translate(group, 5.2),
        translate(object, -7.1),
    ] {
        e.run(&cmd).unwrap();
        assert_ne!(e.document(), states.last().unwrap());
        states.push(e.document().clone());
    }
    for _ in 0..3 {
        for expected in states.iter().rev().skip(1) {
            e.undo().unwrap();
            assert_eq!(e.document(), expected);
        }
        for expected in states.iter().skip(1) {
            e.redo().unwrap();
            assert_eq!(e.document(), expected);
        }
    }
}

#[test]
fn snapshots_held_by_renderers_do_not_follow_history() {
    let (mut e, object, group, _) = fixture();
    let before = e.document().clone();
    let first = e.shared_document();
    e.run(&translate(group, 3.2)).unwrap();
    let after = e.document().clone();
    let second = e.shared_document();
    e.undo().unwrap();
    assert_eq!(e.document(), &before);
    e.redo().unwrap();
    assert_eq!(e.document(), &after);
    e.run(&translate(object, -3.2)).unwrap();
    assert_eq!(first.as_ref(), &before);
    assert_eq!(second.as_ref(), &after);
}

#[test]
fn amended_translation_and_grouped_side_effects_form_one_step() {
    let (mut e, object, group, _) = fixture();
    let before = e.document().clone();
    let mark = e.begin_group();
    e.run(&translate(group, 2.5)).unwrap();
    e.amend(&fade(object)).unwrap();
    e.run(&translate(object, -1.5)).unwrap();
    e.end_group(mark, "Move");
    let after = e.document().clone();
    assert_eq!(e.undo_len(), 1);
    assert_eq!(e.undo().unwrap(), "Move");
    assert_eq!(e.document(), &before);
    assert_eq!(e.redo().unwrap(), "Move");
    assert_eq!(e.document(), &after);
}

#[test]
fn cancelled_preview_preserves_redo_but_committed_branch_replaces_it() {
    let (mut e, object, group, _) = fixture();
    e.set_max_history(1);
    e.run(&translate(group, 1.1)).unwrap();
    let base = e.document().clone();
    e.run(&translate(object, -2.3)).unwrap();
    let tip = e.document().clone();
    e.undo().unwrap();
    assert_eq!(e.document(), &base);
    assert!(e.undo().is_err());
    e.begin_preview();
    e.run(&translate(group, 3.5)).unwrap();
    e.withdraw_preview();
    assert_eq!(e.document(), &base);
    e.redo().unwrap();
    assert_eq!(e.document(), &tip);
    e.undo().unwrap();
    e.run(&translate(group, 0.8)).unwrap();
    assert!(e.redo().is_err());
    e.undo().unwrap();
    assert_eq!(e.document(), &base);
}

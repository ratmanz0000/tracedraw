//! Cancel canvas previews when the desktop stops delivering pointer events.

use crate::app::{App, Drag};
use egui::{Context, Event, PointerButton, RawInput};

pub(super) fn reset(app: &mut App, ctx: &Context, raw: &mut RawInput) {
    let Some(lost) = raw
        .events
        .iter()
        .rposition(|e| matches!(e, Event::WindowFocused(false)))
    else {
        return;
    };
    // Preserve a real release that already finished the gesture in this batch.
    let released = raw
        .events
        .iter()
        .take(lost)
        .rev()
        .find_map(|event| match event {
            Event::PointerButton {
                button: PointerButton::Primary,
                pressed,
                ..
            } => Some(!pressed),
            _ => None,
        });
    app.pan_inertia.stop();
    app.snap_mark.set(None);
    if released == Some(true) {
        return;
    }
    // egui clears held keys on focus loss, but pointer buttons can outlive
    // the window. Never synthesize a release that would commit a preview.
    ctx.stop_dragging();
    ctx.input_mut(|i| i.pointer = Default::default());
    if app.transforming()
        || matches!(
            app.drag,
            Drag::Move { .. } | Drag::Marquee { .. } | Drag::Lasso { .. }
        )
    {
        app.drag = Drag::None;
        app.drag_copy = false;
        app.end_drag_copies();
    }
    // Keep fresh clicks after a focus change in the same batch.
    let resume = raw
        .events
        .iter()
        .enumerate()
        .skip(lost)
        .find_map(|(index, event)| matches!(event, Event::WindowFocused(true)).then_some(index));
    let mut index = 0;
    raw.events.retain(|event| {
        let fresh = resume.is_some_and(|start| index >= start);
        index += 1;
        fresh || !matches!(event, Event::PointerButton { .. } | Event::PointerMoved(_))
    });
    if resume.is_none() {
        raw.events
            .push(Event::ModifiersChanged(egui::Modifiers::NONE));
    }
}

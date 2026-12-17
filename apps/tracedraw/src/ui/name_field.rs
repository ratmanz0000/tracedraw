//! A single-line name field with bidirectional display. The text edit
//! works on the original string so typing, the clipboard and undo all
//! use logical character indices.

use egui::text::{CCursor, CCursorRange, Galley, LayoutJob};
use egui::text_edit::{TextEditOutput, TextEditState};
use egui::text_selection::visuals::{paint_text_cursor, paint_text_selection};
use egui::{
    Align, Color32, Event, Id, ImeEvent, Key, Pos2, Rect, Response, TextEdit, Ui, UiBuilder,
};
use std::sync::Arc;
use tracedraw_text::SeenChar;

const NAME_MARGIN_X: i8 = 4;

pub(super) fn edit(ui: &mut Ui, text: &mut String, id: Id, width: f32) -> Response {
    edit_in(ui, text, id, width, None)
}

pub(crate) fn edit_at(ui: &mut Ui, rect: Rect, text: &mut String, id: Id) -> Response {
    edit_in(ui, text, id, rect.width(), Some(rect))
}

fn show(ui: &mut Ui, edit: TextEdit<'_>, rect: Option<Rect>) -> TextEditOutput {
    if let Some(rect) = rect {
        let edit = edit
            .vertical_align(Align::Center)
            .margin(egui::Margin::symmetric(NAME_MARGIN_X, 0))
            .min_size(rect.size());
        ui.scope_builder(
            UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::centered_and_justified(
                    egui::Direction::TopDown,
                )),
            |ui| edit.show(ui),
        )
        .inner
    } else {
        edit.show(ui)
    }
}

fn edit_in(ui: &mut Ui, text: &mut String, id: Id, width: f32, rect: Option<Rect>) -> Response {
    let mut seen = tracedraw_text::seen_chars(text);
    let focused = ui.memory(|m| m.has_focus(id));
    let incoming_rtl = focused && seen.is_none() && ui.input(|i| i.events.iter().any(rtl_input));
    if seen.is_none() && !incoming_rtl {
        return show(
            ui,
            TextEdit::singleline(text).id(id).desired_width(width),
            rect,
        )
        .response
        .response;
    }

    let color = ui
        .visuals()
        .override_text_color
        .unwrap_or_else(|| ui.visuals().widgets.inactive.text_color());
    let font = egui::FontSelection::default().resolve(ui.style());
    let layout = |ui: &Ui, seen: &[SeenChar]| {
        let job = shaped_job(seen, font.clone(), color);
        ui.fonts_mut(|f| f.layout_job(job))
    };

    let mut line = seen.as_ref().map(|chars| layout(ui, chars));
    let mut before = TextEditState::load(ui.ctx(), id).unwrap_or_default();
    let moved = match (&line, &seen) {
        (Some(line), Some(seen)) if focused => move_caret(ui, id, line, seen, &mut before),
        _ => false,
    };
    let old_range = before.cursor.char_range();
    let mut output = ui
        .scope(|ui| {
            let visuals = ui.visuals_mut();
            visuals.selection.bg_fill = Color32::TRANSPARENT;
            visuals.selection.stroke.color = Color32::TRANSPARENT;
            visuals.text_cursor.stroke.color = Color32::TRANSPARENT;
            visuals.ime_composition.active_underline_stroke.color = Color32::TRANSPARENT;
            visuals.ime_composition.inactive_underline_stroke.color = Color32::TRANSPARENT;
            let edit = TextEdit::singleline(text)
                .id(id)
                .desired_width(width)
                .margin(egui::Margin::symmetric(NAME_MARGIN_X, 2))
                .text_color(Color32::TRANSPARENT);
            show(ui, edit, rect)
        })
        .inner;

    if output.response.changed() || line.is_none() {
        seen = tracedraw_text::seen_chars(text);
        line = seen.as_ref().map(|chars| layout(ui, chars));
    }
    // Undo or deleting the RTL word can leave an entirely left-to-right name.
    let seen = seen.unwrap_or_else(|| {
        text.chars()
            .enumerate()
            .map(|(index, ch)| SeenChar {
                ch,
                index,
                rtl: false,
            })
            .collect()
    });
    let mut line = line.unwrap_or_else(|| layout(ui, &seen));
    let mut range = output.cursor_range.or(old_range);
    // Egui's text atom can be narrower than the whole edit field.
    let mut clip = output.text_clip_rect;
    clip.min.x = output.response.rect.left() + f32::from(NAME_MARGIN_X);
    clip.max.x = output.response.rect.right() - f32::from(NAME_MARGIN_X);
    let state_id = id.with("bidi");
    let mut display = ui
        .data(|d| d.get_temp::<DisplayState>(state_id))
        .unwrap_or_default();
    let rtl = tracedraw_text::begins_right_to_left(text);
    let display_range = focused.then_some(range).flatten();
    let position = display.position(&line, &seen, rtl, clip, output.galley_pos.y, display_range);

    let mut pointer_changed = false;
    if let Some(pointer) = output.response.interact_pointer_pos() {
        let x = pointer.x - position.x;
        let visual = line.cursor_from_pos(egui::vec2(x, 0.0)).index.0;
        let logical = logical_cursor(&seen, visual, x < caret_x(&line, visual));
        output.state.cursor.set_char_range(range);
        pointer_changed = output.state.cursor.pointer_interaction(
            ui,
            &output.response,
            logical,
            &output.galley,
            ui.ctx().is_being_dragged(id),
        );
        if pointer_changed {
            range = output.state.cursor.char_range();
            output.state.clone().store(ui.ctx(), id);
        }
    }

    let focused = output.response.has_focus();
    let display_range = focused.then_some(range).flatten();
    let position = if pointer_changed {
        display.position(&line, &seen, rtl, clip, output.galley_pos.y, display_range)
    } else {
        position
    };
    if moved
        || pointer_changed
        || range != old_range
        || output.response.changed()
        || output.response.gained_focus()
    {
        display.last_interaction = ui.input(|i| i.time);
    }
    ui.data_mut(|d| d.insert_temp(state_id, display));
    let painter = ui.painter_at(clip.expand(1.0));
    if focused {
        ui.painter().rect_stroke(
            output.response.rect.shrink(0.5),
            ui.style().visuals.widgets.active.corner_radius,
            ui.visuals().selection.stroke,
            egui::StrokeKind::Inside,
        );
        if let Some(range) = range {
            paint_selection(&mut line, ui.visuals(), &seen, range);
        }
    }
    painter.galley(position, Arc::clone(&line), color);
    if let Some(range) = display_range {
        let cursor = line
            .pos_from_cursor(CCursor::new(visual_cursor(&seen, range.primary)))
            .translate(position.to_vec2());
        if ui.input(|i| i.focused) {
            let now = ui.input(|i| i.time);
            paint_text_cursor(ui, &painter, cursor, now - display.last_interaction);
        }
        let to_global = ui
            .ctx()
            .layer_transform_to_global(ui.layer_id())
            .unwrap_or_default();
        ui.output_mut(|o| {
            if let Some(ime) = &mut o.ime {
                ime.cursor_rect = to_global * cursor;
            }
        });
    }
    output.response.response
}

/// The line of `seen` (its characters in the order they are seen) as the
/// text shaper takes it (#6476). The shaper lays a run of Hebrew or
/// Arabic letters out from right to left itself, so given in the order
/// seen the letters of each word were turned round a second time and read
/// mirrored. Each such letter goes in a section of its own, where it has
/// nothing to be turned round with: the galley's glyphs stand in the order
/// seen, one for each of `seen`, as the caret needs them. (A whole word
/// in typed order would come out right, but the shaper then gives its
/// galley more glyphs than letters, and the caret would miss.)
fn shaped_job(seen: &[SeenChar], font: egui::FontId, color: Color32) -> LayoutJob {
    use egui::epaint::text::{ByteIndex, LayoutSection, TextFormat};
    let mut job = LayoutJob::simple_singleline(String::new(), font.clone(), color);
    job.keep_trailing_whitespace = true;
    job.sections.clear();
    let format = TextFormat::simple(font, color);
    let mut i = 0;
    while i < seen.len() {
        let mut j = i + 1;
        if !tracedraw_text::right_to_left(seen[i].ch) {
            while j < seen.len() && !tracedraw_text::right_to_left(seen[j].ch) {
                j += 1;
            }
        }
        let start = job.text.len();
        job.text.extend(seen[i..j].iter().map(|c| c.ch));
        job.sections.push(LayoutSection {
            leading_space: 0.0,
            byte_range: ByteIndex(start)..ByteIndex(job.text.len()),
            format: format.clone(),
        });
        i = j;
    }
    job
}

fn rtl_input(event: &Event) -> bool {
    match event {
        Event::Text(s)
        | Event::Paste(s)
        | Event::Ime(ImeEvent::Commit(s) | ImeEvent::Preedit { text: s, .. }) => {
            tracedraw_text::seen_chars(s).is_some()
        }
        _ => false,
    }
}

/// At a direction change, a logical cursor can be displayed on either
/// side of the run. Keep the side of the letter used to place it there.
fn visual_cursor(seen: &[SeenChar], cursor: CCursor) -> usize {
    let index = cursor.index.0;
    let before = seen
        .iter()
        .position(|c| c.index == index)
        .map(|i| i + usize::from(seen[i].rtl));
    let after = index
        .checked_sub(1)
        .and_then(|index| seen.iter().position(|c| c.index == index))
        .map(|i| i + usize::from(!seen[i].rtl));
    if cursor.prefer_next_row {
        before.or(after).unwrap_or_default()
    } else {
        after.or(before).unwrap_or_default()
    }
}

fn logical_cursor(seen: &[SeenChar], visual: usize, toward_left: bool) -> CCursor {
    let left = visual
        .checked_sub(1)
        .and_then(|i| seen.get(i))
        .map(|c| (c, false));
    let right = seen.get(visual).map(|c| (c, true));
    let entry = if toward_left {
        left.or(right)
    } else {
        right.or(left)
    };
    if let Some((c, left_edge)) = entry {
        let before = left_edge != c.rtl;
        CCursor {
            index: (c.index + usize::from(!before)).into(),
            prefer_next_row: before,
        }
    } else {
        CCursor::default()
    }
}

fn caret_x(line: &Galley, visual: usize) -> f32 {
    line.pos_from_cursor(CCursor::new(visual)).min.x
}

fn move_caret(
    ui: &Ui,
    id: Id,
    line: &Galley,
    seen: &[SeenChar],
    state: &mut TextEditState,
) -> bool {
    let Some(mut range) = state.cursor.char_range() else {
        return false;
    };
    let os = ui.ctx().os();
    let mut moved = false;
    ui.input_mut(|input| {
        input.events.retain(|event| {
            let Event::Key {
                key: key @ (Key::ArrowLeft | Key::ArrowRight),
                modifiers,
                pressed: true,
                ..
            } = event
            else {
                return true;
            };
            let mut visual = CCursorRange::two(
                CCursor::new(visual_cursor(seen, range.secondary)),
                CCursor::new(visual_cursor(seen, range.primary)),
            );
            visual.on_key_press(os, line, modifiers, *key);
            range.primary = logical_cursor(seen, visual.primary.index.0, *key == Key::ArrowRight);
            if !modifiers.shift {
                range.secondary = range.primary;
            }
            moved = true;
            false
        });
    });
    if moved {
        state.cursor.set_char_range(Some(range));
        state.clone().store(ui.ctx(), id);
    }
    moved
}

fn paint_selection(
    line: &mut Arc<Galley>,
    visuals: &egui::Visuals,
    seen: &[SeenChar],
    range: CCursorRange,
) {
    let selected = range.as_sorted_char_range();
    let mut first = None;
    for (i, is_selected) in seen
        .iter()
        .map(|c| selected.contains(&c.index.into()))
        .chain(std::iter::once(false))
        .enumerate()
    {
        if is_selected {
            first.get_or_insert(i);
        } else if let Some(start) = first.take() {
            paint_text_selection(
                line,
                visuals,
                &CCursorRange::two(CCursor::new(start), CCursor::new(i)),
                None,
            );
        }
    }
}

#[derive(Clone, Copy, Default)]
struct DisplayState {
    scroll: f32,
    last_interaction: f64,
}

impl DisplayState {
    fn position(
        &mut self,
        line: &Galley,
        seen: &[SeenChar],
        rtl: bool,
        clip: Rect,
        y: f32,
        range: Option<CCursorRange>,
    ) -> Pos2 {
        let width = line.size().x;
        let available = clip.width();
        if width <= available {
            self.scroll = 0.0;
            return egui::pos2(
                if rtl {
                    clip.right() - width
                } else {
                    clip.left()
                },
                y,
            );
        }
        self.scroll = if let Some(range) = range {
            let caret = caret_x(line, visual_cursor(seen, range.primary));
            self.scroll.clamp(caret - available, caret)
        } else if rtl {
            width - available
        } else {
            0.0
        };
        self.scroll = self.scroll.clamp(0.0, width - available);
        egui::pos2(clip.left() - self.scroll, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Modifiers, PointerButton, RawInput};

    const TYPED: &str = "אני רוצה";
    const SHOWN: &str = "הצור ינא";

    /// The letters of a Hebrew name read right to left on the screen: the
    /// galley's glyphs, from left to right, are the name as it is seen
    /// (#6476). The shaper turned the letters of each word round a second
    /// time, so they read mirrored while the words ran right to left.
    #[test]
    fn hebrew_letters_are_laid_out_in_the_order_they_are_seen() {
        let ctx = crate::theme::ui_context();
        // The glyphs that show, from left to right.
        let seen_on_screen = |job: LayoutJob| {
            let mut got = String::new();
            let mut out = ctx.run_ui(RawInput::default(), |ui| {
                let galley = ui.fonts_mut(|f| f.layout_job(job.clone()));
                let mut glyphs: Vec<_> = galley.rows[0]
                    .glyphs
                    .iter()
                    .filter(|g| g.advance_width > 0.0)
                    .collect();
                glyphs.sort_by(|a, b| a.pos.x.total_cmp(&b.pos.x));
                got = glyphs.iter().map(|g| g.chr).collect();
            });
            out.textures_delta.clear();
            got
        };
        let font = egui::FontId::proportional(14.0);
        for text in [TYPED, "אני 2026 רוצה.tdraw", "(שלום) עולם"] {
            let seen = tracedraw_text::seen_chars(text).unwrap();
            let want: String = seen.iter().map(|c| c.ch).collect();
            if text == TYPED {
                assert_eq!(want, SHOWN);
            }
            // The edit field: one glyph for each character seen, as the
            // caret counts them.
            let job = shaped_job(&seen, font.clone(), Color32::WHITE);
            let mut count = 0;
            let mut out = ctx.run_ui(RawInput::default(), |ui| {
                count = ui.fonts_mut(|f| f.layout_job(job.clone())).rows[0]
                    .glyphs
                    .len();
            });
            out.textures_delta.clear();
            assert_eq!(count, seen.len(), "{text}");
            assert_eq!(seen_on_screen(job), want, "{text}");
            // A label, as the dialog's list of files shows names.
            let label = tracedraw_text::seen_word_order(text).unwrap();
            let job = LayoutJob::simple_singleline(label, font.clone(), Color32::WHITE);
            assert_eq!(seen_on_screen(job), want, "{text}");
        }
    }

    #[test]
    fn mixed_name_carets_map_back_to_their_visual_edges() {
        let text = "אני 2026 רוצה.tdraw";
        let seen = tracedraw_text::seen_chars(text).unwrap();
        let shown: String = seen.iter().map(|c| c.ch).collect();
        assert_eq!(shown, "tdraw.הצור 2026 ינא");
        for i in 0..=seen.len() {
            for side in [false, true] {
                assert_eq!(visual_cursor(&seen, logical_cursor(&seen, i, side)), i);
            }
        }
    }

    #[test]
    fn hebrew_name_field_moves_the_caret_and_preserves_typed_order() {
        let ctx = crate::theme::ui_context();
        let id = Id::new("rtl_name_input_test");
        let mut text = String::new();
        let field = Rect::from_min_size(egui::pos2(8.0, 8.0), egui::vec2(300.0, 24.0));
        let frame = |text: &mut String, events| {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(450.0, 160.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    edit_at(ui, field, text, id);
                },
            );
            out.textures_delta.clear();
            out
        };
        frame(&mut text, vec![]);
        ctx.memory_mut(|m| m.request_focus(id));
        frame(&mut text, vec![]);
        frame(&mut text, vec![Event::Text("אני ".into())]);
        let out = frame(&mut text, vec![Event::Text("רוצה".into())]);
        let visible = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t)
                    if t.fallback_color != Color32::TRANSPARENT && t.galley.text() == SHOWN =>
                {
                    Some(t)
                }
                _ => None,
            })
            .expect("the focused field displays the Hebrew phrase right to left");
        assert_eq!(text, TYPED);
        let right = visible.pos.x + visible.galley.size().x;
        let field_right = ctx.read_response(id).unwrap().rect.right();
        assert!((right - (field_right - f32::from(NAME_MARGIN_X))).abs() < 1.0);

        let cursor = |ctx: &egui::Context| {
            TextEditState::load(ctx, id)
                .unwrap()
                .cursor
                .char_range()
                .unwrap()
                .primary
                .index
                .0
        };
        assert_eq!(cursor(&ctx), TYPED.chars().count());
        // The first letter is on the right; clicking just before it inserts
        // at the beginning of the original string.
        let press = visible.pos + egui::vec2(visible.galley.size().x - 0.25, 6.0);
        let button = |pressed| Event::PointerButton {
            pos: press,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        frame(&mut text, vec![Event::PointerMoved(press), button(true)]);
        frame(&mut text, vec![button(false)]);
        assert_eq!(cursor(&ctx), 0);
        frame(
            &mut text,
            vec![Event::Key {
                key: Key::ArrowLeft,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
        assert_eq!(cursor(&ctx), 1);
        frame(&mut text, vec![Event::Text("ב".into())]);
        assert_eq!(text, "אבני רוצה");
    }
}

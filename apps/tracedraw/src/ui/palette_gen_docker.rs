//! The Palette Generator panel (#4564): a base colour and a harmony rule
//! give a palette of 3 to 10 colours; colours can be locked and the rest
//! generated again (Generate, or Space over the panel); the whole palette
//! or one colour can be moved in hue, saturation and lightness; the
//! palette goes onto the selection, into the document palette, into the
//! Palettes list, into colour styles, to a file or to the clipboard as
//! hex; saved palettes form a gallery with names, tags and collections.
//! The work is in `palette_gen.rs`.

use crate::app::App;
use crate::i18n::tr;
use crate::palette_gen::{filtered, from_hsl, to_hsl, Rule, MAX_COLORS, MIN_COLORS};
use crate::ui::btn_icons::{Ib, IconUi};
use crate::ui::docker_form::{row, section};
use crate::ui::tips::{keyed, RichTip};
use egui::{Color32, Sense, Stroke, Ui, Vec2};
use tracedraw_core::Color;

/// The colour models a palette can be handed to the drawing in.
const MODELS: [&str; 5] = ["RGB", "CMYK", "HSB", "HSL", "Lab"];

fn c32(c: Color) -> Color32 {
    let [r, g, b] = c.to_rgb8();
    Color32::from_rgb(r, g, b)
}

/// A strip of swatches, `h` high, filling the width.
fn strip(ui: &mut Ui, colors: &[Color], h: f32) -> egui::Response {
    let w = crate::ui::docker_form::fit_w(ui, f32::INFINITY);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
    let n = colors.len().max(1) as f32;
    for (i, c) in colors.iter().enumerate() {
        let x0 = rect.left() + rect.width() * i as f32 / n;
        let x1 = rect.left() + rect.width() * (i + 1) as f32 / n;
        let r = egui::Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x1, rect.bottom()));
        ui.painter().rect_filled(r, 0.0, c32(*c));
    }
    ui.painter().rect_stroke(
        rect,
        2.0,
        Stroke::new(1.0, crate::theme::Tokens::control_border()),
        egui::StrokeKind::Inside,
    );
    resp
}

pub fn palette_generator(app: &mut App, ui: &mut Ui) {
    crate::ui::docker_form::begin_page(ui);
    crate::ui::docker_form::fit_sliders(ui);
    let mut g = std::mem::take(&mut app.palette_gen);
    let mut import = false;

    section(ui, Some(&tr("palgen.rules")));
    row(ui, &tr("palgen.base"), |ui| {
        if crate::ui::color_picker::color_button(ui, &mut g.base) {
            g.regenerate();
        }
    });
    row(ui, &tr("palgen.rule"), |ui| {
        crate::ui::keynav::ComboBox::from_id_salt("palgen_rule")
            .selected_text(tr(g.rule.key()))
            .width(crate::ui::docker_form::fit_w(ui, 170.0))
            .show_ui(ui, |ui| {
                for r in Rule::ALL {
                    if ui
                        .selectable_label(g.rule == r, tr(r.key()))
                        .rich_tip(keyed(r.key()))
                        .clicked()
                    {
                        g.rule = r;
                        g.regenerate();
                    }
                }
            })
            .response
            .rich_tip(keyed("palgen.rule"));
    });
    row(ui, &tr("palgen.count"), |ui| {
        let mut n = g.count as u32;
        if ui
            .add(egui::Slider::new(&mut n, MIN_COLORS as u32..=MAX_COLORS as u32))
            .rich_tip(keyed("palgen.count"))
            .changed()
        {
            g.count = n as usize;
            g.regenerate();
        }
    });

    // The palette: a swatch per colour, a lock under each; a click picks
    // the colour for its own sliders.
    section(ui, Some(&tr("palgen.palette")));
    let w = crate::ui::docker_form::fit_w(ui, f32::INFINITY);
    let n = g.colors.len().max(1);
    let cell = ((w - 2.0 * (n as f32 - 1.0)) / n as f32).max(14.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        for i in 0..g.colors.len() {
            ui.vertical(|ui| {
                ui.set_width(cell);
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(cell, 40.0), Sense::click());
                ui.painter().rect_filled(rect, 3.0, c32(g.colors[i]));
                let edge = if i == g.current {
                    Stroke::new(2.0, ui.visuals().selection.stroke.color)
                } else {
                    Stroke::new(1.0, crate::theme::Tokens::control_border())
                };
                ui.painter().rect_stroke(rect, 3.0, edge, egui::StrokeKind::Inside);
                let hex = g.colors[i].to_hex();
                if resp.rich_tip(format!("{hex}\n{}", tr("palgen.swatch_desc"))).clicked() {
                    g.current = i;
                }
                if let Some(lock) = g.locked.get_mut(i) {
                    ui.itoggle(lock, "palgen.lock").rich_tip(keyed("palgen.lock"));
                }
            });
        }
    });
    let hovered = ui.ui_contains_pointer();
    let space = hovered
        && !ui.ctx().egui_wants_keyboard_input()
        && ui.input(|i| i.key_pressed(egui::Key::Space));
    if crate::ui::docker_form::wide_button(ui, "palgen.generate", true, &keyed("palgen.generate")) || space {
        g.shuffle();
    }

    // One colour alone.
    if let Some(c) = g.colors.get(g.current).copied() {
        section(ui, Some(&tr("palgen.this_color")));
        let (mut h, mut s, mut l) = to_hsl(c);
        s *= 100.0;
        l *= 100.0;
        let mut changed = false;
        row(ui, &tr("palgen.hue"), |ui| {
            changed |= ui
                .add(egui::Slider::new(&mut h, 0.0..=359.9).suffix("°"))
                .rich_tip(keyed("palgen.hue"))
                .changed();
        });
        row(ui, &tr("palgen.saturation"), |ui| {
            changed |= ui
                .add(egui::Slider::new(&mut s, 0.0..=100.0).suffix(" %"))
                .rich_tip(keyed("palgen.saturation"))
                .changed();
        });
        row(ui, &tr("palgen.lightness"), |ui| {
            changed |= ui
                .add(egui::Slider::new(&mut l, 0.0..=100.0).suffix(" %"))
                .rich_tip(keyed("palgen.lightness"))
                .changed();
        });
        row(ui, &tr("palgen.color"), |ui| {
            let mut c2 = c;
            if crate::ui::color_picker::color_button(ui, &mut c2) {
                g.colors[g.current] = c2;
            }
        });
        if changed {
            g.colors[g.current] = from_hsl(h, s / 100.0, l / 100.0);
        }
    }

    // The whole palette together: the slider gives the change from where
    // the drag started, so the harmony stays.
    section(ui, Some(&tr("palgen.whole")));
    let id = ui.id().with("palgen_whole");
    let mut shift: [f64; 3] = ui.data(|d| d.get_temp(id)).unwrap_or([0.0; 3]);
    let old = shift;
    for (k, (key, range, unit)) in [
        ("palgen.hue_shift", 180.0, "°"),
        ("palgen.saturation_shift", 100.0, " %"),
        ("palgen.lightness_shift", 100.0, " %"),
    ]
    .into_iter()
    .enumerate()
    {
        row(ui, &tr(key), |ui| {
            ui.add(egui::Slider::new(&mut shift[k], -range..=range).suffix(unit))
                .rich_tip(keyed(key));
        });
    }
    if shift != old {
        g.adjust_all(shift[0] - old[0], (shift[1] - old[1]) / 100.0, (shift[2] - old[2]) / 100.0);
    }
    if !ui.input(|i| i.pointer.any_down()) {
        shift = [0.0; 3];
    }
    ui.data_mut(|d| d.insert_temp(id, shift));

    // Into the drawing.
    section(ui, Some(&tr("palgen.use")));
    row(ui, &tr("palgen.model"), |ui| {
        crate::ui::keynav::ComboBox::from_id_salt("palgen_model")
            .selected_text(g.model)
            .width(crate::ui::docker_form::fit_w(ui, 120.0))
            .show_ui(ui, |ui| {
                for m in MODELS {
                    if ui.selectable_label(g.model == m, m).clicked() {
                        g.model = m;
                    }
                }
            })
            .response
            .rich_tip(keyed("palgen.model"));
    });
    let out = g.output();
    let any = !app.selection.is_empty();
    if crate::ui::docker_form::wide_button(ui, "palgen.apply_selection", any, &keyed("palgen.apply_selection")) {
        app.apply_palette_to_selection(&out);
    }
    ui.horizontal_wrapped(|ui| {
        if ui.add(Ib::new("palgen.to_document")).rich_tip(keyed("palgen.to_document")).clicked() {
            app.palette_to_document(&out);
        }
        if ui.add(Ib::new("palgen.add_palette")).rich_tip(keyed("palgen.add_palette")).clicked() {
            let name = if g.name.trim().is_empty() { tr("palgen.default_name") } else { g.name.trim().to_string() };
            app.palette_as_user_palette(&name, &out);
        }
        if ui.add(Ib::new("palgen.as_styles")).rich_tip(keyed("palgen.as_styles")).clicked() {
            app.palette_as_color_styles(&g.name, &out);
        }
        if ui.add(Ib::new("palgen.export")).rich_tip(keyed("palgen.export")).clicked() {
            app.export_generated_palette(&g.name, &out);
        }
        if ui.add(Ib::new("palgen.import")).rich_tip(keyed("palgen.import")).clicked() {
            import = true;
        }
        if ui.add(Ib::new("palgen.copy_hex")).rich_tip(keyed("palgen.copy_hex")).clicked() {
            ui.ctx().copy_text(g.hex_list());
        }
    });
    row(ui, &tr("palgen.hex"), |ui| {
        ui.add(
            egui::TextEdit::singleline(&mut g.hex_text)
                .hint_text("#264653 #2a9d8f …")
                .desired_width(crate::ui::docker_form::fit_w(ui, 150.0)),
        )
        .rich_tip(keyed("palgen.hex"));
        let ok = !g.hex_text.trim().is_empty();
        if ui
            .add_enabled(ok, Ib::new("palgen.load_hex"))
            .rich_tip(keyed("palgen.load_hex"))
            .rich_disabled_tip(keyed("palgen.load_hex"))
            .clicked()
        {
            let text = g.hex_text.clone();
            if !g.load_hex(&text) {
                app.status = tr("status.palette_no_hex");
            }
        }
    });

    // The gallery.
    section(ui, Some(&tr("palgen.gallery")));
    row(ui, &tr("palgen.name"), |ui| {
        ui.add(egui::TextEdit::singleline(&mut g.name).desired_width(crate::ui::docker_form::fit_w(ui, 150.0)))
            .rich_tip(keyed("palgen.name"));
    });
    row(ui, &tr("palgen.tags"), |ui| {
        ui.add(egui::TextEdit::singleline(&mut g.tags).desired_width(crate::ui::docker_form::fit_w(ui, 150.0)))
            .rich_tip(keyed("palgen.tags"));
    });
    row(ui, &tr("palgen.collection"), |ui| {
        ui.add(
            egui::TextEdit::singleline(&mut g.collection).desired_width(crate::ui::docker_form::fit_w(ui, 150.0)),
        )
        .rich_tip(keyed("palgen.collection"));
    });
    if crate::ui::docker_form::wide_button(ui, "palgen.save", true, &keyed("palgen.save")) {
        app.save_generated_palette(&g);
    }
    if app.settings.saved_palettes.is_empty() {
        ui.label(
            egui::RichText::new(tr("palgen.gallery_empty"))
                .small()
                .color(crate::theme::Tokens::text_dim()),
        );
    } else {
        row(ui, &tr("palgen.filter"), |ui| {
            ui.add(
                egui::TextEdit::singleline(&mut g.filter)
                    .desired_width(crate::ui::docker_form::fit_w(ui, 150.0)),
            )
            .rich_tip(keyed("palgen.filter"));
        });
        let shown: Vec<(usize, crate::palette_gen::SavedPalette)> = filtered(&app.settings.saved_palettes, &g.filter)
            .into_iter()
            .map(|(i, p)| (i, p.clone()))
            .collect();
        let mut gone = None;
        for (i, p) in shown {
            ui.add_space(4.0);
            let mut title = p.name.clone();
            if !p.collection.is_empty() {
                title = format!("{title} · {}", p.collection);
            }
            ui.label(egui::RichText::new(title).strong());
            if !p.tags.is_empty() {
                ui.label(
                    egui::RichText::new(p.tags.join(", "))
                        .small()
                        .color(crate::theme::Tokens::text_dim()),
                );
            }
            if strip(ui, &p.colors, 18.0).rich_tip(keyed("palgen.load")).clicked() {
                g.load(&p.colors);
                g.name = p.name.clone();
                g.tags = p.tags.join(", ");
                g.collection = p.collection.clone();
            }
            ui.horizontal(|ui| {
                if ui.add(Ib::new("palgen.load")).rich_tip(keyed("palgen.load")).clicked() {
                    g.load(&p.colors);
                    g.name = p.name.clone();
                    g.tags = p.tags.join(", ");
                    g.collection = p.collection.clone();
                }
                if ui
                    .add_enabled(any, Ib::new("palgen.apply"))
                    .rich_tip(keyed("palgen.apply"))
                    .rich_disabled_tip(keyed("palgen.apply"))
                    .clicked()
                {
                    app.apply_palette_to_selection(&p.colors);
                }
                if ui.add(Ib::new("palgen.delete")).rich_tip(keyed("palgen.delete")).clicked() {
                    gone = Some(i);
                }
            });
        }
        if let Some(i) = gone {
            if i < app.settings.saved_palettes.len() {
                app.settings.saved_palettes.remove(i);
            }
        }
    }
    app.palette_gen = g;
    if import {
        app.import_palette_file();
    }
    crate::ui::docker_form::end_page(ui);
}

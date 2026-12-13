//! Native controls for one installed plugin panel.

use std::collections::HashMap;

use egui::{Grid, ScrollArea, TextEdit, Ui};
use serde_json::{Map, Value, json};

use super::plugin_panel::{Control, Panel};

/// Owned by the host, per plugin. Closing a tab does not discard edits.
#[derive(Debug, Clone)]
pub struct PanelSession {
    pub panel: Panel,
    selected: HashMap<String, usize>,
}

impl PanelSession {
    /// Atomically apply a callback's partial value update.
    pub fn update(&mut self, changes: &Value) -> Result<(), &'static str> {
        let changes = changes
            .as_object()
            .ok_or("panel update must be an object")?;
        let mut next = self.panel.clone();
        for (key, change) in changes {
            let mut applied = false;
            for c in &mut next.controls {
                match c {
                    Control::Text { id, value, .. } if id == key => {
                        *value = change.as_str().ok_or("expected text")?.to_owned();
                    }
                    Control::Number { id, value, .. } if id == key => {
                        *value = change.as_f64().ok_or("expected number")?;
                    }
                    Control::Toggle { id, value, .. } if id == key => {
                        *value = change.as_bool().ok_or("expected boolean")?;
                    }
                    Control::Choice { id, value, .. } if id == key => {
                        *value = change
                            .as_u64()
                            .and_then(|v| usize::try_from(v).ok())
                            .ok_or("expected option index")?;
                    }
                    Control::Table { id, rows, .. } if id == key => {
                        *rows = serde_json::from_value(change.clone())
                            .map_err(|_| "expected table rows")?;
                    }
                    _ => continue,
                }
                applied = true;
                break;
            }
            if !applied {
                return Err("unknown or read-only panel control");
            }
        }
        next.validate()?;
        self.panel = next;
        Ok(())
    }

    pub fn new(panel: Panel) -> Self {
        Self {
            panel,
            selected: HashMap::new(),
        }
    }

    /// Draw controls without evaluating JavaScript. A button returns one event.
    pub fn show(&mut self, ui: &mut Ui) -> Option<Value> {
        let mut pressed = None;
        for (index, control) in self.panel.controls.iter_mut().enumerate() {
            ui.push_id(index, |ui| match control {
                Control::Label { text } => {
                    ui.label(text.as_str());
                }
                Control::Text { label, value, .. } => {
                    ui.label(label.as_str());
                    ui.add(
                        TextEdit::singleline(value)
                            .char_limit(1024)
                            .desired_width(f32::INFINITY),
                    );
                }
                Control::Number { label, value, .. } => {
                    ui.horizontal(|ui| {
                        ui.label(label.as_str());
                        ui.add(egui::DragValue::new(value));
                    });
                }
                Control::Toggle { label, value, .. } => {
                    ui.checkbox(value, label.as_str());
                }
                Control::Choice {
                    label,
                    options,
                    value,
                    ..
                } => {
                    ui.label(label.as_str());
                    egui::ComboBox::from_id_salt("choice")
                        .selected_text(options.get(*value).map_or("", String::as_str))
                        .show_ui(ui, |ui| {
                            for (i, option) in options.iter().enumerate() {
                                ui.selectable_value(value, i, option);
                            }
                        });
                }
                Control::Table {
                    id,
                    label,
                    columns,
                    rows,
                } => {
                    ui.label(label.as_str());
                    ScrollArea::both().max_height(180.0).show(ui, |ui| {
                        Grid::new("table").striped(true).show(ui, |ui| {
                            ui.label("");
                            for col in columns.iter() {
                                ui.strong(&col.title);
                            }
                            ui.end_row();
                            for (i, row) in rows.iter_mut().enumerate() {
                                let selected = self.selected.get(id) == Some(&i);
                                if ui.selectable_label(selected, (i + 1).to_string()).clicked() {
                                    self.selected.insert(id.clone(), i);
                                }
                                for (col, cell) in columns.iter().zip(row) {
                                    if col.editable {
                                        ui.add_sized(
                                            [120.0, ui.spacing().interact_size.y],
                                            TextEdit::singleline(cell)
                                                .char_limit(1024)
                                                .desired_width(120.0),
                                        );
                                    } else {
                                        ui.label(cell.as_str());
                                    }
                                }
                                ui.end_row();
                            }
                        });
                    });
                }
                Control::Button { id, label } => {
                    if ui
                        .add_sized(
                            [ui.available_width(), 26.0],
                            egui::Button::new(label.as_str()),
                        )
                        .clicked()
                    {
                        pressed = Some(id.clone());
                    }
                }
            });
        }
        pressed.map(|id| json!({"button": id, "values": self.values()}))
    }

    pub fn toggles(&self) -> Value {
        Value::Object(self.panel.controls.iter().filter_map(|control| match control {
            Control::Toggle { id, value, .. } => Some((id.clone(), Value::Bool(*value))),
            _ => None,
        }).collect())
    }

    pub fn values(&self) -> Map<String, Value> {
        self.panel
            .controls
            .iter()
            .filter_map(|c| {
                let (id, value) = match c {
                    Control::Text { id, value, .. } => (id, json!(value)),
                    Control::Number { id, value, .. } => (id, json!(value)),
                    Control::Toggle { id, value, .. } => (id, json!(value)),
                    Control::Choice { id, value, .. } => (id, json!(value)),
                    Control::Table { id, rows, .. } => (
                        id,
                        json!({
                            "rows": rows,
                            "selected": self.selected.get(id).filter(|i| **i < rows.len()),
                        }),
                    ),
                    Control::Label { .. } | Control::Button { .. } => return None,
                };
                Some((id.clone(), value))
            })
            .collect()
    }
}

//! Declarative plugin panel schema. No window or JavaScript state is stored here.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

const MAX_CONTROLS: usize = 64;
const MAX_COLUMNS: usize = 16;
const MAX_ROWS: usize = 1_000;
const MAX_TEXT_BYTES: usize = 4_096;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Panel {
    pub title: String,
    pub controls: Vec<Control>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Control {
    Label {
        text: String,
    },
    Text {
        id: String,
        label: String,
        #[serde(default)]
        value: String,
    },
    Number {
        id: String,
        label: String,
        #[serde(default)]
        value: f64,
    },
    Toggle {
        id: String,
        label: String,
        #[serde(default)]
        value: bool,
    },
    Choice {
        id: String,
        label: String,
        options: Vec<String>,
        #[serde(default)]
        value: usize,
    },
    Table {
        id: String,
        label: String,
        columns: Vec<Column>,
        #[serde(default)]
        rows: Vec<Vec<String>>,
    },
    Button {
        id: String,
        label: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Column {
    pub title: String,
    #[serde(default)]
    pub editable: bool,
}

impl Panel {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.title.trim().is_empty() || !bounded(&self.title) {
            return Err("invalid panel title");
        }
        if self.controls.is_empty() || self.controls.len() > MAX_CONTROLS {
            return Err("invalid number of controls");
        }
        let mut ids = HashSet::new();
        for control in &self.controls {
            let (id, label) = match control {
                Control::Label { text } if bounded(text) => continue,
                Control::Text { id, label, value } if bounded(value) => (id, label),
                Control::Number { id, label, value } if value.is_finite() => (id, label),
                Control::Toggle { id, label, .. } | Control::Button { id, label } => (id, label),
                Control::Choice {
                    id,
                    label,
                    options,
                    value,
                } if options.len() <= MAX_CONTROLS
                    && *value < options.len()
                    && options.iter().all(|s| bounded(s)) =>
                {
                    (id, label)
                }
                Control::Table {
                    id,
                    label,
                    columns,
                    rows,
                } if !columns.is_empty()
                    && columns.len() <= MAX_COLUMNS
                    && columns.iter().all(|c| bounded(&c.title))
                    && valid_rows(rows, columns.len()) =>
                {
                    (id, label)
                }
                _ => return Err("invalid panel control data"),
            };
            if id.is_empty()
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                || !ids.insert(id)
                || !bounded(label)
            {
                return Err("invalid label or duplicate/invalid control id");
            }
        }
        Ok(())
    }
}

fn bounded(s: &str) -> bool {
    s.len() <= MAX_TEXT_BYTES
}

pub fn valid_rows(rows: &[Vec<String>], columns: usize) -> bool {
    rows.len() <= MAX_ROWS
        && rows
            .iter()
            .all(|row| row.len() == columns && row.iter().all(|s| bounded(s)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_declarative_controls() {
        let source = r#"{"title":"Marks","controls":[
            {"type":"label","text":"Place a mark"},
            {"type":"text","id":"name","label":"Name"},
            {"type":"number","id":"x","label":"X"},
            {"type":"toggle","id":"preview","label":"Preview","value":true},
            {"type":"choice","id":"mode","label":"Mode","options":["Add","Replace"]},
            {"type":"table","id":"marks","label":"Marks","columns":[{"title":"Name","editable":true}],"rows":[["One"]]},
            {"type":"button","id":"place","label":"Place"}]}"#;
        let panel: Panel = serde_json::from_str(source).unwrap();
        assert_eq!(panel.validate(), Ok(()));
        let mut duplicate = panel.clone();
        duplicate.controls.push(Control::Button {
            id: "x".into(),
            label: "Duplicate".into(),
        });
        assert!(duplicate.validate().is_err());
        let mut wrong_width = panel;
        if let Control::Table { rows, .. } = &mut wrong_width.controls[5] {
            rows.push(vec![]);
        }
        assert!(wrong_width.validate().is_err());
    }
}

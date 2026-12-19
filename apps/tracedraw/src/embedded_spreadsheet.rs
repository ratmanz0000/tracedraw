//! Replace a presentation of an embedded workbook with an editable range.
//! A cached picture does not identify the range that produced it.

use crate::app::App;
use crate::ui::tips::RichTip;
use crate::i18n::{tr, trf};
use tracedraw_core::{document::ShapeKind, geometry::Point, Command, PageId, ShapeId};

#[derive(Debug, Clone, PartialEq)]
pub struct Recovery {
    shape: ShapeId,
    source: Option<std::path::PathBuf>,
    linked: bool,
    pending: Option<(String, tracedraw_core::SharedBytes)>,
    instance: u64,
    page: PageId,
    sheets: Vec<String>,
    selected: Option<usize>,
    range: String,
    error: Option<String>,
}

#[cfg(test)]
impl Recovery {
    pub(crate) fn sample(app: &App) -> Self {
        Self {
            shape: ShapeId(0),
            source: None,
            linked: false,
            pending: None,
            instance: app.engine.instance(),
            page: app.page,
            sheets: vec!["First".into(), "Second".into()],
            selected: Some(1),
            range: "A1:D7".into(),
            error: None,
        }
    }
}

impl App {
    /// Wait for confirmation before allocating an object or changing history.
    pub(crate) fn choose_workbook_preview(
        &mut self,
        name: String,
        bytes: Vec<u8>,
        sheets: Vec<String>,
        source: Option<std::path::PathBuf>,
    ) {
        self.dialog = crate::ui::dialogs::Dialog::EmbeddedSpreadsheet(Box::new(Recovery {
            shape: ShapeId(0),
            source,
            linked: false,
            pending: Some((name, bytes.into())),
            instance: self.engine.instance(),
            page: self.page,
            sheets,
            selected: Some(0),
            range: String::new(),
            error: None,
        }));
    }

    /// The selected presentation of an embedded XLSX, not a recovered table.
    pub fn selected_embedded_spreadsheet(&self) -> Option<ShapeId> {
        let id = self.selected_embedded()?;
        self.embedded_workbook(id).map(|_| id)
    }

    fn embedded_workbook(&self, shape: ShapeId) -> Option<&tracedraw_core::SharedBytes> {
        let file = self.embedded_file(shape)?;
        let name = file.name.rsplit_once('.')?.1;
        let target = self.doc().find_shape(shape)?;
        (name.eq_ignore_ascii_case("xlsx") && !matches!(target.kind, ShapeKind::Table(_)))
            .then_some(&file.data)
    }

    pub fn open_embedded_spreadsheet_recovery(&mut self, shape: ShapeId) {
        let Some(workbook) = self.embedded_workbook(shape) else {
            return;
        };
        match tracedraw_io::xlsx::worksheet_names(workbook) {
            Ok(sheets) => {
                let selected = (sheets.len() == 1).then_some(0);
                self.dialog = crate::ui::dialogs::Dialog::EmbeddedSpreadsheet(Box::new(Recovery {
                    shape,
                    source: None,
                    linked: false,
                    pending: None,
                    instance: self.engine.instance(),
                    page: self.page,
                    sheets,
                    selected,
                    range: String::new(),
                    error: None,
                }));
            }
            Err(error) => self.status = trf("status.embedded_spreadsheet_error", &[("e", &error)]),
        }
    }

    /// Replace the presentation in one undo step, keeping its shape ID,
    /// transform, and the original embedded workbook in document metadata.
    fn recover_embedded_spreadsheet(
        &mut self,
        shape: ShapeId,
        worksheet: &str,
        range: &str,
    ) -> Result<(), String> {
        let workbook = self
            .embedded_workbook(shape)
            .ok_or_else(|| "the workbook or its presentation is no longer available".to_owned())?;
        if self.locked_ids().contains(&shape) {
            return Err("the object is locked".into());
        }
        let bounds = self
            .doc()
            .find_shape(shape)
            .ok_or_else(|| "the presentation is no longer available".to_owned())?
            .local_bounds();
        let top_left = Point::new(bounds.x0, bounds.y1);
        if !top_left.is_finite() {
            return Err("the presentation has no usable bounds".into());
        }
        let table = match crate::spreadsheet_import::formatted_table(
            workbook, Some(worksheet), range, top_left, Some(bounds.size()),
        ) {
            Some(table) => table,
            None => {
                let rows = tracedraw_io::xlsx::read_range(workbook, worksheet, range)?;
                crate::spreadsheet_import::table_of(&rows, top_left, 10.0)
            }
        };
        self.engine
            .run_with_label(
                &Command::SetShapeKind {
                    shape,
                    kind: ShapeKind::Table(table),
                },
                "Recover Embedded Table",
            )
            .map_err(|e| e.to_string())?;
        self.select(vec![shape]);
        self.status = tr("status.embedded_spreadsheet_restored");
        Ok(())
    }
}

pub fn dialog(app: &mut App, ctx: &egui::Context, st: &mut Recovery, close: &mut bool) {
    if st.instance != app.engine.instance() || st.page != app.page {
        *close = true;
        return;
    }
    let mut recover = false;
    let insert = st.pending.is_some();
    let title = if insert {
        "menu.object.insert_object_embed"
    } else {
        "menu.object.embedded_recover_table"
    };
    crate::ui::dialogs::window(ctx, tr(title)).show(ctx, |ui| {
        ui.set_min_width(360.0);
        if let Some((name, _)) = &st.pending {
            ui.strong(name.as_str());
            if let Some(path) = &st.source {
                ui.checkbox(&mut st.linked, tr("dialog.xlsx_link"));
                ui.label(path.display().to_string());
            }
            ui.label(tr("dialog.xlsx_insert_note"));
        } else {
            ui.label(tr("dialog.embedded_spreadsheet_note"));
        }
        ui.horizontal(|ui| {
            let label = tr("dialog.embedded_spreadsheet_sheet");
            ui.label(&label);
            let current = st.selected.and_then(|i| st.sheets.get(i));
            crate::ui::keynav::ComboBox::from_id_salt("embedded_sheet")
                .selected_text(current.unwrap_or(&label))
                .show_ui(ui, |ui| {
                    for (i, sheet) in st.sheets.iter().enumerate() {
                        if ui
                            .selectable_value(&mut st.selected, Some(i), sheet)
                            .changed()
                        {
                            st.error = None;
                        }
                    }
                }).response.rich_tip(tr("dialog.embedded_spreadsheet_sheet"));
        });
        ui.horizontal(|ui| {
            ui.label(tr("dialog.embedded_spreadsheet_range"));
            if ui
                .add(
                    egui::TextEdit::singleline(&mut st.range)
                        .char_limit(32)
                        .hint_text(if insert {
                            tr("dialog.xlsx_used_area")
                        } else {
                            String::new()
                        }),
                )
                .rich_tip(tr("dialog.embedded_spreadsheet_range"))
            .changed()
            {
                st.error = None;
            }
        });
        if let Some(error) = &st.error {
            ui.label(trf(
                if insert {
                    "status.xlsx_insert_error"
                } else {
                    "status.embedded_spreadsheet_error"
                },
                &[("e", error)],
            ));
        }
        let ready = st.selected.is_some() && (insert || !st.range.trim().is_empty());
        if ready {
            recover = crate::ui::dialogs::ok_cancel(ui, close);
        } else if ui.button(tr("dialog.cancel")).clicked() {
            *close = true;
        }
    });
    if recover {
        let Some(worksheet) = st.selected.and_then(|i| st.sheets.get(i)) else {
            *close = false;
            return;
        };
        let result = if let Some((name, bytes)) = &st.pending {
            app.insert_workbook(
                name,
                bytes.clone(),
                worksheet,
                st.range.trim(),
                st.source.as_deref().filter(|_| st.linked),
            )
            .map(|_| ())
        } else {
            app.recover_embedded_spreadsheet(st.shape, worksheet, st.range.trim())
        };
        if let Err(error) = result {
            st.error = Some(error);
            *close = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_embedded_workbook_replaces_its_preview_and_keeps_the_source() {
        let mut app = App::headless();
        let values = vec![vec!["Я 7 10".into(), "00042".into(), "Why?".into()]];
        let workbook =
            tracedraw_io::xlsx::write_rows_with_text_columns(&values, &[], &[1]).expect("workbook");
        let sheets = tracedraw_io::xlsx::worksheet_names(&workbook).expect("sheet names");
        let sheet = sheets.first().expect("one sheet");
        let id = app
            .embed_file_bytes("cells.xlsx", workbook.clone())
            .expect("embedded object");
        assert_eq!(app.selected_embedded_spreadsheet(), Some(id));
        assert!(app.recover_embedded_spreadsheet(id, sheet, "A0").is_err());
        assert!(matches!(
            app.doc().find_shape(id).expect("preview").kind,
            ShapeKind::Group { .. }
        ));
        app.recover_embedded_spreadsheet(id, sheet, "A1:D2")
            .expect("valid recovery");
        let ShapeKind::Table(table) = &app.doc().find_shape(id).expect("same object").kind else {
            panic!("expected an editable table");
        };
        assert_eq!(
            table.text_rows(),
            vec![vec!["Я 7 10", "00042", "Why?", ""], vec!["", "", "", ""]]
        );
        assert_eq!(table.cells.len(), 8);
        assert_eq!(
            &app.embedded_file(id).expect("source workbook").data[..],
            workbook.as_slice()
        );
        assert_eq!(app.selected_embedded_spreadsheet(), None);
        app.undo();
        assert!(matches!(
            app.doc().find_shape(id).expect("restored preview").kind,
            ShapeKind::Group { .. }
        ));
        assert_eq!(app.selected_embedded_spreadsheet(), Some(id));
    }
}

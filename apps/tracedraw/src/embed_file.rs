//! Embed File keeps the original bytes on a group. XLSX workbooks show
//! a worksheet preview and other files show a file name box. A double
//! click opens the attachment in its system editor. Saving there updates
//! the attachment and its generated workbook preview together.

pub(crate) mod workbook;

use std::path::{Path, PathBuf};

use tracedraw_core::{Color, Command, EmbeddedFile, Fill, Point, Rect, Shape, ShapeId, ShapeKind};

use crate::app::App;
use crate::i18n::{tr, trf};

/// The largest file kept inside a drawing, bytes.
pub const MAX_EMBEDDED: usize = 64 * 1024 * 1024;

/// The size of the object that shows an embedded file, mm.
const BOX_W: f64 = 50.0;
const BOX_H: f64 = 20.0;

/// An embedded file out for editing: where it was written and when it
/// last changed, watched until the object or the file is gone.
#[derive(Debug, Clone)]
pub struct EmbeddedOut {
    pub shape: ShapeId,
    linked: bool,
    instance: u64,
    pub path: PathBuf,
    pub modified: Option<std::time::SystemTime>,
}

fn workbook_source(path: &Path) -> Option<PathBuf> {
    if crate::files::WEB || cfg!(target_os = "android") || !path.is_absolute() {
        return None;
    }
    path.is_file().then(|| path.to_owned())
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// A file name that is safe to write: the last part of `name` with the
/// characters file systems refuse left out.
fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let s: String = base
        .chars()
        .filter(|c| !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') && !c.is_control())
        .collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() {
        "file".into()
    } else {
        s
    }
}

impl App {
    fn workbook_children(
        &mut self,
        mut view: tracedraw_io::xlsx::Preview,
        id: ShapeId,
        center: Point,
    ) -> Vec<Shape> {
        let drawings = std::mem::take(&mut view.drawings);
        let table = workbook::table(view, center);
        let mut children = Vec::with_capacity(drawings.len() + 1);
        let mut pictures = Vec::new();
        for d in drawings {
            let x = table.col_x(d.col as u32) + d.offset.0;
            let y = table.row_top(d.row as u32) - d.offset.1;
            let (right, bottom) = if let Some((r, c, dx, dy)) = d.end {
                (table.col_x(c as u32) + dx, table.row_top(r as u32) - dy)
            } else if let Some((w, h)) = d.size {
                (x + w, y - h)
            } else {
                continue;
            };
            if right <= x || bottom >= y {
                continue;
            }
            let mut picture = Shape::new(
                self.engine.new_shape_id(),
                ShapeKind::Bitmap {
                    rect: Rect::new(x, bottom, right, y),
                    width_px: d.width,
                    height_px: d.height,
                    png: d.png.into(),
                    fx: None,
                },
            );
            picture.stroke = None;
            picture.fill = Fill::None;
            picture.data.push(("xlsx.drawing".into(), "1".into()));
            pictures.push(picture);
        }
        let mut child = Shape::new(id, ShapeKind::Table(table));
        child.fill = Fill::None;
        child.stroke = None;
        children.push(child);
        children.extend(pictures);
        children
    }

    /// Insert Object > Embed File: pick any file and keep it inside the
    /// drawing.
    pub fn embed_file(&mut self) {
        crate::files::Dialog::new().pick_file(self, |app, path| match crate::files::read(&path) {
            Ok(bytes) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file".into());
                if bytes.len() <= MAX_EMBEDDED
                    && name
                        .rsplit_once('.')
                        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("xlsx"))
                {
                    if let Ok(sheets) = tracedraw_io::xlsx::worksheet_names(&bytes) {
                        if !sheets.is_empty() {
                            app.choose_workbook_preview(
                                name,
                                bytes,
                                sheets,
                                workbook_source(&path),
                            );
                            return;
                        }
                    }
                }
                app.embed_file_bytes(&name, bytes);
            }
            Err(e) => app.status = e.to_string(),
        });
    }

    fn attachment_children(
        &mut self,
        name: &str,
        bytes: &[u8],
        rect_id: ShapeId,
        c: Point,
    ) -> Vec<Shape> {
        if let Some(view) = name
            .rsplit_once('.')
            .filter(|(_, ext)| ext.eq_ignore_ascii_case("xlsx"))
            .and_then(|_| tracedraw_io::xlsx::preview(bytes).ok())
        {
            self.workbook_children(view, rect_id, c)
        } else {
            let text_id = self.engine.new_shape_id();
            let mut frame = Shape::new(
                rect_id,
                ShapeKind::Rect {
                    rect: Rect::new(
                        c.x - BOX_W / 2.0,
                        c.y - BOX_H / 2.0,
                        c.x + BOX_W / 2.0,
                        c.y + BOX_H / 2.0,
                    ),
                    radius: 2.0,
                    corners: None,
                },
            );
            frame.fill = Fill::Solid(Color::rgb8(237, 242, 250));
            let size_pt = 11.0;
            let mut label = Shape::new(
                text_id,
                ShapeKind::Text {
                    spans: vec![tracedraw_core::TextSpan::new(name, "Inter", size_pt)],
                    origin: Point::new(c.x, c.y - size_pt / 72.0 * 25.4 * 0.35),
                    frame: None,
                    align: tracedraw_core::TextAlign::Center,
                    para: Default::default(),
                    on_path: None,
                },
            );
            label.fill = Fill::Solid(Color::BLACK);
            label.stroke = None;
            vec![frame, label]
        }
    }

    /// Keep the file `name` with bytes `bytes` inside the drawing, shown
    /// by a new object at the middle of the view (one undo step); the
    /// object comes selected.
    pub fn embed_file_bytes(&mut self, name: &str, bytes: Vec<u8>) -> Option<ShapeId> {
        if bytes.len() > MAX_EMBEDDED {
            self.status = trf("status.embed_too_big", &[("name", name)]);
            return None;
        }
        self.add_attachment(name, bytes.into(), None, None)
    }

    pub(crate) fn paste_workbook_file(&mut self, path: &Path) -> bool {
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xlsx"))
        {
            return false;
        }
        let Ok(bytes) = crate::files::read(path) else {
            return false;
        };
        if bytes.len() > MAX_EMBEDDED {
            return false;
        }
        let Ok(sheets) = tracedraw_io::xlsx::worksheet_names(&bytes) else {
            return false;
        };
        if sheets.is_empty() {
            return false;
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.choose_workbook_preview(name, bytes, sheets, workbook_source(path));
        true
    }

    pub(crate) fn insert_workbook(
        &mut self,
        name: &str,
        bytes: tracedraw_core::SharedBytes,
        sheet: &str,
        address: &str,
        source: Option<&Path>,
    ) -> Result<ShapeId, String> {
        let view = tracedraw_io::xlsx::preview_selection(&bytes, Some(sheet), address)?;
        let clipped = view.clipped;
        let link = source
            .map(|path| tracedraw_io::xlsx::link_key().map(|key| (key, path.to_owned())))
            .transpose()?;
        let id = self
            .add_attachment(
                name,
                bytes,
                Some((view, sheet, address)),
                link.as_ref().map(|(key, _)| key.as_str()),
            )
            .ok_or_else(|| self.status.clone())?;
        if let Some(pair) = link {
            self.settings.workbook_links.push(pair);
        }
        if clipped {
            self.status = tr("status.xlsx_clipped");
        }
        Ok(id)
    }

    fn add_attachment(
        &mut self,
        name: &str,
        bytes: tracedraw_core::SharedBytes,
        selection: Option<(tracedraw_io::xlsx::Preview, &str, &str)>,
        link: Option<&str>,
    ) -> Option<ShapeId> {
        let layer = self.active_layer()?;
        let c = self.view_center();
        let c = if c.is_finite() { c } else { Point::ORIGIN };
        let id = self.engine.new_shape_id();
        let rect_id = self.engine.new_shape_id();
        let children = if let Some((view, sheet, address)) = selection {
            let mut children = self.workbook_children(view, rect_id, c);
            if let Some(child) = children.first_mut() {
                child.data.push(("xlsx.sheet".into(), sheet.into()));
                child.data.push(("xlsx.range".into(), address.into()));
            }
            children
        } else {
            self.attachment_children(name, &bytes, rect_id, c)
        };
        let mut group = Shape::new(id, ShapeKind::Group { children });
        if let Some(key) = link {
            group.data.push(("xlsx.link".into(), key.into()));
        }
        group.fill = Fill::None;
        group.stroke = None;
        group.name = Some(name.to_string());
        let mut metadata = self.doc().metadata.clone();
        metadata.embedded_files.push(EmbeddedFile {
            shape: id,
            name: name.to_string(),
            data: bytes,
        });
        let cmds = [
            Command::AddShape {
                layer,
                shape: group,
            },
            Command::SetMetadata { metadata },
        ];
        match self.engine.run_batch("Embed File", &cmds) {
            Ok(_) => {
                self.select(vec![id]);
                self.status = trf("status.embedded_file", &[("name", name)]);
                Some(id)
            }
            Err(e) => {
                self.status = e.to_string();
                None
            }
        }
    }

    /// The embedded file object `id` shows, when it shows one.
    pub fn embedded_file(&self, id: ShapeId) -> Option<&EmbeddedFile> {
        self.doc().metadata.embedded_file(id)
    }

    /// The selected object that shows an embedded file.
    pub fn selected_embedded(&self) -> Option<ShapeId> {
        match self.selection.as_slice() {
            [id] if self.embedded_file(*id).is_some() => Some(*id),
            _ => None,
        }
    }

    /// Open the file object `id` keeps with the system's program for its
    /// kind; false when it keeps none. Saving it there brings the new
    /// file in (`watch_embedded_files`).
    pub fn open_embedded(&mut self, id: ShapeId) -> bool {
        let Some(f) = self.embedded_file(id).cloned() else {
            return false;
        };
        if crate::files::WEB {
            self.status = tr("status.not_in_browser");
            return true;
        }
        if let Some(path) = self.workbook_path(id) {
            self.status = match open(path) {
                Ok(()) => trf("status.embedded_opened", &[("name", &f.name)]),
                Err(e) => e,
            };
            return true;
        }
        let path = match self.write_embedded(&f) {
            Ok(p) => p,
            Err(e) => {
                self.status = e;
                return true;
            }
        };
        self.embedded_out.retain(|o| o.shape != id);
        self.embedded_out.push(EmbeddedOut {
            shape: id,
            linked: false,
            instance: self.engine.instance(),
            path: path.clone(),
            modified: modified(&path),
        });
        self.status = match open(&path) {
            Ok(()) => trf("status.embedded_opened", &[("name", &f.name)]),
            Err(e) => e,
        };
        true
    }

    fn write_embedded(&self, f: &EmbeddedFile) -> Result<PathBuf, String> {
        #[cfg(not(target_arch = "wasm32"))]
        let dir = crate::settings::work_dir("tracedraw-embedded");
        #[cfg(target_arch = "wasm32")]
        let dir = PathBuf::from("tracedraw-embedded");
        let dir = dir.join(f.shape.0.to_string());
        let path = dir.join(safe_name(&f.name));
        std::fs::create_dir_all(&dir)
            .and_then(|_| std::fs::write(&path, &f.data[..]))
            .map_err(|e| e.to_string())?;
        Ok(path)
    }

    /// Embedded File > Save As: write the file object `id` keeps where
    /// the user picks.
    pub fn save_embedded_as(&mut self, id: ShapeId) {
        let Some(f) = self.embedded_file(id).cloned() else {
            return;
        };
        let data: Vec<u8> = f.data.clone().into();
        crate::files::Dialog::new()
            .set_file_name(safe_name(&f.name))
            .save_bytes(self, data);
    }

    pub(crate) fn unlink_workbook(&mut self, id: ShapeId) {
        if let Some(shape) = self.doc().find_shape(id) {
            let mut data = shape.data.clone();
            data.retain(|(k, _)| k != "xlsx.link");
            self.run(Command::SetObjectData { shape: id, data });
        }
    }

    /// Resolve only links explicitly registered on this installation.
    pub(crate) fn workbook_path(&self, id: ShapeId) -> Option<&Path> {
        let (_, key) = self
            .doc()
            .find_shape(id)?
            .data
            .iter()
            .find(|(k, _)| k == "xlsx.link")?;
        self.settings
            .workbook_links
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, p)| p.as_path())
    }

    pub fn watch_embedded_files(&mut self) {
        let mut out = std::mem::take(&mut self.embedded_out);
        out.retain(|o| {
            o.instance == self.engine.instance()
                && self.embedded_file(o.shape).is_some()
                && if o.linked {
                    self.workbook_path(o.shape) == Some(o.path.as_path())
                } else {
                    self.workbook_path(o.shape).is_none() && o.path.exists()
                }
        });
        if !self.settings.workbook_links.is_empty() {
            for f in &self.doc().metadata.embedded_files {
                if let Some(path) = self.workbook_path(f.shape) {
                    if !out.iter().any(|o| o.shape == f.shape) {
                        out.push(EmbeddedOut {
                            shape: f.shape,
                            path: path.to_owned(),
                            modified: None,
                            linked: true,
                            instance: self.engine.instance(),
                        });
                    }
                }
            }
        }
        for o in &mut out {
            let now = modified(&o.path);
            if now.is_none() {
                o.modified = None;
                continue;
            }
            if now == o.modified {
                continue;
            }
            use std::io::Read;
            let Ok(file) = std::fs::File::open(&o.path) else {
                continue;
            };
            if file
                .metadata()
                .is_ok_and(|meta| meta.len() > MAX_EMBEDDED as u64)
            {
                o.modified = now;
                continue;
            }
            let mut bytes = Vec::new();
            if file
                .take(MAX_EMBEDDED as u64 + 1)
                .read_to_end(&mut bytes)
                .is_err()
                || bytes.len() > MAX_EMBEDDED
            {
                continue;
            };
            o.modified = now;
            if !self.embedded_file(o.shape).is_some_and(|f| f.data == bytes) {
                self.update_embedded(o.shape, bytes);
            }
        }
        self.embedded_out = out;
    }

    /// Object `id` keeps `bytes` as its file from now on (one undo step);
    /// false when it keeps no file or the bytes are the same.
    pub fn update_embedded(&mut self, id: ShapeId, bytes: Vec<u8>) -> bool {
        let mut metadata = self.doc().metadata.clone();
        let Some(f) = metadata.embedded_files.iter_mut().find(|f| f.shape == id) else {
            return false;
        };
        if f.data == bytes {
            return false;
        }
        let name = f.name.clone();
        let mut commands = Vec::new();
        let mut clipped = false;
        // Only refresh a table with generated overlays. A recovered range is a
        // top-level table and must not be overwritten with the first sheet.
        let preview = self.doc().find_shape(id).and_then(|shape| {
            let ShapeKind::Group { children } = &shape.kind else {
                return None;
            };
            if children
                .iter()
                .skip(1)
                .any(|s| !s.data.iter().any(|(k, _)| k == "xlsx.drawing"))
            {
                return None;
            };
            let child = children.first()?;
            let ShapeKind::Table(table) = &child.kind else {
                return None;
            };
            Some((
                child.id,
                child.transform,
                table.rect.center(),
                child.data.clone(),
            ))
        });
        if let Some((child, transform, center, data)) = preview {
            if name
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("xlsx"))
            {
                let field =
                    |key: &str| data.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
                let selection = tracedraw_io::xlsx::preview_selection(
                    &bytes,
                    field("xlsx.sheet"),
                    field("xlsx.range").unwrap_or_default(),
                );
                let view = match selection {
                    Ok(view) => view,
                    Err(error) => {
                        // Never silently switch to another sheet on a rename or partial save.
                        self.status = trf("status.xlsx_insert_error", &[("e", &error)]);
                        return false;
                    }
                };
                clipped = view.clipped;
                let mut children = self.workbook_children(view, child, center);
                for item in &mut children {
                    item.transform = transform;
                }
                if let Some(next) = children.first_mut() {
                    next.data = data;
                }
                commands.push(Command::SetShapeKind {
                    shape: id,
                    kind: ShapeKind::Group { children },
                });
            }
        }
        f.data = bytes.into();
        commands.push(Command::SetMetadata { metadata });
        match self.engine.run_batch("Update Embedded File", &commands) {
            Ok(_) => {
                self.status = if clipped {
                    tr("status.xlsx_clipped")
                } else {
                    trf("status.embedded_updated", &[("name", &name)])
                };
                true
            }
            Err(e) => {
                self.status = e.to_string();
                false
            }
        }
    }
}

#[cfg(not(test))]
fn open(path: &Path) -> Result<(), String> {
    crate::export::open_with_system(path)
}

/// Tests open nothing.
#[cfg(test)]
fn open(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_cells_can_be_pasted_as_a_workbook() {
        let mut app = App::headless();
        app.settings.paste_cells_as_workbook = true;
        app.paste_from(crate::clipboard::ClipboardContent {
            text: Some("City\tValue\r\nParis\t12\r\n".into()),
            ..Default::default()
        });
        let file = app.embedded_file(app.selected_embedded().unwrap()).unwrap();
        assert_eq!(
            tracedraw_io::xlsx::read_rows(&file.data).unwrap()[1][0],
            "Paris"
        );
    }

    #[test]
    fn linked_source_reconnects_and_unlink_keeps_the_snapshot() {
        let mut app = App::headless();
        let file =
            std::env::temp_dir().join(format!("{}.xlsx", tracedraw_io::xlsx::link_key().unwrap()));
        let book = |v: &str| tracedraw_io::xlsx::write_rows(&[vec![v.into()]], &[]).unwrap();
        let original = book("original");
        let updated = book("updated");
        std::fs::write(&file, &original).unwrap();
        app.paste_from(crate::clipboard::ClipboardContent {
            files: vec![file.clone()],
            ..Default::default()
        });
        assert!(matches!(
            app.dialog,
            crate::ui::dialogs::Dialog::EmbeddedSpreadsheet(_)
        ));
        assert!(app.doc().metadata.embedded_files.is_empty());
        let sheet = tracedraw_io::xlsx::worksheet_names(&original)
            .unwrap()
            .remove(0);
        let id = app
            .insert_workbook("file.xlsx", original.into(), &sheet, "", Some(&file))
            .unwrap();
        let native = file.with_extension("tdraw");
        tracedraw_io::save_native(app.doc(), &native).unwrap();
        let saved = tracedraw_io::load_native(&native).unwrap();
        assert_eq!(
            saved.find_shape(id).unwrap().data,
            app.doc().find_shape(id).unwrap().data
        );
        let links = std::mem::take(&mut app.settings.workbook_links);
        assert!(app.workbook_path(id).is_none());
        app.settings.workbook_links = links;
        std::fs::write(&file, &updated).unwrap();
        app.watch_embedded_files();
        assert_eq!(app.embedded_file(id).unwrap().data, updated);
        std::fs::remove_file(&file).unwrap();
        std::fs::remove_file(native).unwrap();
        app.watch_embedded_files();
        assert_eq!(app.embedded_file(id).unwrap().data, updated);
        app.unlink_workbook(id);
        app.watch_embedded_files();
        assert!(app.embedded_out.is_empty());
        assert!(app.workbook_path(id).is_none());
        assert_eq!(app.embedded_file(id).unwrap().data, updated);
    }

    #[test]
    fn chosen_sheet_range_survives_refresh_and_bad_input_does_not_insert() {
        let mut app = App::headless();
        let book = |value: &str| {
            tracedraw_io::xlsx::write_rows(&[vec!["Skip".into(), value.into()]], &[]).unwrap()
        };
        let bytes = book("One");
        let sheet = tracedraw_io::xlsx::worksheet_names(&bytes)
            .unwrap()
            .remove(0);
        let count = app.doc().metadata.embedded_files.len();
        assert!(app
            .insert_workbook("range.xlsx", bytes.clone().into(), &sheet, "A0", None)
            .is_err());
        assert_eq!(app.doc().metadata.embedded_files.len(), count);
        let id = app
            .insert_workbook("range.xlsx", bytes.into(), &sheet, "B1:C1", None)
            .unwrap();
        let check = |app: &App, expected: &str| {
            let ShapeKind::Group { children } = &app.doc().find_shape(id).unwrap().kind else {
                panic!()
            };
            let ShapeKind::Table(t) = &children[0].kind else {
                panic!()
            };
            assert_eq!(t.text_rows(), vec![vec![expected, ""]]);
        };
        check(&app, "One");
        assert!(app.update_embedded(id, book("Two")));
        check(&app, "Two");
        app.undo();
        check(&app, "One");
    }

    #[test]
    fn embedded_xlsx_preview_updates_and_undo_restores_the_workbook() {
        tracedraw_text::install();
        let mut app = App::headless();
        let book = |text: &str| {
            tracedraw_io::xlsx::write_rows(
                &[
                    vec![text.into(), "Qty".into()],
                    vec!["Item".into(), "42".into()],
                ],
                &[],
            )
            .unwrap()
        };
        let original = book("Name");
        let id = app
            .embed_file_bytes("prices.XLSX", original.clone())
            .unwrap();
        let check = |app: &App, text: &str| {
            let ShapeKind::Group { children } = &app.doc().find_shape(id).unwrap().kind else {
                panic!()
            };
            let ShapeKind::Table(t) = &children[0].kind else {
                panic!()
            };
            assert_eq!(t.text_rows(), vec![vec![text, "Qty"], vec!["Item", "42"]]);
            assert!(t.rect.width() > 0.0 && t.rect.height() > 0.0);
        };
        check(&app, "Name");
        let center = app.doc().find_shape(id).unwrap().local_bounds().center();
        let options = tracedraw_render::RenderOptions {
            width: 560,
            height: 240,
            view: tracedraw_render::ViewTransform {
                zoom: 16.0,
                origin_x: 280.0 - 16.0 * center.x,
                origin_y: 120.0 + 16.0 * center.y,
                stretch_y: 1.0,
            },
            ..Default::default()
        };
        let render =
            |app: &App| tracedraw_render::render_page(app.doc(), app.page, &options).unwrap();
        let before = render(&app);
        if let Some(path) = std::env::var_os("TRACEDRAW_XLSX_PREVIEW_PNG") {
            before.save_png(path).unwrap();
        }
        assert_eq!(app.selected_embedded_spreadsheet(), Some(id));
        assert!(app.update_embedded(id, book("Changed")));
        check(&app, "Changed");
        assert!(render(&app).data() != before.data());
        app.undo();
        check(&app, "Name");
        assert_eq!(
            &app.embedded_file(id).unwrap().data[..],
            original.as_slice()
        );
        app.undo();
        assert!(app.doc().find_shape(id).is_none());
        let bad = app.embed_file_bytes("broken.xlsx", vec![0, 1]).unwrap();
        assert!(matches!(&app.doc().find_shape(bad).unwrap().kind,
            ShapeKind::Group { children } if children.len() == 2));
    }

    #[test]
    fn an_embedded_file_is_kept_opened_and_saved_back() {
        let mut app = App::headless();
        let id = app
            .embed_file_bytes("notes.txt", b"first".to_vec())
            .expect("embedded");
        assert_eq!(app.selection, vec![id]);
        assert_eq!(app.selected_embedded(), Some(id));
        assert_eq!(&app.embedded_file(id).expect("file").data[..], b"first");
        assert!(app.open_embedded(id));
        let path = app.embedded_out[0].path.clone();
        assert_eq!(std::fs::read(&path).expect("written"), b"first");
        assert!(app.update_embedded(id, b"second".to_vec()));
        assert_eq!(&app.embedded_file(id).expect("file").data[..], b"second");
        app.undo();
        assert_eq!(&app.embedded_file(id).expect("file").data[..], b"first");
        app.undo();
        assert!(app.embedded_file(id).is_none());
        assert!(app.doc().find_shape(id).is_none());
        let _ = std::fs::remove_dir_all(path.parent().expect("dir"));
    }

    #[test]
    fn embedded_files_are_written_under_a_safe_name() {
        assert_eq!(safe_name("../a:b?.xlsx"), "ab.xlsx");
        assert_eq!(safe_name("C:\\x\\Report.docx"), "Report.docx");
        assert_eq!(safe_name("..."), "file");
    }
}

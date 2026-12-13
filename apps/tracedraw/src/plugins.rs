//! Plugins (#1802): scripts that add commands to Tools > Plugins. A
//! plugin is a JavaScript file that defines `TraceDrawPlugin` (see
//! `docs/behavior/plugins.md`), written against the same object model as
//! the Scripts panel. Plugins are installed from a file or from the
//! Scripts panel, kept in the preferences, and turned on or off, edited
//! or removed in the Plugin Manager.

use crate::app::App;
use crate::i18n::{tr, trf};
use crate::scripting::{self, Plugin};
use crate::ui::btn_icons::IconUi;

/// What Tools > Plugins > New Plugin puts in the Scripts panel.
pub const TEMPLATE: &str = r#"// A plugin adds its commands to Tools > Plugins.
// Edit it, then click "Install as Plugin".
const TraceDrawPlugin = {
  name: 'My Plugin',
  description: 'What the plugin does.',
  version: '1.0',
  commands: [
    {
      name: 'Box with a lid',
      run() {
        // Lengths in millimetres, y upwards (see Help > Scripts).
        const box = ActiveLayer.CreateRectangle(40, 40, 80, 60);
        const lid = ActiveLayer.CreateRectangle(40, 100, 80, 20, 4);
        lid.Fill.ApplyUniformFill(Color.RGB(230, 120, 40));
        print('Made a box and its lid');
      },
    },
    {
      name: 'Count objects',
      run() {
        print('Objects on the page: ' + ActivePage.Shapes.Count);
      },
    },
  ],
};
"#;

/// The command key of a plugin's command, for its menu row and the
/// keyboard shortcuts of Options > Customization (#3519). Dots would end
/// the key's last part early (see `i18n::tr`).
pub fn command_key(plugin: &str, command: &str) -> String {
    format!(
        "menu.plugin_command.{}|{}",
        plugin.replace('.', " "),
        command.replace('.', " ")
    )
}

/// A plugin command's name and plugin, from its key.
pub fn command_name(key: &str) -> Option<(String, String)> {
    let rest = key.strip_prefix("menu.plugin_command.")?;
    let (plugin, command) = rest.split_once('|')?;
    Some((command.to_string(), plugin.to_string()))
}

/// Stable identity of an installed plugin panel across layout restores.
/// Session-only state. Points stay in page millimeters; the painter
/// projects them again every frame so pan and zoom never move the anchors.
pub(crate) struct CanvasTool {
    plugin: String,
    index: usize,
    drawing: Option<u64>,
    page: tracedraw_core::PageId,
    pointer_label: String,
    pointer_formatter: Option<scripting::PointerFormatter>,
    points: Vec<tracedraw_core::Point>,
    markers: Vec<(tracedraw_core::Point, String, egui::Color32)>,
    complete: bool,
    slot: Option<usize>,
    slots: std::collections::BTreeMap<usize, (tracedraw_core::Point, String, egui::Color32)>,
    previous_panel: Option<crate::panel_view::PanelSession>,
}

impl CanvasTool {
    fn event_points(&self) -> serde_json::Value {
        let point = |p: &tracedraw_core::Point| serde_json::json!({"x": p.x, "y": p.y});
        if let Some((&last, _)) = self.slots.last_key_value() {
            return serde_json::Value::Array((0..=last).map(|i| self.slots.get(&i).map(|m| point(&m.0)).unwrap_or_default()).collect());
        }
        serde_json::Value::Array(self.points.iter().map(point).collect())
    }
}

const MAX_TOOL_CLICKS: usize = 64;

pub(crate) fn panel_id(name: &str) -> u64 {
    name.bytes().fold(0xcbf29ce484222325, |hash, b| {
        (hash ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

impl App {
    pub(crate) fn plugin_panel_title(&self, id: u64) -> Option<&str> {
        self.settings.plugins.iter().find_map(|p| {
            if p.enabled && panel_id(&p.name) == id {
                p.panel.as_ref().map(|panel| panel.title.as_str())
            } else {
                None
            }
        })
    }

    pub(crate) fn show_plugin_panel(&mut self, ui: &mut egui::Ui, id: u64) {
        let Some(plugin) = self
            .settings
            .plugins
            .iter()
            .find(|p| p.enabled && p.panel.is_some() && panel_id(&p.name) == id)
        else {
            return;
        };
        let plugin = plugin.clone();
        if let std::collections::hash_map::Entry::Vacant(entry) = self.plugin_panels.entry(id) {
            let panel = if plugin.localized_panel {
                scripting::plugin_info(&plugin.source).ok().and_then(|p| p.panel)
            } else { plugin.panel.clone() };
            let Some(panel) = panel else {
                return;
            };
            if panel.validate().is_err() {
                return;
            }
            entry.insert(crate::panel_view::PanelSession::new(panel));
            if let Some(index) = plugin.canvas_tools.iter().position(|tool| tool.activate_on_panel_open) {
                self.activate_plugin_canvas_tool(&plugin.name, index);
            }
        }
        let Some(event) = self.plugin_panels.get_mut(&id).and_then(|s| s.show(ui)) else {
            return;
        };
        let plugin = plugin.clone();
        self.finish_text();
        let result = self.run_plugin_panel_event(&plugin, &event);
        if let Err(e) = result {
            self.status = trf("status.plugin_error", &[("name", &plugin.name), ("e", &e)]);
        }
    }

    fn run_plugin_panel_event(
        &mut self,
        plugin: &Plugin,
        event: &serde_json::Value,
    ) -> Result<(), String> {
        let id = panel_id(&plugin.name);
        let mut event = event.clone();
        if let Some(tool) = self.active_plugin_canvas_tool().filter(|tool| tool.plugin == plugin.name) {
            event["points"] = tool.event_points();
        }
        scripting::run_panel_button(self, plugin, &event).and_then(|update| {
            if let Some(update) = update {
                if let Some(request) = update.get("canvasTool") {
                    if request.is_null() {
                        self.stop_canvas_tool_for(&plugin.name);
                    } else {
                        let index = request
                            .as_u64()
                            .and_then(|n| usize::try_from(n).ok())
                            .filter(|&index| plugin.canvas_tools.get(index).is_some())
                            .ok_or("invalid plugin canvas tool index")?;
                        let slot = update.get("pointSlot").map(|v| v.as_u64()
                            .filter(|&n| n < MAX_TOOL_CLICKS as u64).map(|n| n as usize)
                            .ok_or("invalid point slot")).transpose()?;
                        let reuse = slot.is_some() && self.active_plugin_canvas_tool()
                            .is_some_and(|t| t.plugin == plugin.name && t.index == index);
                        if !reuse { self.activate_plugin_canvas_tool(&plugin.name, index); }
                        if let Some(tool) = self.plugin_canvas_tool.as_mut() {
                            if slot.is_some() { tool.previous_panel = self.plugin_panels.get(&id).cloned(); }
                            tool.slot = slot;
                            tool.complete = false;
                        }
                    }
                    if let (Some(values), Some(session)) =
                        (update.get("panel"), self.plugin_panels.get_mut(&id))
                    {
                        session.update(values)?;
                    }
                } else if let Some(session) = self.plugin_panels.get_mut(&id) {
                    session.update(update.get("panel").unwrap_or(&update))?;
                    if let (Some(spec), Some(tool)) = (update.get("pointerState"), self.plugin_canvas_tool.as_mut().filter(|t| t.plugin == plugin.name)) {
                        tool.pointer_formatter = if spec.is_null() { None } else { Some(scripting::PointerFormatter::new(plugin, tool.index, spec)?) };
                    }
                }
            }
            Ok(())
        })
    }

    fn clear_plugin_panel(&mut self, name: &str) {
        let id = panel_id(name);
        self.plugin_panels.remove(&id);
        self.close_docker(crate::app::DockerTab::Plugin(id));
    }

    /// Install `src` as a plugin, replacing one of the same name (which
    /// keeps whether it was on). Says so on the status line.
    pub fn install_plugin(&mut self, src: &str) -> bool {
        match scripting::plugin_info(src) {
            Ok(mut p) => {
                let name = p.name.clone();
                self.stop_canvas_tool_for(&name);
                self.clear_plugin_panel(&name);
                let plugins = &mut self.settings.plugins;
                match plugins.iter_mut().find(|q| q.name == p.name) {
                    Some(q) => {
                        p.enabled = q.enabled;
                        *q = p;
                    }
                    None => plugins.push(p),
                }
                self.settings.save();
                self.status = trf("status.plugin_installed", &[("name", &name)]);
                true
            }
            Err(e) => {
                self.status = trf("status.plugin_failed", &[("e", &e)]);
                false
            }
        }
    }

    /// Tools > Plugins > Install Plugin: a `.js` file chosen.
    pub fn install_plugin_file(&mut self) {
        crate::files::Dialog::new()
            .add_filter("JavaScript (*.js)", &["js"])
            .pick_file(self, |app, path| {
                match crate::files::read_to_string(&path) {
                    Ok(src) => {
                        app.install_plugin(&src);
                    }
                    Err(e) => app.status = format!("{}: {e}", path.display()),
                }
            });
    }

    pub fn remove_plugin(&mut self, name: &str) {
        self.stop_canvas_tool_for(name);
        self.clear_plugin_panel(name);
        self.settings.plugins.retain(|p| p.name != name);
        self.settings.save();
    }

    pub fn set_plugin_enabled(&mut self, name: &str, on: bool) {
        if !on {
            self.stop_canvas_tool_for(name);
        }
        if !on {
            self.clear_plugin_panel(name);
        }
        if let Some(p) = self.settings.plugins.iter_mut().find(|p| p.name == name) {
            p.enabled = on;
            self.settings.save();
        }
    }

    pub(crate) fn stop_plugin_canvas_tool(&mut self) {
        if let Some(tool) = self.plugin_canvas_tool.take() {
            if !tool.complete {
                if let (Some(previous), Some(panel)) = (
                    tool.previous_panel,
                    self.plugin_panels.get_mut(&panel_id(&tool.plugin)),
                ) {
                    *panel = previous;
                }
            }
        }
    }

    fn stop_canvas_tool_for(&mut self, name: &str) {
        if self
            .plugin_canvas_tool
            .as_ref()
            .is_some_and(|tool| tool.plugin == name)
        {
            self.stop_plugin_canvas_tool();
        }
    }

    pub(crate) fn activate_plugin_canvas_tool(&mut self, name: &str, index: usize) {
        let Some(tool) = self
            .settings
            .plugins
            .iter()
            .find(|p| p.enabled && p.name == name)
            .and_then(|p| p.canvas_tools.get(index))
            .cloned()
        else {
            return;
        };
        self.set_tool(crate::tools::Tool::Pick);
        self.finish_text();
        self.status = tool.name;
        self.plugin_canvas_tool = Some(CanvasTool {
            plugin: name.to_string(),
            index,
            drawing: self.docs.get(self.active_doc).map(|doc| doc.drawing),
            page: self.page,
            pointer_label: tool.pointer_label,
            pointer_formatter: None,
            points: Vec::new(),
            markers: Vec::new(),
            slot: None,
            slots: Default::default(),
            complete: false,
            previous_panel: self.plugin_panels.get(&panel_id(name)).cloned(),
        });
    }

    pub(crate) fn active_plugin_canvas_tool(&self) -> Option<&CanvasTool> {
        self.plugin_canvas_tool.as_ref().filter(|tool| {
            tool.drawing == self.docs.get(self.active_doc).map(|doc| doc.drawing)
                && tool.page == self.page
        })
    }

    pub(crate) fn escape_plugin_canvas_tool(&mut self) {
        if let Some(tool) = self.plugin_canvas_tool.as_mut().filter(|t| t.slot.is_some()) {
            if !tool.complete {
                tool.complete = true;
                if let Some(panel) = tool.previous_panel.take() {
                    // Only the arm prompt belongs to this gesture. Keep coordinate edits.
                    if let (Some(status), Some(current)) = (panel.values().get("status"), self.plugin_panels.get_mut(&panel_id(&tool.plugin))) {
                        let _ = current.update(&serde_json::json!({"status": status}));
                    }
                }
            }
            return;
        }
        self.stop_plugin_canvas_tool();
    }

    pub(crate) fn plugin_accepts_canvas_input(&self) -> bool {
        self.active_plugin_canvas_tool().is_some_and(|t| t.slot.is_none() || !t.complete)
    }

    pub(crate) fn plugin_canvas_click(&mut self, point: tracedraw_core::Point) {
        if self.active_plugin_canvas_tool().is_none() {
            return;
        }
        let Some(tool) = self.plugin_canvas_tool.as_mut() else {
            return;
        };
        if tool.complete
            || tool.points.len() >= MAX_TOOL_CLICKS
            || !point.x.is_finite()
            || !point.y.is_finite()
        {
            return;
        }
        let Some(plugin) = self
            .settings
            .plugins
            .iter()
            .find(|p| p.enabled && p.name == tool.plugin)
        else {
            return;
        };
        let values = self
            .plugin_panels
            .get(&panel_id(&plugin.name))
            .map(|panel| panel.values());
        match scripting::plugin_canvas_click(plugin, tool.index, point, tool.event_points(), tool.slot, values) {
            Ok(update) => {
                if let (Some(values), Some(session)) = (
                    update.get("panel"),
                    self.plugin_panels.get_mut(&panel_id(&plugin.name)),
                ) {
                    if let Err(e) = session.update(values) {
                        self.status =
                            trf("status.plugin_error", &[("name", &plugin.name), ("e", e)]);
                        return;
                    }
                }
                if let Some(label) = update
                    .get("pointerLabel")
                    .and_then(serde_json::Value::as_str)
                {
                    tool.pointer_label = label.chars().take(128).collect();
                }
                if let Some(spec) = update.get("pointerState") {
                    tool.pointer_formatter = if spec.is_null() { None } else {
                        match scripting::PointerFormatter::new(plugin, tool.index, spec) {
                            Ok(formatter) => Some(formatter),
                            Err(e) => { self.status = e; None }
                        }
                    };
                }
                if tool.slot.is_some() { tool.complete = true; }
                if update.get("retry").and_then(serde_json::Value::as_bool) == Some(true) {
                    return;
                }
                if tool.slot.is_none() { tool.points.push(point); }
                if let Some(mark) = update.get("marker").and_then(serde_json::Value::as_str) {
                    let color = update.get("markerColor").and_then(|v| serde_json::from_value::<[u8; 3]>(v.clone()).ok())
                        .map(|[r,g,b]| egui::Color32::from_rgb(r,g,b)).unwrap_or(crate::theme::Tokens::SELECTION);
                    let marker = (point, mark.chars().take(128).collect(), color);
                    if let Some(slot) = tool.slot { tool.slots.insert(slot, marker); } else { tool.markers.push(marker); }
                }
                tool.complete =
                    tool.slot.is_some() || update.get("complete").and_then(serde_json::Value::as_bool) == Some(true);
            }
            Err(e) => {
                self.status = trf("status.plugin_error", &[("name", &plugin.name), ("e", &e)]);
                self.stop_plugin_canvas_tool();
            }
        }
    }

    /// A plugin's source in the Scripts panel, to change and install
    /// again (New Plugin: the template).
    pub fn edit_plugin(&mut self, src: &str) {
        self.macros.scripts_vba = false;
        self.script_source = src.to_string();
        self.show_dockers = true;
        self.docker_tab = crate::app::DockerTab::Scripts;
    }

    /// Run a command of an installed plugin: one undo step; what it
    /// prints goes to the Scripts panel's output.
    pub fn run_plugin_command(&mut self, name: &str, index: usize) {
        let Some(plugin) = self
            .settings
            .plugins
            .iter()
            .find(|p| p.name == name)
            .cloned()
        else {
            return;
        };
        self.finish_text();
        // A plugin that asks the user for a value runs on a thread of its
        // own, which waits for the input box (#4139).
        if !crate::files::WEB && scripting::vba_run::asks_user(&plugin.source) {
            if self.macros.run.is_some() {
                self.status = tr("macros.already_running");
                return;
            }
            match scripting::vba_run::start_script(
                self,
                &plugin.source,
                Some(scripting::plugin_call()),
                Some(index.to_string()),
                "Scripts".into(),
            ) {
                Ok(run) => {
                    self.macros.run = Some(run);
                    self.macros.applied = None;
                }
                Err(e) => self.scripts_output.push(format!("Error: {e}")),
            }
            return;
        }
        match scripting::run_plugin(self, &plugin, index) {
            Ok(out) => {
                self.scripts_output.extend(out);
                if self.status.is_empty() {
                    self.status = trf(
                        "status.plugin_done",
                        &[(
                            "name",
                            plugin.commands.get(index).map_or("", |s| s.as_str()),
                        )],
                    );
                }
            }
            Err(e) => {
                self.scripts_output.push(format!("Error: {e}"));
                self.status = trf("status.plugin_error", &[("name", &plugin.name), ("e", &e)]);
            }
        }
    }
}

/// Paint outside the document renderer: the marks are never exported or saved.
pub(crate) fn draw_canvas_tool(app: &App, painter: &egui::Painter, response: &egui::Response) {
    let Some(tool) = app.active_plugin_canvas_tool() else {
        return;
    };
    let painter = painter.with_clip_rect(response.rect);
    let font = egui::FontId::proportional(12.0);
    for &(ref point, ref label, color) in tool.markers.iter().chain(tool.slots.values()) {
        let at = app.view.to_screen(*point);
        if response.rect.contains(at) {
            painter.circle_stroke(at, 5.0, egui::Stroke::new(1.5, color));
            painter.text(
                at + egui::vec2(8.0, -8.0),
                egui::Align2::LEFT_BOTTOM,
                label,
                font.clone(),
                color,
            );
        }
    }
    if tool.pointer_formatter.is_some() || !tool.pointer_label.is_empty() {
        if let Some(at) = response.hover_pos().filter(|p| response.rect.contains(*p)) {
            let point = app.view.to_page(at);
            let label = if let Some(spec) = &tool.pointer_formatter {
                let panel = app.plugin_panels.get(&panel_id(&tool.plugin));
                spec.label(point, panel.map(|p| p.toggles()).unwrap_or_default())
            } else {
                tool.pointer_label
                    .replace("{x}", &format!("{:.2}", point.x))
                    .replace("{y}", &format!("{:.2}", point.y))
            };
            if label.is_empty() {
                return;
            }
            let ink = crate::theme::Tokens::text();
            let galley = painter.layout_no_wrap(label, font, ink);
            let size = galley.size() + egui::vec2(8.0, 6.0);
            let pos = (at + egui::vec2(13.0, 16.0))
                .min(response.rect.max - size)
                .max(response.rect.min);
            painter.rect_filled(
                egui::Rect::from_min_size(pos, size),
                3.0,
                response.ctx.global_style().visuals.panel_fill,
            );
            painter.galley(pos + egui::vec2(4.0, 3.0), galley, ink);
        }
    }
}

/// Tools > Plugins: each plugin that is on (its command, or a submenu of
/// its commands), then the Plugin Manager, New Plugin and Install Plugin.
pub fn menu_items(app: &mut App, ui: &mut egui::Ui) {
    use crate::ui::menus::{item, item_text, sep, sub};
    let plugins: Vec<Plugin> = app
        .settings
        .plugins
        .iter()
        .filter(|p| p.enabled)
        .cloned()
        .collect();
    for p in &plugins {
        if let Some(panel) = &p.panel {
            let tab = crate::app::DockerTab::Plugin(panel_id(&p.name));
            let key = format!("menu.plugin_panel.{}", panel_id(&p.name));
            if item_text(ui, &panel.title, "", true, None, &key) {
                app.open_docker(tab);
            }
        }
        if let [only] = p.commands.as_slice() {
            if item_text(ui, only, "", true, None, &command_key(&p.name, only)) {
                app.run_plugin_command(&p.name, 0);
            }
        } else if !p.commands.is_empty() {
            // Shown as its name: the part of the key after the last dot.
            let key = format!("menu.plugin.{}", p.name.replace('.', "\u{b7}"));
            sub(ui, &key, |ui| {
                for (i, c) in p.commands.iter().enumerate() {
                    if item_text(ui, c, "", true, None, &command_key(&p.name, c)) {
                        app.run_plugin_command(&p.name, i);
                    }
                }
            });
        }
    }
    for p in &plugins {
        for (index, tool) in p.canvas_tools.iter().enumerate() {
            if tool.panel_only { continue; }
            let key = format!("plugin.canvas.{}.{index}", p.name);
            if item_text(ui, &tool.name, "", true, None, &key) {
                app.activate_plugin_canvas_tool(&p.name, index);
            }
        }
    }
    if !plugins.is_empty() {
        sep(ui);
    }
    if item(ui, "menu.tools.plugin_manager", "", true) {
        app.dialog = crate::ui::dialogs::Dialog::Plugins;
    }
    if item(ui, "menu.tools.plugin_new", "", true) {
        app.edit_plugin(TEMPLATE);
    }
    if item(ui, "menu.tools.plugin_install", "", true) {
        app.install_plugin_file();
    }
}

/// The Plugin Manager: every installed plugin with its description and
/// commands, a switch to turn it on or off, Edit and Remove; Install
/// Plugin and New Plugin below.
pub fn manager(app: &mut App, ctx: &egui::Context, close: &mut bool) {
    use crate::ui::tips::RichTip as _;
    let mut toggle: Option<(String, bool)> = None;
    let mut edit: Option<String> = None;
    let mut remove: Option<String> = None;
    let mut install = false;
    let mut new = false;
    crate::ui::dialogs::window(ctx, tr("dialog.plugins")).show(ctx, |ui| {
        ui.set_min_width(440.0);
        ui.label(
            egui::RichText::new(tr("dialog.plugins_hint")).color(crate::theme::Tokens::text_dim()),
        );
        ui.add_space(6.0);
        if app.settings.plugins.is_empty() {
            ui.label(tr("dialog.plugins_none"));
        }
        egui::ScrollArea::vertical()
            .max_height(320.0)
            .show(ui, |ui| {
                for p in &app.settings.plugins {
                    ui.group(|ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let mut on = p.enabled;
                            let title = if p.version.is_empty() {
                                p.name.clone()
                            } else {
                                format!("{} {}", p.name, p.version)
                            };
                            if ui
                                .checkbox(&mut on, egui::RichText::new(title).strong())
                                .rich_tip(crate::ui::tips::keyed("dialog.plugins_on"))
                                .changed()
                            {
                                toggle = Some((p.name.clone(), on));
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .small_button(tr("docker.remove"))
                                        .rich_tip(crate::ui::tips::keyed("dialog.plugins_remove"))
                                        .clicked()
                                    {
                                        remove = Some(p.name.clone());
                                    }
                                    if ui
                                        .small_button(tr("docker.edit"))
                                        .rich_tip(crate::ui::tips::keyed("dialog.plugins_edit"))
                                        .clicked()
                                    {
                                        edit = Some(p.source.clone());
                                    }
                                },
                            );
                        });
                        if !p.description.is_empty() {
                            ui.label(&p.description);
                        }
                        ui.label(
                            egui::RichText::new(trf(
                                "dialog.plugins_commands",
                                &[("list", &p.commands.join(", "))],
                            ))
                            .color(crate::theme::Tokens::text_dim()),
                        );
                    });
                }
            });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            install = ui
                .ibutton("menu.tools.plugin_install")
                .rich_tip(crate::ui::tips::keyed("menu.tools.plugin_install"))
                .clicked();
            new = ui
                .ibutton("menu.tools.plugin_new")
                .rich_tip(crate::ui::tips::keyed("menu.tools.plugin_new"))
                .clicked();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button(tr("dialog.close"))
                    .rich_tip(crate::ui::tips::keyed("dialog.close"))
                    .clicked()
                {
                    *close = true;
                }
            });
        });
    });
    if let Some((name, on)) = toggle {
        app.set_plugin_enabled(&name, on);
    }
    if let Some(name) = remove {
        app.remove_plugin(&name);
    }
    if let Some(src) = edit {
        app.edit_plugin(&src);
        *close = true;
    }
    if new {
        app.edit_plugin(TEMPLATE);
        *close = true;
    }
    if install {
        app.install_plugin_file();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn panel_only_plugin_runs_a_button_and_can_restore_its_dock() {
        use crate::app::{App, DockerTab};
        use crate::plugins::panel_id;
        use crate::scripting::{plugin_info, run_panel_button};
        use serde_json::json;

        let src = r#"const TraceDrawPlugin = { name: 'Test form', panel: {
            title: 'Test panel', controls: [
              {type: 'text', id: 'name', label: 'Name'},
              {type: 'button', id: 'apply', label: 'Apply', run(values) {
                return {name: values.name + '!'};
              }},
            ],
        }};"#;
        let plugin = plugin_info(src).expect("valid panel-only plugin");
        assert!(plugin.commands.is_empty());
        assert!(plugin_info(&src.replace("run(values)", "notRun(values)")).is_err());
        let mut app = App::headless();
        let id = panel_id(&plugin.name);
        let tab = DockerTab::Plugin(id);
        app.settings.plugins.push(plugin.clone());
        app.open_docker(tab);
        let setup = app.docker_setup();
        app.close_docker(tab);
        app.set_docker_setup(&setup);
        assert!(app.docker_place(tab).is_some());
        let update = run_panel_button(
            &mut app,
            &plugin,
            &json!({
                "button": "apply", "values": {"name": "Edited"}
            }),
        )
        .expect("button runs")
        .expect("updates the form");
        let mut form = crate::panel_view::PanelSession::new(plugin.panel.unwrap());
        form.update(&update).expect("valid changes");
        assert_eq!(form.values()["name"], "Edited!");
        app.clear_plugin_panel("Test form");
        assert!(app.docker_place(tab).is_none());
    }

    use super::*;

    fn shapes(app: &App) -> usize {
        app.doc().pages[0]
            .layers
            .iter()
            .map(|l| l.shapes.len())
            .sum()
    }

    #[test]
    fn the_template_installs_and_its_commands_run_as_one_step() {
        let mut app = App::headless();
        assert!(app.install_plugin(TEMPLATE), "{}", app.status);
        let p = &app.settings.plugins[0];
        assert_eq!(p.name, "My Plugin");
        assert_eq!(p.version, "1.0");
        assert_eq!(p.commands, ["Box with a lid", "Count objects"]);
        assert!(p.enabled);
        app.run_plugin_command("My Plugin", 0);
        assert_eq!(shapes(&app), 2, "{}", app.status);
        assert!(app.scripts_output.iter().any(|l| l.contains("box")));
        app.run_plugin_command("My Plugin", 1);
        assert!(
            app.scripts_output
                .iter()
                .any(|l| l.contains("Objects on the page: 2"))
        );
        // The box and its lid came in one undo step.
        app.undo();
        assert_eq!(shapes(&app), 0);
    }

    #[test]
    fn a_plugin_of_one_run_is_one_command_and_reinstalling_keeps_it_off() {
        let mut app = App::headless();
        let src = "const TraceDrawPlugin = { name: 'Dot', run() { ActiveLayer.CreateEllipse(10, 10, 5, 5); } };";
        assert!(app.install_plugin(src));
        assert_eq!(app.settings.plugins[0].commands, ["Dot"]);
        app.set_plugin_enabled("Dot", false);
        assert!(app.install_plugin(src));
        assert_eq!(app.settings.plugins.len(), 1);
        assert!(!app.settings.plugins[0].enabled);
        app.remove_plugin("Dot");
        assert!(app.settings.plugins.is_empty());
    }

    #[test]
    fn canvas_tool_clicks_keep_page_coordinates_and_do_not_edit_the_document() {
        let mut app = App::headless();
        let src = r#"const TraceDrawPlugin = {
            name: 'Points',
            canvasTools: [{ name: 'Pick points', pointerLabel: '{x}, {y}',
                onClick(event) {
                    ActiveLayer.CreateRectangle(0, 0, 2, 2);
                    return String(event.points.length + 1) + ': ' + event.x;
                }
            }]
        };"#;
        assert!(app.install_plugin(src));
        app.activate_plugin_canvas_tool("Points", 0);
        let point = tracedraw_core::Point::new(16.0, 24.0);
        for zoom in [2.0, 8.0] {
            app.view.zoom = zoom;
            let at = app.view.to_screen(point);
            app.plugin_canvas_click(app.view.to_page(at));
        }
        let tool = app.active_plugin_canvas_tool().unwrap();
        assert_eq!(tool.points, [point, point]);
        assert_eq!(tool.markers[0].1, "1: 16");
        assert_eq!(tool.markers[1].1, "2: 16");
        assert_eq!(shapes(&app), 0);
        app.set_tool(crate::tools::Tool::Pick);
        assert!(app.active_plugin_canvas_tool().is_none());
        app.activate_plugin_canvas_tool("Points", 0);
        app.set_plugin_enabled("Points", false);
        assert!(app.active_plugin_canvas_tool().is_none());
    }

    #[test]
    fn panel_button_and_canvas_share_one_session() {
        let mut app = App::headless();
        let src = include_str!("../../../docs/examples/plugins/reference-points.js");
        assert!(app.install_plugin(src));
        let plugin = app
            .settings
            .plugins
            .iter()
            .find(|p| p.name == "Reference points")
            .unwrap()
            .clone();
        let id = panel_id(&plugin.name);
        app.plugin_panels.insert(
            id,
            crate::panel_view::PanelSession::new(plugin.panel.clone().unwrap()),
        );
        let start = serde_json::json!({"button":"start","values":{}});
        app.run_plugin_panel_event(&plugin, &start).unwrap();
        app.plugin_canvas_click(tracedraw_core::Point::new(10.0, 20.0));
        assert_eq!(
            app.plugin_panels[&id].values()["points"]["rows"][0][1],
            "10.00"
        );
        app.stop_plugin_canvas_tool();
        assert_eq!(
            app.plugin_panels[&id].values()["points"]["rows"],
            serde_json::json!([])
        );
        app.run_plugin_panel_event(&plugin, &start).unwrap();
        for x in [11.0, 12.0, 13.0, 14.0] {
            app.plugin_canvas_click(tracedraw_core::Point::new(x, 20.0));
        }
        assert_eq!(app.plugin_panels[&id].values()["state"], "Complete");
        assert_eq!(
            app.plugin_panels[&id].values()["points"]["rows"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        app.stop_plugin_canvas_tool();
        assert!(app.active_plugin_canvas_tool().is_none());
    }

    #[test]
    fn gk42_plugin_calibrates_and_updates_the_live_readout() {
        let mut app = App::headless();
        let src = include_str!("../../../docs/examples/plugins/gk42.js");
        assert!(app.install_plugin(src));
        let plugin = app
            .settings
            .plugins
            .iter()
            .find(|p| p.name == "GK-42")
            .unwrap()
            .clone();
        let id = panel_id(&plugin.name);
        let mut panel = crate::panel_view::PanelSession::new(plugin.panel.clone().unwrap());
        let event = serde_json::json!({"button":"start", "values":panel.values()});
        app.plugin_panels.insert(id, panel);
        app.run_plugin_panel_event(&plugin, &event).unwrap();
        for (x,y) in [(0.0,0.0),(100.0,0.0),(0.0,100.0)] {
            app.plugin_canvas_click(tracedraw_core::Point::new(x,y));
        }
        app.plugin_panels.get_mut(&id).unwrap().update(&serde_json::json!({"coordinates":[
            ["5001000","7003000"], ["5002000","7003000"],
            ["5001000","7004000"]]})).unwrap();
        let event = serde_json::json!({"button":"apply","values":app.plugin_panels[&id].values()});
        app.run_plugin_panel_event(&plugin, &event).unwrap();
        let tool = app.active_plugin_canvas_tool().unwrap();
        assert_eq!(tool.markers.len(),3);
        let cursor = tool.pointer_formatter.as_ref().unwrap();
        let probe = tracedraw_core::Point::new(50.0, 50.0);
        assert_eq!(
            cursor.label(probe, serde_json::json!({"xy": true, "square": true})),
            "03019  X 5001500  Y 7003500"
        );
        assert_eq!(cursor.label(probe, serde_json::json!({"xy": false, "square": true})), "03019");
        assert!(cursor.label(probe, serde_json::json!({"xy": false, "square": false})).is_empty());
    }

    #[test]
    fn scripts_that_are_not_plugins_are_refused() {
        for src in [
            "const x = 1;",
            "const TraceDrawPlugin = { run() {} };",
            "const TraceDrawPlugin = { name: 'Empty', commands: [{ name: 'x' }] };",
            "const TraceDrawPlugin = { name: 'Broken', run() {} ",
        ] {
            assert!(scripting::plugin_info(src).is_err(), "{src}");
        }
        // Installing checks the plugin without changing the drawing.
        let mut app = App::headless();
        let src = "ActiveLayer.CreateRectangle(0, 0, 10, 10);\nconst TraceDrawPlugin = { name: 'Side', run() {} };";
        assert!(app.install_plugin(src));
        assert_eq!(shapes(&app), 0);
    }

    #[test]
    fn an_error_keeps_what_ran_before_it_and_says_so() {
        let mut app = App::headless();
        let src = "const TraceDrawPlugin = { name: 'Oops', run() { ActiveLayer.CreateRectangle(0, 0, 10, 10); throw new Error('stop here'); } };";
        assert!(app.install_plugin(src));
        app.run_plugin_command("Oops", 0);
        assert_eq!(shapes(&app), 1);
        assert!(app.status.contains("stop here"), "{}", app.status);
    }
}

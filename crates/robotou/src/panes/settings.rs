//! Settings are draft text until validated save; never hot-reload runtime configuration.
mod export;
pub(crate) mod form;
pub(crate) mod storage;
#[cfg(test)]
mod tests;
pub(crate) mod wizard;

use anyhow::{bail, Context, Result};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent},
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget, Wrap},
};
use robotou_core::{
    is_text_field_key, CommandSpec, Ctx, Handled, MenuItem, Pane, PaneEvent, PaneKind,
};
use robotou_editor::EditorPane;
use std::path::PathBuf;
use storage::{Document, FileKind};

use robotou_core::i18n::tr;
use robotou_core::t;

/// Keep each shortcut and its explanation together on one row.
fn fit_hints(text: &str, width: usize) -> String {
    let mut out = String::new();
    for hint in text.split(" · ") {
        let separator = if out.is_empty() { "" } else { " · " };
        if robotou_core::cells::width(&out)
            + robotou_core::cells::width(hint)
            + separator.chars().count()
            > width
        {
            break;
        }
        out.push_str(separator);
        out.push_str(hint);
    }
    out
}

#[derive(Clone, Copy)]
enum Pending {
    Open(FileKind),
    Reload,
    Close,
    Leave,
}

pub struct SettingsPane {
    dir: Option<PathBuf>,
    document: Option<Document>,
    editor: EditorPane,
    pending: Option<Pending>,
    error: Option<String>,
    help: bool,
    info_scroll: u16,
    restart_required: bool,
    message: String,
    editor_area: Rect,
    export_button: Rect,
    /// The provider wizard, while it is open.
    wizard: Option<wizard::Wizard>,
    /// The settings form, shown when no file is being edited as text.
    pub(crate) form: form::Form,
    form_content: robotou_core::scrollbar::ScrollContent,
}

impl SettingsPane {
    pub fn new() -> Self {
        Self::with_dir(robotou_core::config::config_dir())
    }
    pub(crate) fn with_dir(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            document: None,
            editor: EditorPane::draft("settings", ""),
            pending: None,
            error: None,
            help: true,
            info_scroll: 0,
            restart_required: false,
            message: t!("Changes are saved to config.toml as you make them."),
            editor_area: Rect::default(),
            export_button: Rect::default(),
            wizard: None,
            form: form::Form::new(""),
            form_content: robotou_core::scrollbar::ScrollContent::new(),
        }
        .with_form()
    }

    /// The form filled from config.toml as it is on disk.
    fn with_form(mut self) -> Self {
        self.reload_form();
        self
    }

    fn reload_form(&mut self) {
        let text = self
            .dir
            .as_deref()
            .and_then(|dir| Document::load(dir, FileKind::Config).ok())
            .map(|(_, text)| text)
            .unwrap_or_default();
        self.form.reload(&text);
    }

    fn refresh_form(&mut self) {
        let text = self
            .dir
            .as_ref()
            .and_then(|dir| Document::load(dir, FileKind::Config).ok())
            .map(|(_, text)| text)
            .unwrap_or_default();
        self.form.reload_preserving_edit(&text);
    }

    /// Emits a live reload for `[ui] status_metrics*` after `config.toml` is saved.
    fn notify_ui_reload(&self, ctx: &mut Ctx) {
        if let Some(dir) = self.dir.as_deref() {
            if let Ok((_, text)) = Document::load(dir, FileKind::Config) {
                ctx.run("ui.reload_status_metrics", vec![text.clone()]);
                if let Ok(config) = crate::persist::terminal_config(&text) {
                    let mut args = vec![if config.suggestions { "on" } else { "off" }.into()];
                    args.extend(config.history_exclude);
                    ctx.run("term.configure_suggestions", args);
                }
            }
        }
    }

    fn change_setting_live(
        &mut self,
        change: form::Change,
        name: &str,
        ctx: &mut Ctx,
    ) -> Result<()> {
        self.change_setting(change, name, ctx)?;
        self.notify_ui_reload(ctx);
        Ok(())
    }

    fn commit_form(&mut self, ctx: &mut Ctx) -> Result<()> {
        match self.form.commit_pending() {
            form::Outcome::Change(change, name) => self.change_setting_live(change, &name, ctx),
            form::Outcome::Run(id, args) => {
                self.run_command(id, &args, ctx);
                Ok(())
            }
            form::Outcome::None | form::Outcome::Ignored => Ok(()),
        }
    }

    fn save_live(&mut self, ctx: &mut Ctx) -> Result<()> {
        if self.showing_form() && self.form.editing.is_some() {
            return self.commit_form(ctx);
        }
        let is_config = self
            .document
            .as_ref()
            .is_some_and(|d| d.kind == FileKind::Config);
        self.save()?;
        if is_config {
            self.notify_ui_reload(ctx);
        }
        Ok(())
    }

    fn resolve_live(&mut self, save: bool, ctx: &mut Ctx) -> Result<()> {
        let is_config = save
            && self
                .document
                .as_ref()
                .is_some_and(|d| d.kind == FileKind::Config);
        self.resolve(save)?;
        if is_config {
            self.notify_ui_reload(ctx);
        }
        Ok(())
    }

    /// Makes a change from the form: config.toml as on disk with the change, checked, saved.
    fn change_setting(&mut self, change: form::Change, name: &str, ctx: &mut Ctx) -> Result<()> {
        if self
            .document
            .as_ref()
            .is_some_and(|d| d.kind == FileKind::Config)
            && self.dirty()
        {
            bail!(t!(
                "save or discard the config draft first (Ctrl+S, or F5 to reload)"
            ));
        }
        let dir = self
            .dir
            .clone()
            .context(t!("user configuration directory is unavailable"))?;
        let (mut document, text) = Document::load(&dir, FileKind::Config)?;
        let updated = form::apply(&text, &change)?;
        FileKind::Config.validate(&updated)?;
        if let Some(server) = change.mcp() {
            // One that is wrong keeps the others from starting; switched off, it does not.
            let wrong = crate::plugins::mcp_server(&updated, server).err();
            let off = matches!(&change, form::Change::Set(_, v) if v.as_bool() == Some(false));
            if let Some(why) = wrong.filter(|_| !off) {
                bail!(why);
            }
        }
        if updated != text {
            document.save(&updated)?;
            self.restart_required |= (!matches!(change, form::Change::Usb(..))
                && !change.autostart()
                && !change.calendar_display()
                && !change.launcher_order()
                && !change.quark_mount()
                && !change.usb_mapping()
                && !change.sync()
                && change.addon().is_none())
                || (!matches!(
                    change.addon(),
                    Some("otp" | "todo" | "calendar" | "memo" | "contacts" | "quark")
                ) && change.addon_enabled() == Some(false));
        }
        if self
            .document
            .as_ref()
            .is_some_and(|d| d.kind == FileKind::Config)
        {
            self.open(FileKind::Config)?;
            self.help = true;
        }
        self.form.reload(&updated);
        if change.addon().is_some() || change.usb_mapping() || change.quark_mount() {
            ctx.run("addons.configure", vec![updated.clone()]);
        }
        let display_name = if change.addon().is_some() {
            tr(name).to_string()
        } else {
            name.to_string()
        };
        self.message = match &change {
            form::Change::Usb(..) => t!("Saved {name}.", name),
            _ if change.autostart() || change.calendar_display() || change.sync() || change.launcher_order() || change.usb_mapping() || change.quark_mount() => t!("Saved {name}.", name=tr(name)),
            _ if change.addon() == Some("otp") && change.addon_enabled() == Some(false) => t!("OTP disabled. The vault is unchanged."),
            _ if matches!(change.addon(),Some("todo"|"calendar"|"memo"|"contacts"|"quark")) => t!("Saved {name}.", name = display_name),
            _ if change.addon_enabled() == Some(false) => t!(
                "Saved {name}. Restart robotou to turn this add-on off; running panes and services are unchanged.",
                name = display_name
            ),
            _ if change.addon().is_some() => t!("Saved {name}.", name = display_name),
            form::Change::AddMcp(_) => {
                let _ = self.form.select(&format!("mcp.{name}.enabled"));
                t!(
                    "Added MCP server {name}. Test it here; restart robotou to use it.",
                    name
                )
            }
            form::Change::RemoveMcp(_) => {
                t!(
                    "Removed MCP server {name}. Restart robotou to stop it.",
                    name
                )
            }
            _ => t!("Saved {name}. Restart robotou to use it.", name),
        };
        Ok(())
    }

    /// Whether the form is what is shown.
    fn showing_form(&self) -> bool {
        self.help || self.document.is_none()
    }
    fn text(&self) -> String {
        self.editor
            .active_buffer()
            .map(|b| b.rope.to_string())
            .unwrap_or_default()
    }
    fn dirty(&self) -> bool {
        self.document
            .as_ref()
            .is_some_and(|d| d.changed(&self.text()))
    }
    fn open(&mut self, kind: FileKind) -> Result<()> {
        let dir = self
            .dir
            .as_deref()
            .context(t!("user configuration directory is unavailable"))?;
        let (document, text) = Document::load(dir, kind)?;
        self.editor = EditorPane::draft(kind.name(), &text);
        self.message = if document.missing() {
            t!("New file: Ctrl+S validates and creates it.")
        } else {
            t!("Editing a draft. Ctrl+S validates and saves; restart to apply.")
        };
        self.document = Some(document);
        self.help = false;
        self.error = None;
        self.info_scroll = 0;
        Ok(())
    }
    fn save(&mut self) -> Result<()> {
        let text = self.text();
        self.document
            .as_mut()
            .context(t!("open config.toml or keymap.toml first"))?
            .save(&text)?;
        self.restart_required = true;
        self.reload_form();
        self.message = t!("Saved. Restart required; active runtime configuration is unchanged.");
        self.error = None;
        Ok(())
    }
    fn perform(&mut self, action: Pending) -> Result<()> {
        match action {
            Pending::Open(kind) => self.open(kind),
            Pending::Reload => {
                if let Some(document) = &self.document {
                    self.open(document.kind)
                } else {
                    self.refresh_form();
                    Ok(())
                }
            }
            Pending::Close => {
                self.document = None;
                self.editor = EditorPane::draft("settings", "");
                self.help = true;
                Ok(())
            }
            Pending::Leave => {
                self.message =
                    t!("Draft resolved. Repeat the navigation/close/quit command to continue.");
                Ok(())
            }
        }
    }
    fn request(&mut self, action: Pending) -> Result<()> {
        if self.dirty() {
            self.pending = Some(action);
            self.error = None;
            Ok(())
        } else {
            self.perform(action)
        }
    }
    fn resolve(&mut self, save: bool) -> Result<()> {
        if save {
            self.save()?;
        } else if let Some(document) = &self.document {
            self.editor = EditorPane::draft(document.kind.name(), document.text());
        }
        if let Some(action) = self.pending.take() {
            self.perform(action)?;
        }
        Ok(())
    }
    /// Opens the provider wizard on config.toml as it is on disk.
    fn open_wizard(&mut self) -> Result<()> {
        if self.dirty() {
            bail!(t!(
                "save or discard the config draft first (Ctrl+S, or F5 to reload)"
            ));
        }
        let dir = self
            .dir
            .as_deref()
            .context(t!("user configuration directory is unavailable"))?;
        let (_, text) = Document::load(dir, FileKind::Config)?;
        self.wizard = Some(wizard::Wizard::new(&text));
        self.message = t!("Provider wizard: Enter next, Esc back.");
        Ok(())
    }

    /// Saves what the wizard set up: checks the new config.toml first, then writes a pasted
    /// key to its file, then config.toml (which fails if the file changed meanwhile).
    fn save_provider(&mut self, plan: wizard::Plan) -> Result<()> {
        let dir = self
            .dir
            .clone()
            .context(t!("user configuration directory is unavailable"))?;
        let key_file = matches!(plan.key, wizard::KeyPlan::File(_))
            .then(|| wizard::keys_dir(&dir).join(format!("{}.key", plan.name)));
        let (mut document, text) = Document::load(&dir, FileKind::Config)?;
        let updated = wizard::apply(&text, &plan, key_file.as_deref())?;
        FileKind::Config.validate(&updated)?;
        if let (wizard::KeyPlan::File(key), Some(path)) = (&plan.key, &key_file) {
            robotou_agent::credential::write_key_file(path, key)
                .with_context(|| t!("writing {path}", path = path.display()))?;
        }
        document.save(&updated)?;
        if self
            .document
            .as_ref()
            .is_some_and(|d| d.kind == FileKind::Config)
        {
            self.open(FileKind::Config)?;
        }
        self.wizard = None;
        self.help = true;
        self.restart_required = true;
        self.reload_form();
        let key = key_file
            .map(|p| t!(", key in {path}", path = home_short(&p)))
            .unwrap_or_default();
        self.message = t!(
            "Saved {name} to config.toml{key}. Restart robotou to use it.",
            name = plan.name,
            key
        );
        Ok(())
    }

    fn report(&mut self, result: Result<()>, ctx: &mut Ctx) {
        if let Err(error) = result {
            self.error = Some(format!("{error:#}"));
            self.pending = None;
            self.info_scroll = 0;
            self.message =
                t!("Settings operation failed. Review the details; Esc returns to editing.");
            ctx.notify(self.message.clone());
        }
    }
}

/// `path` with the home folder written `~`.
fn home_short(path: &std::path::Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// Whether a `config.toml` text would be saved: the same checks as `settings save`.
#[cfg(test)]
pub(crate) fn storage_kind_config_validates(text: &str) -> Result<()> {
    FileKind::Config.validate(text)
}

pub fn commands() -> Vec<CommandSpec> {
    [
        ("settings.show", "Settings: the settings form", "settings"),
        ("settings.agent", "Agent settings", "settings agent-panel"),
        ("settings.export", "Export settings", "settings export"),
        (
            "settings.config",
            "Settings: edit config.toml as text",
            "settings config",
        ),
        (
            "settings.keymap",
            "Settings: edit keymap.toml",
            "settings keymap",
        ),
        (
            "settings.save",
            "Settings: validate and save (restart required)",
            "settings save",
        ),
        (
            "settings.reload",
            "Settings: reload from disk",
            "settings reload",
        ),
        ("settings.close", "Settings: close draft", "settings close"),
        (
            "settings.providers",
            "Settings: set up an agent provider (model, key, test)",
            "settings providers",
        ),
        (
            "settings.help",
            "Settings: help and defaults",
            "settings help",
        ),
    ]
    .into_iter()
    .map(|(id, title, slash)| CommandSpec::new(id, title).slash(slash))
    .collect()
}

impl Pane for SettingsPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Settings
    }
    fn title(&self) -> String {
        "settings".into()
    }
    fn status(&self) -> Option<String> {
        Some(self.message.clone())
    }
    fn commands(&self) -> Vec<CommandSpec> {
        commands()
    }
    fn hints(&self) -> Vec<(String, String)> {
        if let Some(wizard) = &self.wizard {
            return wizard.hints();
        }
        if self.showing_form() {
            if let Some(hints) = self.form.focus_hints() {
                return hints;
            }
            return [
                ("Space", "change"),
                ("Ctrl+S", "validate/save"),
                ("Del", "default"),
                ("c", "edit as text"),
                ("p", "provider wizard"),
            ]
            .into_iter()
            .map(|(a, b)| (a.into(), b.into()))
            .collect();
        }
        [
            ("Ctrl+S", "validate/save"),
            ("F1", "help"),
            (">subtab.prev|subtab.next", "config/keymap"),
        ]
        .into_iter()
        .map(|(a, b)| (a.into(), b.into()))
        .collect()
    }
    fn menu(&self) -> Vec<MenuItem> {
        [
            ("c", "config.toml", "settings.config"),
            ("k", "keymap.toml", "settings.keymap"),
            ("Ctrl+S", "save", "settings.save"),
            ("F5", "reload", "settings.reload"),
            ("p", "provider wizard", "settings.providers"),
            ("", "Export settings", "settings.export"),
        ]
        .into_iter()
        .map(|(key, label, command)| MenuItem {
            key: key.into(),
            label: label.into(),
            command: command.into(),
        })
        .collect()
    }
    fn unsaved_files(&self) -> Vec<String> {
        if self.dirty() {
            self.document
                .as_ref()
                .map(|d| vec![d.path.display().to_string()])
                .unwrap_or_default()
        } else {
            vec![]
        }
    }
    fn request_leave(&mut self, ctx: &mut Ctx) -> bool {
        if !self.dirty() {
            return true;
        }
        self.pending = Some(Pending::Leave);
        self.error = None;
        ctx.notify(t!(
            "Unsaved settings: save or discard the draft, then repeat navigation. Esc cancels."
        ));
        false
    }
    // Deliberately use Pane's null save_state: drafts (possibly secret-bearing) never enter sessions.
    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        match part {
            robotou_core::ScrollbarPart::SettingsForm => {
                let shown = self.editor_area.height as usize;
                if let form::Outcome::Change(change, name) = self.form.set_first_row(first, shown) {
                    let mut ctx = Ctx::new();
                    let result = self.change_setting(change, &name, &mut ctx).and_then(|()| {
                        let text = self
                            .dir
                            .as_deref()
                            .and_then(|dir| Document::load(dir, FileKind::Config).ok())
                            .map(|(_, text)| text)
                            .unwrap_or_default();
                        let config =
                            crate::persist::terminal_config(&text).map_err(anyhow::Error::msg)?;
                        robotou_term::history::configure_policy(
                            config.suggestions,
                            config.history_exclude,
                        )
                        .map_err(anyhow::Error::msg)?;
                        Ok(())
                    });
                    self.report(result, &mut ctx);
                }
            }
            robotou_core::ScrollbarPart::SettingsEditor => self
                .editor
                .set_scrollbar(robotou_core::ScrollbarPart::Editor, first),
            _ => {}
        }
    }
    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        let name = self
            .document
            .as_ref()
            .map(|d| d.kind.name())
            .unwrap_or("overview");
        let accent = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(Color::DarkGray);
        let mut header = vec![Span::styled(tr("Settings"), accent)];
        if self.document.is_some() {
            header.push(Span::raw(format!(" › {}", tr(name))));
        }
        if self.dirty() {
            header.push(Span::styled(
                format!(" ● {}", tr("unsaved")),
                Style::default().fg(Color::Yellow),
            ));
        }
        let mut note = if self.showing_form() && self.form.sync_selected() {
            Span::styled(format!("   {}", tr("Sync settings apply immediately")), dim)
        } else if self.restart_required {
            Span::styled(
                format!("   {}", tr("RESTART REQUIRED — active settings unchanged")),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                format!("   {}", tr("changes apply after restarting robotou")),
                dim,
            )
        };
        self.export_button = Rect::default();
        let mut header_width = area.width;
        if self.showing_form()
            && self.pending.is_none()
            && self.error.is_none()
            && self.wizard.is_none()
            && area.height > 0
        {
            let label = if area.width >= 36 {
                tr("Export settings")
            } else {
                tr("Export")
            };
            let button = format!("[ {label} ]");
            let width = robotou_core::cells::width(&button) as u16;
            if usize::from(area.width)
                > usize::from(width) + header.iter().map(Span::width).sum::<usize>()
            {
                header_width -= width;
                self.export_button = Rect::new(header_width, 0, width, 1);
                buf.set_string(area.x + header_width, area.y, button, accent);
                header_width -= 1;
            }
        }
        let room = usize::from(header_width).saturating_sub(header.iter().map(Span::width).sum());
        if note.width() > room && self.restart_required {
            note.content = note
                .content
                .split(" — ")
                .next()
                .unwrap_or_default()
                .to_owned()
                .into();
        }
        if note.width() <= room {
            header.push(note);
        }
        Paragraph::new(Line::from(header)).render(
            Rect::new(area.x, area.y, header_width, area.height.min(1)),
            buf,
        );
        // The open file's path; the overview lists both files itself.
        if self.showing_form() && area.height > 1 {
            let nav = self.form.navigation_line();
            let nav = if self.form.searching() {
                nav
            } else {
                fit_hints(&nav, area.width as usize)
            };
            Paragraph::new(Span::styled(nav, accent))
                .render(Rect::new(area.x, area.y + 1, area.width, 1), buf);
        } else if let Some(doc) = &self.document {
            Paragraph::new(Span::styled(home_short(&doc.path), dim)).render(
                Rect::new(
                    area.x,
                    area.y.saturating_add(1),
                    area.width,
                    area.height.saturating_sub(1).min(1),
                ),
                buf,
            );
        }
        let body = Rect::new(
            area.x,
            area.y.saturating_add(2),
            area.width,
            area.height.saturating_sub(3),
        );
        self.editor_area = Rect::new(0, 2, body.width, body.height);
        if let (Some(wizard), Some(dir), None) = (&mut self.wizard, &self.dir, &self.error) {
            Paragraph::new(wizard.lines(&wizard::keys_dir(dir)))
                .wrap(Wrap { trim: false })
                .render(body, buf);
            wizard.render_suggestions(body, buf);
        } else if let Some(error) = &self.error {
            Paragraph::new(format!(
                "{}\n\n{error}",
                tr("Operation failed — Esc: return")
            ))
            .wrap(Wrap { trim: false })
            .scroll((self.info_scroll, 0))
            .render(body, buf);
        } else if self.pending.is_some() {
            Paragraph::new(tr("Unsaved settings draft\n\ns: validate and save\nd: discard draft changes\nEsc: cancel\n\nFor workspace navigation/quit, repeat the command after resolving this prompt.")).wrap(Wrap{trim:false}).render(body,buf);
        } else if self.help || self.document.is_none() {
            if self.dir.is_none() {
                Paragraph::new(tr("no configuration folder here (HOME is not set)"))
                    .render(body, buf);
            } else {
                let position = self.form.scroll_position(body.height as usize);
                let content =
                    robotou_core::scrollbar::content_area(body, position.total > position.shown);
                self.editor_area = Rect::new(0, 2, content.width, content.height);
                self.form.render(content, (area.x, area.y), buf, focused);
                if let Some(region) = robotou_core::scrollbar::draw(
                    body,
                    self.form.scroll_position(body.height as usize),
                    robotou_core::ScrollbarPart::SettingsForm,
                    self.form_content.get(),
                    focused,
                    buf,
                ) {
                    scrollbars.push(region);
                }
            }
        } else {
            let mut editor_bars = Vec::new();
            self.editor.render(body, buf, focused, &mut editor_bars);
            for mut region in editor_bars {
                if region.part == robotou_core::ScrollbarPart::Editor {
                    region.part = robotou_core::ScrollbarPart::SettingsEditor;
                }
                scrollbars.push(region);
            }
        }
        if area.height > 2 {
            let mut message = robotou_core::cells::cut(tr(&self.message), area.width as usize);
            if self.showing_form() && self.wizard.is_none() && self.error.is_none() {
                let room =
                    (area.width as usize).saturating_sub(robotou_core::cells::width(&message) + 5);
                let hints = fit_hints(&self.form.keys(), room);
                if !hints.is_empty() {
                    message.push_str("  ·  ");
                    message.push_str(&hints);
                }
            }
            Paragraph::new(Span::styled(message, dim))
                .render(Rect::new(area.x, area.bottom() - 1, area.width, 1), buf);
        }
    }
    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        let result = match id {
            "settings.export" => Some(self.export(ctx)),
            "settings.config" => Some(self.request(Pending::Open(FileKind::Config))),
            "settings.keymap" => Some(self.request(Pending::Open(FileKind::Keymap))),
            "settings.save" | "editor.save" => Some(if self.pending.is_some() {
                self.resolve_live(true, ctx)
            } else {
                self.save_live(ctx)
            }),
            "settings.reload" => Some(self.request(Pending::Reload)),
            "settings.refresh_form" => {
                self.refresh_form();
                Some(Ok(()))
            }
            "settings.close" => Some(self.request(Pending::Close)),
            "settings.providers" => Some(self.open_wizard()),
            "settings.help" => {
                self.help = !self.help;
                self.info_scroll = 0;
                Some(Ok(()))
            }
            _ => None,
        };
        if let Some(result) = result {
            self.report(result, ctx);
            return true;
        }
        // The app's: what Settings' buttons open elsewhere.
        if matches!(
            id,
            "plugins.list"
                | "plugins.builtin"
                | "plugins.test_mcp"
                | "sync.now"
                | "sync.retry"
                | "sync.history"
        ) {
            ctx.run(id, args.to_vec());
            return true;
        }
        if let (Some(wizard), "editor.insert_text") = (&mut self.wizard, id) {
            wizard.paste(args.first().map(String::as_str).unwrap_or_default());
            return true;
        }
        if matches!(id, "settings.show" | "settings.agent") {
            if self.request(Pending::Close).is_ok() {
                self.help = true;
                let name = if id == "settings.agent" {
                    "agent.provider"
                } else {
                    args.first().map(String::as_str).unwrap_or_default()
                };
                if let Some(outcome) = self.form.select_with_outcome(name) {
                    let result = match outcome {
                        form::Outcome::Change(change, setting) => {
                            self.change_setting_live(change, &setting, ctx)
                        }
                        form::Outcome::Run(command, args) => {
                            self.run_command(command, &args, ctx);
                            Ok(())
                        }
                        form::Outcome::None | form::Outcome::Ignored => Ok(()),
                    };
                    self.report(result, ctx);
                }
            }
            return true;
        }
        if id == "editor.find"
            && self.showing_form()
            && self.form.editing.is_none()
            && !self.form.choosing()
            && self.pending.is_none()
            && self.error.is_none()
        {
            self.form
                .handle_key(&KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
            return true;
        }
        if id == "editor.insert_text" && self.showing_form() && self.form.searching() {
            self.form
                .update_search(args.first().map(String::as_str).unwrap_or_default());
            return true;
        }
        if let (true, Some(input), "editor.insert_text") =
            (self.showing_form(), &mut self.form.editing, id)
        {
            input.insert(args.first().map(String::as_str).unwrap_or_default());
            return true;
        }
        if id.starts_with("editor.") {
            if matches!(
                id,
                "editor.insert_text"
                    | "editor.find"
                    | "editor.replace"
                    | "editor.goto_line"
                    | "editor.find_next"
                    | "editor.find_prev"
                    | "editor.undo"
                    | "editor.redo"
                    | "editor.duplicate_line"
                    | "editor.cursor_next_match"
                    | "editor.cursor_remove_last"
                    | "editor.cursor_all_matches"
                    | "editor.cursor_above"
                    | "editor.cursor_below"
            ) && self.pending.is_none()
                && self.error.is_none()
                && self.document.is_some()
            {
                self.help = false;
                if self.editor.run_command(id, args, ctx) {
                    return true;
                }
            }
            // Do not let unsupported commands fall through to a code editor in another tab.
            return true;
        }
        false
    }
    fn wants_esc(&self) -> bool {
        self.wizard.is_some()
            || (self.showing_form()
                && (self.form.editing.is_some() || self.form.searching() || self.form.choosing()))
            || self.error.is_some()
            || self.pending.is_some()
            || (self.document.is_some() && (self.help || self.editor.wants_esc()))
    }
    fn popup_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        // Any key may change what the form shows; a drag of its bar ends.
        self.form_content.changed();
        if self.error.is_some() {
            match key.code {
                KeyCode::Esc => self.error = None,
                KeyCode::PageDown => self.info_scroll = self.info_scroll.saturating_add(8),
                KeyCode::PageUp => self.info_scroll = self.info_scroll.saturating_sub(8),
                _ if is_text_field_key(&key) => {}
                _ => return Handled::No,
            }
            return Handled::Yes;
        }
        if let Some(wizard) = &mut self.wizard {
            match wizard.handle_key(&key) {
                wizard::Outcome::Stay => {}
                wizard::Outcome::Cancel => {
                    self.wizard = None;
                    self.message = t!("Provider wizard closed; nothing saved.");
                }
                wizard::Outcome::Save(plan) => {
                    let result = self.save_provider(plan);
                    self.report(result, ctx);
                }
                wizard::Outcome::Ignored if is_text_field_key(&key) => {}
                wizard::Outcome::Ignored => return Handled::No,
            }
            return Handled::Yes;
        }
        if self.pending.is_some() {
            let result = match key.code {
                KeyCode::Char('s') => self.resolve_live(true, ctx),
                KeyCode::Char('d') => self.resolve(false),
                KeyCode::Esc => {
                    self.pending = None;
                    Ok(())
                }
                _ if is_text_field_key(&key) => Ok(()),
                _ => return Handled::No,
            };
            self.report(result, ctx);
            return Handled::Yes;
        }
        if self.showing_form() && self.form.searching() {
            self.form.handle_key(&key);
            return Handled::Yes;
        }
        if self.showing_form() && !self.form.choosing() && robotou_core::suggest::save_key(&key) {
            if self.form.editing.is_some() || self.document.is_some() {
                let result = self.save_live(ctx);
                self.report(result, ctx);
            } else {
                self.message = t!("Settings changes are saved automatically.");
            }
            return Handled::Yes;
        }
        if self.showing_form() && (self.form.editing.is_some() || self.form.choosing()) {
            let result = match self.form.handle_key(&key) {
                form::Outcome::Change(change, name) => self.change_setting_live(change, &name, ctx),
                form::Outcome::Run(id, args) => {
                    self.run_command(id, &args, ctx);
                    Ok(())
                }
                form::Outcome::None => Ok(()),
                form::Outcome::Ignored if is_text_field_key(&key) => Ok(()),
                form::Outcome::Ignored => return Handled::No,
            };
            self.report(result, ctx);
            return Handled::Yes;
        }
        if self.document.is_some() {
            return self.editor.popup_key(key, ctx);
        }
        Handled::No
    }

    fn popup_paste(&mut self, text: &str, ctx: &mut Ctx) -> Handled {
        if self.error.is_some() || self.pending.is_some() {
            return Handled::Yes;
        }
        if let Some(wizard) = &mut self.wizard {
            wizard.paste(text);
            return Handled::Yes;
        }
        if self.showing_form() && self.form.searching() {
            self.form.update_search(text);
            return Handled::Yes;
        }
        if self.showing_form() && self.form.editing.is_some() {
            self.form.paste(text);
            return Handled::Yes;
        }
        if self.document.is_some() {
            return self.editor.popup_paste(text, ctx);
        }
        Handled::No
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        self.form_content.changed();
        if self.popup_key(key, ctx) == Handled::Yes {
            return Handled::Yes;
        }
        if key.code == KeyCode::F(5) && key.modifiers.is_empty() {
            if self.form.editing.is_none() {
                self.run_command("settings.reload", &[], ctx);
            }
            return Handled::Yes;
        }
        if key.code == KeyCode::F(1) {
            self.help = !self.help;
            self.info_scroll = 0;
            return Handled::Yes;
        }
        if robotou_core::keymap::control(&key, 's') {
            let result = self.save_live(ctx);
            self.report(result, ctx);
            return Handled::Yes;
        }
        if self.showing_form() {
            let typing = self.form.editing.is_some();
            let result = match self.form.handle_key(&key) {
                form::Outcome::Change(change, name) => self.change_setting_live(change, &name, ctx),
                form::Outcome::Run(id, args) => {
                    self.run_command(id, &args, ctx);
                    Ok(())
                }
                form::Outcome::None => Ok(()),
                form::Outcome::Ignored if typing => Ok(()),
                form::Outcome::Ignored => match key.code {
                    KeyCode::Char('c') => self.request(Pending::Open(FileKind::Config)),
                    KeyCode::Char('k') => self.request(Pending::Open(FileKind::Keymap)),
                    KeyCode::Char('p') => self.open_wizard(),
                    KeyCode::Esc if self.document.is_some() => {
                        self.help = false;
                        Ok(())
                    }
                    KeyCode::Esc => return Handled::No,
                    _ => Ok(()),
                },
            };
            self.report(result, ctx);
            return Handled::Yes;
        }
        if matches!(key.code, KeyCode::Char('/' | '_'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            ctx.notify(t!(
                "TOML comments use #; generic // comment toggling is disabled here"
            ));
            return Handled::Yes;
        }
        self.editor.handle_key(key, ctx)
    }
    fn tick(&mut self) -> bool {
        self.wizard.as_mut().is_some_and(|w| w.poll()) | self.form.poll()
    }
    fn handle_event(&mut self, ev: &PaneEvent, ctx: &mut Ctx) {
        let result = match ev {
            PaneEvent::SubTab(_) => self.request(Pending::Open(
                if self
                    .document
                    .as_ref()
                    .is_some_and(|d| d.kind == FileKind::Config)
                {
                    FileKind::Keymap
                } else {
                    FileKind::Config
                },
            )),
            PaneEvent::CloseSubTab => self.request(Pending::Close),
            _ => Ok(()),
        };
        self.report(result, ctx);
    }
    fn handle_mouse(&mut self, mut ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if self.pending.is_some() || self.error.is_some() || self.wizard.is_some() {
            return Handled::Yes;
        }
        if self.showing_form() {
            use ratatui::crossterm::event::{MouseButton, MouseEventKind};
            if self.export_button.contains((ev.column, ev.row).into())
                && ev.kind == MouseEventKind::Down(MouseButton::Left)
            {
                if !ctx.double_click() {
                    self.run_command("settings.export", &[], ctx);
                }
                return Handled::Yes;
            }
            let result = match self.form.handle_mouse(&ev) {
                form::Outcome::Change(change, name) => self.change_setting_live(change, &name, ctx),
                form::Outcome::Run(id, args) => {
                    self.run_command(id, &args, ctx);
                    Ok(())
                }
                _ => Ok(()),
            };
            self.report(result, ctx);
            return Handled::Yes;
        }
        if self.editor_area.contains((ev.column, ev.row).into()) {
            ev.column -= self.editor_area.x;
            ev.row -= self.editor_area.y;
            return self.editor.handle_mouse(ev, ctx);
        }
        Handled::No
    }
}

//! Settings are draft text until validated save; never hot-reload runtime configuration.
mod storage;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent},
    layout::Rect,
    style::{Color, Style},
    widgets::{Paragraph, Widget, Wrap},
};
use robotou_core::{CommandSpec, Ctx, Handled, MenuItem, Pane, PaneEvent, PaneKind};
use robotou_editor::EditorPane;
use std::path::PathBuf;
use storage::{Document, FileKind};

const HELP: &str = "Settings v1 — changes apply only after restarting robotou\n\nc: open/create config.toml     k: open/create keymap.toml\nCtrl+S: validate and save     F1: help/editor     Esc: return\n/settings-reload: reload from disk (conflicts are never force-overwritten)\n\nconfig.toml example (local Ollama; install the model separately):\n[agent]\nprovider = \"ollama\"\neffort = \"medium\"  # low, medium, high, xhigh, max\nmax_tool_rounds = 25  # 1..100\nshow_pages = true\n[providers.ollama]\nmodel = \"llama3.1\"\nbase_url = \"http://localhost:11434/v1\"\napi_key_env = \"\"  # variable NAME only for remote providers, never the secret\n\nDefaults: Claude provider; medium effort; 25 tool rounds; show_pages=true.\nBrowser: DuckDuckGo HTML search; home=\"about:home\".\nLSP commands: rust-analyzer; pyright-langserver --stdio;\ntypescript-language-server --stdio; clangd; gopls; taplo lsp stdio.\nOverride with [lsp.rust] command=[\"rust-analyzer\"] or enabled=false.\nRemote hosts: [[remote.hosts]] id=\"dev\" destination=\"user@host\" root=\"/abs/path\";\naddress, port, user and keys stay in ~/.ssh/config.\n\nkeymap.toml example:\n[[bind]]\nkey = \"ctrl+s\"\ncommand = \"settings.save\"\nwhen = \"settings\"\nAn empty command removes the binding.\n\nNo environment secret values are read by this editor. Config drafts are not\nsaved in sessions. Unrelated sections/comments are preserved as typed.\nFiles over 1 MiB and symlink files are not edited. PgUp/PgDn scroll help/errors.";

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
            message: "Open a configuration file to edit. Nothing is applied live.".into(),
            editor_area: Rect::default(),
        }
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
            .context("user configuration directory is unavailable")?;
        let (document, text) = Document::load(dir, kind)?;
        self.editor = EditorPane::draft(kind.name(), &text);
        self.message = if document.missing() {
            "New file: Ctrl+S validates and creates it."
        } else {
            "Editing a draft. Ctrl+S validates and saves; restart to apply."
        }
        .into();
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
            .context("open config.toml or keymap.toml first")?
            .save(&text)?;
        self.restart_required = true;
        self.message = "Saved. Restart required; active runtime configuration is unchanged.".into();
        self.error = None;
        Ok(())
    }
    fn perform(&mut self, action: Pending) -> Result<()> {
        match action {
            Pending::Open(kind) => self.open(kind),
            Pending::Reload => self.open(
                self.document
                    .as_ref()
                    .context("no configuration file is open")?
                    .kind,
            ),
            Pending::Close => {
                self.document = None;
                self.editor = EditorPane::draft("settings", "");
                self.help = true;
                Ok(())
            }
            Pending::Leave => {
                self.message =
                    "Draft resolved. Repeat the navigation/close/quit command to continue.".into();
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
    fn report(&mut self, result: Result<()>, ctx: &mut Ctx) {
        if let Err(error) = result {
            self.error = Some(format!("{error:#}"));
            self.pending = None;
            self.info_scroll = 0;
            self.message =
                "Settings operation failed. Review the details; Esc returns to editing.".into();
            ctx.notify(self.message.clone());
        }
    }
}

pub fn commands() -> Vec<CommandSpec> {
    [
        ("settings.config", "Settings: edit config.toml", "settings"),
        (
            "settings.keymap",
            "Settings: edit keymap.toml",
            "settings-keymap",
        ),
        (
            "settings.save",
            "Settings: validate and save (restart required)",
            "settings-save",
        ),
        (
            "settings.reload",
            "Settings: reload from disk",
            "settings-reload",
        ),
        ("settings.close", "Settings: close draft", "settings-close"),
        (
            "settings.help",
            "Settings: help and defaults",
            "settings-help",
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
        [
            ("Ctrl+S", "validate/save"),
            ("F1", "help"),
            ("Alt+←/→", "config/keymap"),
        ]
        .into_iter()
        .map(|(a, b)| (a.into(), b.into()))
        .collect()
    }
    fn menu(&self) -> Vec<MenuItem> {
        [
            ("c", "config.toml", "settings.config"),
            ("k", "keymap.toml", "settings.keymap"),
            ("b", "save", "settings.save"),
            ("r", "reload", "settings.reload"),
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
        ctx.notify(
            "Unsaved settings: save or discard the draft, then repeat navigation. Esc cancels.",
        );
        false
    }
    // Deliberately use Pane's null save_state: drafts (possibly secret-bearing) never enter sessions.
    fn render(&mut self, area: Rect, buf: &mut Buffer, focused: bool) {
        let name = self
            .document
            .as_ref()
            .map(|d| d.kind.name())
            .unwrap_or("overview");
        let header = format!(
            "Settings: {name}{} | {}",
            if self.dirty() { " * unsaved" } else { "" },
            if self.restart_required {
                "RESTART REQUIRED — active settings unchanged"
            } else {
                "no live reload"
            }
        );
        Paragraph::new(header)
            .style(Style::default().fg(Color::Cyan))
            .render(
                Rect::new(area.x, area.y, area.width, area.height.min(1)),
                buf,
            );
        let path = self
            .document
            .as_ref()
            .map(|d| d.path.display().to_string())
            .or_else(|| self.dir.as_ref().map(|d| d.display().to_string()))
            .unwrap_or("configuration directory unavailable".into());
        Paragraph::new(path).render(
            Rect::new(
                area.x,
                area.y.saturating_add(1),
                area.width,
                area.height.saturating_sub(1).min(1),
            ),
            buf,
        );
        let body = Rect::new(
            area.x,
            area.y.saturating_add(2),
            area.width,
            area.height.saturating_sub(3),
        );
        self.editor_area = Rect::new(0, 2, body.width, body.height);
        if let Some(error) = &self.error {
            Paragraph::new(format!("Operation failed — Esc: return\n\n{error}"))
                .wrap(Wrap { trim: false })
                .scroll((self.info_scroll, 0))
                .render(body, buf);
        } else if self.pending.is_some() {
            Paragraph::new("Unsaved settings draft\n\ns: validate and save\nd: discard draft changes\nEsc: cancel\n\nFor workspace navigation/quit, repeat the command after resolving this prompt.").wrap(Wrap{trim:false}).render(body,buf);
        } else if self.help || self.document.is_none() {
            let paths = self
                .dir
                .as_ref()
                .map(|d| {
                    format!(
                        "Config: {}\nKeys: {}\n\n",
                        d.join("config.toml").display(),
                        d.join("keymap.toml").display()
                    )
                })
                .unwrap_or_default();
            Paragraph::new(format!("{paths}{HELP}"))
                .wrap(Wrap { trim: false })
                .scroll((self.info_scroll, 0))
                .render(body, buf);
        } else {
            self.editor.render(body, buf, focused);
        }
        if area.height > 2 {
            Paragraph::new(self.message.as_str())
                .render(Rect::new(area.x, area.bottom() - 1, area.width, 1), buf);
        }
    }
    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        let result = match id {
            "settings.config" => Some(self.request(Pending::Open(FileKind::Config))),
            "settings.keymap" => Some(self.request(Pending::Open(FileKind::Keymap))),
            "settings.save" | "editor.save" => Some(if self.pending.is_some() {
                self.resolve(true)
            } else {
                self.save()
            }),
            "settings.reload" => Some(self.request(Pending::Reload)),
            "settings.close" => Some(self.request(Pending::Close)),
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
        self.error.is_some()
            || self.pending.is_some()
            || (self.document.is_some() && (self.help || self.editor.wants_esc()))
    }
    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if self.error.is_some() {
            match key.code {
                KeyCode::Esc => self.error = None,
                KeyCode::PageDown => self.info_scroll = self.info_scroll.saturating_add(8),
                KeyCode::PageUp => self.info_scroll = self.info_scroll.saturating_sub(8),
                _ => {}
            }
            return Handled::Yes;
        }
        if self.pending.is_some() {
            let result = match key.code {
                KeyCode::Char('s') => self.resolve(true),
                KeyCode::Char('d') => self.resolve(false),
                KeyCode::Esc => {
                    self.pending = None;
                    Ok(())
                }
                _ => Ok(()),
            };
            self.report(result, ctx);
            return Handled::Yes;
        }
        if key.code == KeyCode::F(1) {
            self.help = !self.help;
            self.info_scroll = 0;
            return Handled::Yes;
        }
        if key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL) {
            let result = self.save();
            self.report(result, ctx);
            return Handled::Yes;
        }
        if self.help || self.document.is_none() {
            let result = match key.code {
                KeyCode::Char('c') => self.request(Pending::Open(FileKind::Config)),
                KeyCode::Char('k') => self.request(Pending::Open(FileKind::Keymap)),
                KeyCode::Esc => {
                    self.help = false;
                    Ok(())
                }
                KeyCode::PageDown => {
                    self.info_scroll = self.info_scroll.saturating_add(8);
                    Ok(())
                }
                KeyCode::PageUp => {
                    self.info_scroll = self.info_scroll.saturating_sub(8);
                    Ok(())
                }
                _ => Ok(()),
            };
            self.report(result, ctx);
            return Handled::Yes;
        }
        if matches!(key.code, KeyCode::Char('/' | '_'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            ctx.notify("TOML comments use #; generic // comment toggling is disabled here");
            return Handled::Yes;
        }
        self.editor.handle_key(key, ctx)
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
        if self.pending.is_some() || self.error.is_some() || self.help || self.document.is_none() {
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

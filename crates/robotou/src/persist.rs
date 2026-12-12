//! Saving and restoring sessions: turning an [`App`] into a [`SessionFile`] and back.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::Context;
use robotou_core::keymap::{user_keymap_path, Keymap};
use robotou_core::session::{load_session, session_path, BoxRecord, PaneRecord, SessionFile};
use robotou_core::t;
use robotou_core::{Pane, PaneId, PaneKind, Workspace};
use robotou_lsp::{LspConfig, LspManager};

use crate::app::{App, BoxArea, DockKind, DockPanes, Launcher};
use crate::panes::make_pane;

/// Shows robotou's text in the language `[ui] language` of `config_text` picks (the system's
/// when it is not set or not valid). The error of an invalid setting, if any.
pub fn set_language(config_text: &str) -> Option<String> {
    match robotou_core::i18n::setting_from_toml(config_text) {
        Ok(setting) => {
            let lang = robotou_core::i18n::resolve(setting.as_deref()).unwrap_or_default();
            robotou_core::i18n::set(lang);
            None
        }
        Err(err) => {
            robotou_core::i18n::set(robotou_core::i18n::system());
            Some(err)
        }
    }
}

/// Starts the app for real: keys from defaults plus the user keymap, then the saved session
/// unless `fresh`. A session that cannot be read starts fresh with a message.
pub fn start(
    session_name: &str,
    fresh: bool,
    local_link: Option<std::sync::Arc<robotou_remote::HostLink>>,
    session_lock: Option<crate::workspaces::SessionLock>,
) -> App {
    start_with_setup(session_name, fresh, local_link, session_lock, true, |_| {})
}

/// Starts a local or named session for an explicit workspace operand. Its saved remote reopen is
/// not started: the operand is opened by the caller through the ordinary in-app command path.
pub fn start_without_reopen(
    session_name: &str,
    fresh: bool,
    local_link: Option<std::sync::Arc<robotou_remote::HostLink>>,
    session_lock: Option<crate::workspaces::SessionLock>,
) -> App {
    start_with_setup(session_name, fresh, local_link, session_lock, false, |_| {})
}

#[cfg(test)]
pub(crate) fn start_for_test(
    session_name: &str,
    fresh: bool,
    session_lock: Option<crate::workspaces::SessionLock>,
    setup: impl FnOnce(&mut App),
) -> App {
    start_with_setup(session_name, fresh, None, session_lock, true, setup)
}

#[cfg(test)]
pub(crate) fn start_without_reopen_for_test(
    session_name: &str,
    fresh: bool,
    session_lock: Option<crate::workspaces::SessionLock>,
    setup: impl FnOnce(&mut App),
) -> App {
    start_with_setup(session_name, fresh, None, session_lock, false, setup)
}

fn start_with_setup(
    session_name: &str,
    fresh: bool,
    local_link: Option<std::sync::Arc<robotou_remote::HostLink>>,
    session_lock: Option<crate::workspaces::SessionLock>,
    restore_reopen: bool,
    setup: impl FnOnce(&mut App),
) -> App {
    // First, so that every message from here on is in it.
    let config_text = user_config_text();
    let language_notice = set_language(&config_text);
    let mut notice: Option<String> = None;
    let (mut keymap, preset_notice) = preset_keymap(&config_text);
    if preset_notice.is_some() {
        notice = preset_notice;
    }
    if let Some(path) = user_keymap_path().filter(|p| p.exists()) {
        let merged = fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| keymap.merge_toml(&text).map_err(|e| e.to_string()));
        if let Err(err) = merged {
            tracing::warn!("keymap.toml ignored: {err}");
            notice = Some(t!("keymap.toml ignored: {err}", err));
        }
    }

    // Before the app is made: its tree follows changes only when this is set by then.
    let watch_notice = match files_watch(&config_text) {
        Ok(watch) => {
            robotou_files::tree::set_watch_new_trees(watch.unwrap_or(true));
            None
        }
        Err(err) => Some(err),
    };
    // Set when the saved session must not be written over (it is a remote workspace).
    let mut keep_saved = false;
    // The remote workspace that was open when this session was left.
    let mut reopen = None;
    let mut app = if fresh {
        App::fresh(keymap, session_name)
    } else {
        match load_named_file(session_name) {
            Ok(Some(mut file)) => match check_openable(&file, session_name) {
                Ok(()) => {
                    reopen = file.reopen.clone();
                    if reopen.is_some() {
                        use_local_fallback_for_missing_remote_backdrop(&mut file);
                    }
                    App::from_session(file, session_name, keymap)
                }
                Err(err) => {
                    notice = Some(t!("{err}; this local workspace is not saved over it (session save <name> keeps it)", err = format!("{err:#}")));
                    keep_saved = true;
                    App::fresh(keymap, session_name)
                }
            },
            Ok(None) => App::fresh(keymap, session_name),
            Err(err) => {
                tracing::warn!("saved session {session_name} not loaded: {err:#}");
                notice = Some(t!("saved session was invalid; started fresh"));
                App::fresh(keymap, session_name)
            }
        }
    };
    app.persist = !keep_saved;
    app.session_lock = session_lock;
    app.session_reopen = restore_reopen.then(|| reopen.clone()).flatten();
    let (config, lsp_notice) = user_lsp_config();
    let root = app.files_root();
    app.local_link = local_link.clone();
    app = app.with_lsp(LspManager::with_spawner(
        config,
        root.clone(),
        crate::remote::local_lsp_spawner(local_link),
    ));
    // The agent reads its providers and `[agent]` section from the same config file.
    let config_text = user_config_text();
    let mut remote_notice = None;
    match robotou_remote::hosts::profiles_from_toml(&config_text) {
        Ok(hosts) => app.remote.hosts = hosts,
        Err(err) => {
            tracing::warn!("remote hosts ignored: {err}");
            remote_notice = Some(t!("remote hosts ignored: {err}", err));
        }
    }
    let files_notice = match files_icons(&config_text) {
        Ok(icons) => {
            robotou_files::icons::set_shown(icons.unwrap_or(true));
            None
        }
        Err(err) => Some(err),
    };
    let files_notice = files_notice.or(watch_notice);
    let hints_notice = match ui_hints(&config_text) {
        Ok(mode) => {
            if let Some(dir) = robotou_core::config::data_dir() {
                app.hint_learning = crate::hintbar::Learning::load(mode, dir.join("hints.json"));
            } else {
                app.hint_learning.mode = mode;
            }
            None
        }
        Err(err) => Some(err),
    };
    let tooltips_notice = match ui_tooltips(&config_text) {
        Ok(on) => {
            app.tooltips = on;
            None
        }
        Err(err) => Some(err),
    };
    let scrollbars_notice = match ui_scrollbars(&config_text) {
        Ok(on) => {
            app.scrollbars = on;
            None
        }
        Err(err) => Some(err),
    };
    let status_metrics_notice = match ui_status_metrics(&config_text) {
        Ok(config) => {
            app.apply_status_metrics_config(config);
            None
        }
        Err(err) => Some(err),
    };
    let terminal_notice = match terminal_keep_running(&config_text) {
        Ok(keep) => {
            if keep.unwrap_or(true) && robotou_term::kept::available() {
                app.run_on_terminal("term.keep_running", &["on".into()]);
            }
            None
        }
        Err(err) => Some(err),
    };
    let update_notice = match crate::update::settings_from_toml(&config_text) {
        Ok(settings) => {
            app.remote.deploy.auto = settings.server;
            app.update_check = crate::update::check_in_background(settings);
            app.updates.whats_new = crate::update::whats_new_in_background();
            None
        }
        Err(err) => Some(err),
    };
    if let (Some(config), Some(data)) = (
        robotou_core::config::config_dir(),
        robotou_core::config::data_dir(),
    ) {
        app.load_plugins(crate::plugins::Plugins::at(&config, &data, &config_text));
    }
    app.run_command("browser.configure", vec![config_text.clone()]);
    app.run_command("preview.configure", vec![config_text.clone()]);
    app.run_command(
        "agent.configure",
        vec![root.to_string_lossy().into_owned(), config_text],
    );
    let tmux_notice = robotou_term::kept::left_in_tmux().then(|| {
        t!("terminals of an older robotou still run in tmux; see them with: tmux -L robotou attach")
    });
    if let Some(message) = notice
        .or(lsp_notice)
        .or(remote_notice)
        .or(language_notice)
        .or(files_notice)
        .or(hints_notice)
        .or(tooltips_notice)
        .or(scrollbars_notice)
        .or(status_metrics_notice)
        .or(terminal_notice)
        .or(update_notice)
        .or(tmux_notice)
    {
        app.notify(message);
    }
    setup(&mut app);
    // A new session is written at once, so `robotou --session <Tab>` in another shell offers it
    // while this one runs (not only after it quits).
    if session_path(session_name).is_some_and(|path| !path.exists()) {
        if let Err(err) = app.save_new_now() {
            tracing::warn!("new session {session_name} not saved: {err:#}");
        }
    }
    // Resume: the remote workspace that was open, and its terminals on the host.
    if let Some(reopen) = reopen.filter(|_| restore_reopen) {
        app.remote.reopen_terminals = reopen.terminals.clone();
        app.session_place = Some((reopen.target.clone(), reopen.root.clone()));
        app.remote_open_at(&reopen.target, Some(reopen.root));
    }
    app
}

/// `[terminal] keep_running` of a `config.toml` text: whether local terminals are kept, so
/// `detach` leaves them running; `None` when it is not set (on).
pub fn terminal_keep_running(text: &str) -> Result<Option<bool>, String> {
    let value: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    match value.get("terminal").and_then(|t| t.get("keep_running")) {
        None => Ok(None),
        Some(toml::Value::Boolean(on)) => Ok(Some(*on)),
        Some(_) => Err(t!("[terminal] keep_running must be true or false")),
    }
}

/// `[ui] hints` of a `config.toml` text: smart (the default), always or off.
pub fn ui_hints(text: &str) -> Result<crate::hintbar::HintsMode, String> {
    let value: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    match value.get("ui").and_then(|ui| ui.get("hints")) {
        None => Ok(crate::hintbar::HintsMode::Smart),
        Some(toml::Value::String(name)) => crate::hintbar::HintsMode::parse(name)
            .ok_or_else(|| t!("[ui] hints must be smart, always or off")),
        Some(_) => Err(t!("[ui] hints must be smart, always or off")),
    }
}

/// `[ui] tooltips` of a `config.toml` text: whether resting the pointer shows tooltips (true
/// when not set).
pub fn ui_tooltips(text: &str) -> Result<bool, String> {
    let value: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    match value.get("ui").and_then(|ui| ui.get("tooltips")) {
        None => Ok(true),
        Some(toml::Value::Boolean(on)) => Ok(*on),
        Some(_) => Err(t!("[ui] tooltips must be true or false")),
    }
}

/// `[ui] scrollbars`: auto (the default) or off.
pub fn ui_scrollbars(text: &str) -> Result<bool, String> {
    let value: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    match value.get("ui").and_then(|ui| ui.get("scrollbars")) {
        None => Ok(true),
        Some(toml::Value::String(name)) if name == "auto" => Ok(true),
        Some(toml::Value::String(name)) if name == "off" => Ok(false),
        Some(_) => Err(t!("[ui] scrollbars must be auto or off")),
    }
}

/// `[ui] status_metrics*` of a `config.toml` text: live target-host telemetry toggles and poll
/// interval (`1..=60` seconds, default `2`).
pub fn ui_status_metrics(text: &str) -> Result<crate::host_metrics::StatusMetricsConfig, String> {
    let value: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut cfg = crate::host_metrics::StatusMetricsConfig::default();
    let Some(ui) = value.get("ui").and_then(toml::Value::as_table) else {
        return Ok(cfg);
    };
    let parse_bool = |key: &str, out: &mut bool| -> Result<(), String> {
        match ui.get(key) {
            None => Ok(()),
            Some(toml::Value::Boolean(on)) => {
                *out = *on;
                Ok(())
            }
            Some(_) => Err(t!("[ui] {key} must be true or false", key)),
        }
    };
    parse_bool("status_metrics", &mut cfg.enabled)?;
    parse_bool("status_metrics_cpu", &mut cfg.cpu)?;
    parse_bool("status_metrics_mem", &mut cfg.mem)?;
    parse_bool("status_metrics_io", &mut cfg.io)?;
    parse_bool("status_metrics_net", &mut cfg.net)?;
    parse_bool("status_metrics_battery", &mut cfg.battery)?;
    parse_bool("status_metrics_rtt", &mut cfg.rtt)?;
    match ui.get("status_metrics_interval") {
        None => {}
        Some(toml::Value::Integer(n))
            if (crate::host_metrics::MIN_INTERVAL_SECS as i64
                ..=crate::host_metrics::MAX_INTERVAL_SECS as i64)
                .contains(n) =>
        {
            cfg.interval_secs = *n as u64;
        }
        Some(_) => {
            return Err(t!(
                "[ui] status_metrics_interval must be an integer from 1 to 60"
            ));
        }
    }
    Ok(cfg)
}

/// `[files] icons` of a `config.toml` text: whether the files tree shows icons; `None` when it
/// is not set.
pub fn files_icons(text: &str) -> Result<Option<bool>, String> {
    let value: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    match value.get("files").and_then(|files| files.get("icons")) {
        None => Ok(None),
        Some(toml::Value::Boolean(on)) => Ok(Some(*on)),
        Some(_) => Err(t!("[files] icons must be true or false")),
    }
}

/// `[files] watch` of a `config.toml` text: whether the files tree follows changes on disk (and
/// on a host); `None` when it is not set (on).
pub fn files_watch(text: &str) -> Result<Option<bool>, String> {
    let value: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    match value.get("files").and_then(|files| files.get("watch")) {
        None => Ok(None),
        Some(toml::Value::Boolean(on)) => Ok(Some(*on)),
        Some(_) => Err(t!("[files] watch must be true or false")),
    }
}

/// The key table `[keys] preset` of `config.toml` names, and a notice when it names none known
/// (the JetBrains table is used then).
pub fn preset_keymap(config_toml: &str) -> (Keymap, Option<String>) {
    let name = config_toml
        .parse::<toml::Table>()
        .ok()
        .and_then(|table| {
            table
                .get("keys")?
                .get("preset")?
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_default();
    match Keymap::preset(&name) {
        Some(keymap) => (keymap, None),
        None => (
            Keymap::defaults(),
            Some(t!(
                "unknown key preset {name}: use jetbrains or vscode",
                name
            )),
        ),
    }
}

/// The text of `config.toml` in the config directory, or an empty text when there is none.
pub fn user_config_text() -> String {
    robotou_core::config::config_path()
        .filter(|path| path.exists())
        .and_then(|path| fs::read_to_string(path).ok())
        .unwrap_or_default()
}

/// The language-server table: the defaults with the `[lsp.*]` tables of `config.toml` in the
/// config directory applied. A file that does not parse is ignored with a notice.
fn user_lsp_config() -> (LspConfig, Option<String>) {
    let path = robotou_core::config::config_path();
    let Some(path) = path.filter(|p| p.exists()) else {
        return (LspConfig::defaults(), None);
    };
    let parsed = fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|text| LspConfig::from_toml(&text).map_err(|e| e.to_string()));
    match parsed {
        Ok(config) => (config, None),
        Err(err) => {
            tracing::warn!("config.toml ignored: {err}");
            (
                LspConfig::defaults(),
                Some(t!("config.toml ignored: {err}", err)),
            )
        }
    }
}

/// Reads the session file of `name`. `Ok(None)` when there is no such file yet.
fn load_named_file(name: &str) -> anyhow::Result<Option<SessionFile>> {
    let path = session_path(name).context(t!("no home directory for sessions"))?;
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(load_session(&path)?))
}

impl App {
    /// Builds an app from a saved session.
    pub fn from_session(file: SessionFile, session_name: &str, keymap: Keymap) -> App {
        let (ws, panes, docks, boxes) = restore_parts(file);
        let mut app = App::assemble(ws, panes, docks, keymap, session_name.to_string());
        app.boxes = boxes;
        app
    }

    /// Replaces the workspace and panes with a saved session.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn apply_session(&mut self, file: SessionFile) {
        if self.remote.workspace.is_some() {
            self.remote_close();
            if self.remote.workspace.is_some() {
                return;
            }
        }
        self.remote.cancel_opening();
        self.cancel_debug_start();
        // Only now: this stops running SQL.
        self.prepare_panes_to_close();
        self.file_web.retire_workspace();
        self.workspace_changed();
        let (ws, mut panes, docks, boxes) = restore_parts(file);
        App::attach_publication_hooks(&self.local_publication_gate, panes.values_mut());
        self.ws = ws;
        self.panes = panes;
        self.docks = docks;
        self.focus = crate::app::Focus::Center;
        // The boxes are the new session's: the old ones' pane ids may be others' now.
        self.modal = None;
        self.boxes = boxes;
        self.zoomed = false;
    }

    /// Captures the whole state: tabs, layouts, docks and every pane's saved state.
    pub fn capture(&self) -> SessionFile {
        let preview_ids: HashSet<PaneId> = self
            .panes
            .iter()
            .filter(|(_, pane)| pane.kind() == PaneKind::Preview)
            .map(|(id, _)| *id)
            .collect();
        let mut records: Vec<PaneRecord> = self
            .panes
            .iter()
            .filter(|(id, _)| !preview_ids.contains(id))
            .map(|(id, pane)| PaneRecord {
                id: *id,
                kind: pane.kind(),
                // While a remote workspace is shown, the session keeps the local panes.
                state: self
                    .remote
                    .local_state(*id)
                    .unwrap_or_else(|| pane.save_state()),
            })
            .collect();
        let mut file = SessionFile::capture(&self.ws, Vec::new());
        for tab in &mut file.tabs {
            for id in &preview_ids {
                if tab.layout.contains(*id) && !tab.layout.remove(*id) {
                    records.push(PaneRecord {
                        id: *id,
                        kind: PaneKind::Editor,
                        state: serde_json::Value::Null,
                    });
                }
            }
            if !tab.layout.contains(tab.focus) {
                if let Some(first) = tab.layout.pane_ids().first().copied() {
                    tab.focus = first;
                }
            }
        }
        records.sort_by_key(|r| r.id);
        file.panes = records;
        file.reopen = self.remote_reopen();
        // The DB box keeps its consoles, with their drafts and connections, and the Mail box its
        // folder, message or draft.
        file.boxes = [Launcher::Db, Launcher::Mail]
            .into_iter()
            .filter_map(|launcher| {
                self.boxes.get(&launcher).map(|area| BoxRecord {
                    name: launcher.label().to_string(),
                    layout: area.layout.clone(),
                    focus: area.focus,
                })
            })
            .collect();
        file
    }

    /// Creates the current session without replacing a file made concurrently.
    fn save_new_now(&self) -> anyhow::Result<()> {
        if !self.persist {
            return Ok(());
        }
        let lock = self.session_lock.as_ref().context(t!(
            "session {name} is open in a running robotou",
            name = self.session_name
        ))?;
        let text = serde_json::to_string_pretty(&self.capture())?;
        crate::workspaces::create_session(&self.session_name, lock, text.as_bytes())
    }

    /// Saves under the current session name. Does nothing when persistence is off.
    pub fn save_now(&self) -> anyhow::Result<()> {
        if !self.persist {
            return Ok(());
        }
        let lock = self.session_lock.as_ref().context(t!(
            "session {name} is open in a running robotou",
            name = self.session_name
        ))?;
        let text = serde_json::to_string_pretty(&self.capture())?;
        crate::workspaces::save_owned_session(&self.session_name, lock, text.as_bytes())
    }
}

fn use_local_fallback_for_missing_remote_backdrop(file: &mut SessionFile) {
    let Some(fallback) = std::env::current_dir().ok().filter(|path| path.is_dir()) else {
        return;
    };
    for record in &mut file.panes {
        if record.kind != PaneKind::Files {
            continue;
        }
        let missing = record
            .state
            .get("root")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|root| !Path::new(root).is_dir());
        if missing {
            if let Some(state) = record.state.as_object_mut() {
                state.insert(
                    "root".into(),
                    serde_json::Value::String(fallback.to_string_lossy().into_owned()),
                );
            }
        }
    }
}

/// Refuses sessions this build cannot open. A remote workspace is never opened as a local one:
/// its panes would show and change local files while claiming to be on another host.
pub fn check_openable(file: &SessionFile, name: &str) -> anyhow::Result<()> {
    if !file.target.is_local() {
        anyhow::bail!(t!(
            "session {name} is a remote workspace ({target}), which this build cannot open yet",
            name,
            target = file.target.label()
        ));
    }
    Ok(())
}

/// Rebuilds the workspace, panes and dock ids from a saved session. Dock panes are found by
/// their kind, so their ids survive the round trip. Missing panes are replaced, orphans dropped.
type Restored = (
    Workspace,
    HashMap<PaneId, Box<dyn Pane>>,
    DockPanes,
    HashMap<Launcher, BoxArea>,
);

fn restore_parts(mut file: SessionFile) -> Restored {
    let saved_boxes = std::mem::take(&mut file.boxes);
    let (mut ws, records) = file.into_parts();
    // Tabs robotou no longer has (office, mail); their panes go with the unused ones below.
    // The mail panel is in the Mail box now.
    ws.drop_retired_tabs();
    // The SQL tab became consoles (now in the DB box), drafts and connections kept.
    ws.fold_tab_into("sql", "code");
    // Mail had a tab for each folder, message and draft; now it has one.
    let mail: Vec<PaneId> = ws
        .pane_ids()
        .into_iter()
        .filter(|id| {
            let mut found = records.iter();
            found.any(|r| r.id == *id && r.kind == PaneKind::Mail)
        })
        .collect();
    for id in mail.iter().skip(1) {
        for tab in &mut ws.tabs {
            if tab.layout.contains(*id) {
                tab.layout.remove(*id);
            }
        }
    }
    let mut panes: HashMap<PaneId, Box<dyn Pane>> = HashMap::new();
    for record in &records {
        panes.insert(record.id, make_pane(&record.kind, &record.state));
    }

    let docks = DockPanes {
        files: dock_id(&records, DockKind::Files.pane_kind(), &mut ws, &mut panes),
        git: dock_id(&records, DockKind::Git.pane_kind(), &mut ws, &mut panes),
        db: dock_id(&records, PaneKind::SqlPanel, &mut ws, &mut panes),
        mail: dock_id(&records, PaneKind::MailPanel, &mut ws, &mut panes),
        terminal: dock_id(
            &records,
            DockKind::Terminal.pane_kind(),
            &mut ws,
            &mut panes,
        ),
        agent: dock_id(&records, DockKind::Agent.pane_kind(), &mut ws, &mut panes),
    };

    // The SQL consoles go to the DB box and the mail pane to the Mail box: their own, then
    // those a tab of an older session has.
    let mut boxes = HashMap::new();
    for (launcher, kind, panel, most) in [
        (Launcher::Db, PaneKind::Sql, docks.db, usize::MAX),
        (Launcher::Mail, PaneKind::Mail, docks.mail, 1),
    ] {
        let saved = saved_boxes.iter().find(|b| b.name == launcher.label());
        let moved = take_box_panes(&mut ws, &mut panes, &kind, saved, most);
        if !moved.is_empty() {
            let focus = saved.map_or(moved[0], |b| b.focus);
            boxes.insert(launcher, BoxArea::beside(panel, &moved, focus));
        }
    }

    for tab in &mut ws.tabs {
        for id in tab.layout.pane_ids() {
            panes.entry(id).or_insert_with(|| {
                tracing::warn!(
                    "session has no record for pane {}; using an empty pane",
                    id.0
                );
                make_pane(
                    &PaneKind::Placeholder("empty".into()),
                    &serde_json::Value::Null,
                )
            });
        }
        if !tab.layout.contains(tab.focus) {
            if let Some(first) = tab.layout.pane_ids().first().copied() {
                tab.focus = first;
            }
        }
    }

    let live: HashSet<PaneId> = ws
        .pane_ids()
        .into_iter()
        .chain(DockKind::ALL.map(|k| docks.get(k)))
        // The db and mail panels live in their boxes, not among the docks.
        .chain([docks.db, docks.mail])
        .chain(boxes.values().flat_map(BoxArea::pane_ids))
        .collect();
    panes.retain(|id, _| live.contains(id));
    (ws, panes, docks, boxes)
}

/// The panes of `kind` (at most `most`) for a launcher's box: those its saved box had, then those
/// in the tabs, taken out of them. A tab left empty keeps an empty editor.
fn take_box_panes(
    ws: &mut Workspace,
    panes: &mut HashMap<PaneId, Box<dyn Pane>>,
    kind: &PaneKind,
    saved: Option<&BoxRecord>,
    most: usize,
) -> Vec<PaneId> {
    let is_kind = |panes: &HashMap<PaneId, Box<dyn Pane>>, id: &PaneId| {
        panes.get(id).is_some_and(|p| p.kind() == *kind)
    };
    let mut found: Vec<PaneId> = saved
        .map(|b| b.layout.pane_ids())
        .unwrap_or_default()
        .into_iter()
        .filter(|id| is_kind(panes, id))
        .take(most)
        .collect();
    for index in 0..ws.tabs.len() {
        for id in ws.tabs[index].layout.pane_ids() {
            if !is_kind(panes, &id) || found.contains(&id) {
                continue;
            }
            if ws.tabs[index].layout.pane_ids().len() == 1 {
                let editor = ws.alloc_pane_id();
                panes.insert(
                    editor,
                    make_pane(&PaneKind::Editor, &serde_json::Value::Null),
                );
                ws.tabs[index].layout.stack_onto(id, editor);
            }
            ws.tabs[index].layout.remove(id);
            if found.len() < most {
                found.push(id);
            }
        }
    }
    found
}

fn dock_id(
    records: &[PaneRecord],
    pane_kind: PaneKind,
    ws: &mut Workspace,
    panes: &mut HashMap<PaneId, Box<dyn Pane>>,
) -> PaneId {
    if let Some(record) = records.iter().find(|r| r.kind == pane_kind) {
        return record.id;
    }
    let id = ws.alloc_pane_id();
    panes.insert(id, make_pane(&pane_kind, &serde_json::Value::Null));
    id
}

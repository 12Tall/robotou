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

fn configure_addons(run_startup_migration: bool) -> String {
    let text = if run_startup_migration {
        crate::addons::migrate_legacy_mail_config(crate::addons::legacy_profile_existed)
            .unwrap_or_else(|error| {
                tracing::warn!("Mail compatibility enablement was not saved: {error}");
                user_config_text()
            })
    } else {
        user_config_text()
    };
    if let Err(error) = crate::addons::configure(&text) {
        tracing::warn!("add-on settings ignored: {error}");
    }
    text
}

pub(crate) enum Reopen {
    Saved,
    ExplicitOperand,
    Folder(std::path::PathBuf),
    Recent { target: String, root: String },
}

/// Starts the app for real: keys from defaults plus the user keymap, then the saved session
/// unless `fresh`. A session that cannot be read starts fresh with a message.
pub fn start(
    session_name: &str,
    fresh: bool,
    local_link: Option<std::sync::Arc<robotou_remote::HostLink>>,
    session_lock: Option<crate::workspaces::SessionLock>,
) -> App {
    start_with_setup(
        session_name,
        fresh,
        local_link,
        session_lock,
        Reopen::Saved,
        true,
        |_| {},
    )
}

/// Starts an automatic session for an explicitly requested local folder.
pub(crate) fn start_folder(
    session_name: &str,
    fresh: bool,
    local_link: Option<std::sync::Arc<robotou_remote::HostLink>>,
    session_lock: Option<crate::workspaces::SessionLock>,
    root: std::path::PathBuf,
) -> App {
    start_with_setup(
        session_name,
        fresh,
        local_link,
        session_lock,
        Reopen::Folder(root),
        true,
        |_| {},
    )
}

/// Starts a local or named session for an explicit workspace operand. Its saved remote reopen is
/// not started: the operand is opened by the caller through the ordinary in-app command path.
pub fn start_without_reopen(
    session_name: &str,
    fresh: bool,
    local_link: Option<std::sync::Arc<robotou_remote::HostLink>>,
    session_lock: Option<crate::workspaces::SessionLock>,
) -> App {
    start_with_setup(
        session_name,
        fresh,
        local_link,
        session_lock,
        Reopen::ExplicitOperand,
        true,
        |_| {},
    )
}

#[cfg(test)]
pub(crate) fn start_for_test(
    session_name: &str,
    fresh: bool,
    session_lock: Option<crate::workspaces::SessionLock>,
    setup: impl FnOnce(&mut App),
) -> App {
    start_with_setup(
        session_name,
        fresh,
        None,
        session_lock,
        Reopen::Saved,
        true,
        setup,
    )
}

#[cfg(test)]
pub(crate) fn start_without_reopen_for_test(
    session_name: &str,
    fresh: bool,
    session_lock: Option<crate::workspaces::SessionLock>,
    setup: impl FnOnce(&mut App),
) -> App {
    start_with_setup(
        session_name,
        fresh,
        None,
        session_lock,
        Reopen::ExplicitOperand,
        true,
        setup,
    )
}

pub(crate) fn start_with_setup(
    session_name: &str,
    fresh: bool,
    local_link: Option<std::sync::Arc<robotou_remote::HostLink>>,
    mut session_lock: Option<crate::workspaces::SessionLock>,
    requested: Reopen,
    run_startup_migration: bool,
    setup: impl FnOnce(&mut App),
) -> App {
    // First, so that every message from here on is in the selected language. Only the process's
    // initial start attempts compatibility migration; workspace switches merely apply config.
    let config_text = configure_addons(run_startup_migration);
    // --fresh resets the workspace, not the identity of an existing owner. A
    // following named window uses this same path when replacing its local root.
    let saved_session = load_named_file(session_name);
    let language_notice = set_language(&config_text);
    let (keymap, mut notice) = configured_keymap(&config_text);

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
    let new_workspace = |keymap| match &requested {
        Reopen::Folder(root) => {
            App::fresh_with(keymap, session_name, &serde_json::json!({"root": root}))
        }
        _ => App::fresh(keymap, session_name),
    };
    let mut app = if fresh {
        if let (Ok(Some(file)), Some(lock)) = (&saved_session, session_lock.as_mut()) {
            if let Err(err) = lock.bind_saved(session_name, file) {
                notice = Some(t!("save failed: {err}", err));
                keep_saved = true;
            }
        }
        new_workspace(keymap)
    } else {
        match saved_session {
            Ok(Some(mut file)) => match check_openable(&file, session_name).and_then(|()| {
                crate::workspaces::check_local_root(&file, session_name)?;
                if let Reopen::Folder(root) = &requested {
                    crate::workspaces::validate_folder_file(&file, session_name, root)?;
                }
                if let Some(lock) = session_lock.as_mut() {
                    lock.bind_saved(session_name, &file)?;
                }
                Ok(())
            }) {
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
                    new_workspace(keymap)
                }
            },
            Ok(None) => new_workspace(keymap),
            Err(err) => {
                tracing::warn!("saved session {session_name} not loaded: {err:#}");
                notice = Some(t!("saved session was invalid; started fresh"));
                keep_saved = true;
                new_workspace(keymap)
            }
        }
    };
    app.persist = !keep_saved;
    app.session_lock = session_lock;
    let restore_reopen = !matches!(requested, Reopen::ExplicitOperand);
    if let Reopen::Recent { target, root } = requested {
        // Never dial a different saved target or carry its terminal names into the selection.
        if !reopen
            .as_ref()
            .is_some_and(|saved| saved.target == target && saved.root == root)
        {
            reopen = Some(robotou_core::session::RemoteReopen {
                target,
                root,
                terminals: Vec::new(),
            });
        }
    }
    // An explicit operand suppresses the old connection attempt, not its durable fallback:
    // a failed or interrupted open must not erase the previous named destination.
    app.session_reopen = reopen.clone();
    let (config, lsp_notice) = user_lsp_config();
    let root = app.files_root();
    app.local_link = local_link.clone();
    app = app.with_lsp(LspManager::with_spawner(
        config,
        root.clone(),
        crate::remote::local_lsp_spawner(local_link),
    ));
    if let Some(data) = robotou_core::config::data_dir() {
        app.set_lsp_project_directory(data.join("lsp-projects"));
    }
    // The agent reads its providers and `[agent]` section from the same config file.
    let config_text = user_config_text();
    app.launcher_order = ui_launcher_order(&config_text).unwrap_or_default();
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
    let terminal_notice = match terminal_config(&config_text) {
        Ok(config) => {
            let _ = robotou_term::history::install_initial_policy(
                config.suggestions,
                config.history_exclude.clone(),
            );
            let mut args = vec![if config.suggestions { "on" } else { "off" }.into()];
            args.extend(config.history_exclude);
            app.run_on_terminal("term.configure_suggestions", &args);
            terminal_notice
        }
        Err(err) => terminal_notice.or(Some(err)),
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
    #[cfg(any(target_os = "linux", windows))]
    app.configure_drafts();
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

pub fn set_terminal_suggestions(
    enabled: bool,
) -> anyhow::Result<robotou_core::terminal_config::TerminalConfig> {
    use crate::panes::settings::form::{Change, Seg};
    use crate::panes::settings::storage::{Document, FileKind};
    let dir = robotou_core::config::config_dir()
        .ok_or_else(|| anyhow::anyhow!(t!("configuration directory is unavailable")))?;
    let (mut document, text) = Document::load(&dir, FileKind::Config)?;
    let changed = crate::panes::settings::form::apply(
        &text,
        &Change::Set(
            vec![Seg::Key("terminal".into()), Seg::Key("suggestions".into())],
            toml_edit::Value::from(enabled),
        ),
    )?;
    document.save(&changed)?;
    terminal_config(&changed).map_err(anyhow::Error::msg)
}

pub fn terminal_config(
    text: &str,
) -> Result<robotou_core::terminal_config::TerminalConfig, String> {
    #[derive(serde::Deserialize, Default)]
    struct Config {
        #[serde(default)]
        terminal: robotou_core::terminal_config::TerminalConfig,
    }
    let config: Config = toml::from_str(text).map_err(|error| error.to_string())?;
    robotou_term::history::validate_patterns(&config.terminal.history_exclude)?;
    config.terminal.validate().map_err(str::to_string)?;
    Ok(config.terminal)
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

/// Unavailable add-ons retain their position across builds and profiles.
pub fn ui_launcher_order(text: &str) -> Result<Vec<String>, String> {
    let value: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    let Some(value) = value.get("ui").and_then(|ui| ui.get("launcher_order")) else {
        return Ok(Vec::new());
    };
    let invalid = || t!("Use unique launcher IDs separated by spaces. Settings stays last.");
    parse_launcher_order(value.as_str().ok_or_else(invalid)?)
}

pub(crate) fn parse_launcher_order(value: &str) -> Result<Vec<String>, String> {
    let invalid = || t!("Use unique launcher IDs separated by spaces. Settings stays last.");
    let mut order = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in value.split_whitespace() {
        let id = id.to_ascii_lowercase();
        if id == "settings" || crate::addons::id(&id).is_none() || !seen.insert(id.clone()) {
            return Err(invalid());
        }
        order.push(id);
    }
    Ok(order)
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
    parse_bool("status_metrics_temperature", &mut cfg.temperature)?;
    parse_bool("status_metrics_disk", &mut cfg.disk)?;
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

pub(crate) fn configured_keymap(config: &str) -> (Keymap, Option<String>) {
    let (mut keymap, mut notice) = preset_keymap(config);
    if let Some(path) = user_keymap_path().filter(|p| p.exists()) {
        let merged = fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|text| keymap.merge_toml(&text).map_err(|e| e.to_string()));
        if let Err(err) = merged {
            tracing::warn!("keymap.toml ignored: {err}");
            notice = Some(t!("keymap.toml ignored: {err}", err));
        }
    }
    (keymap, notice)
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
    let mut defaults = Keymap::defaults();
    crate::addons::apply_default_keys(&mut defaults);
    match Keymap::preset_from(&name, defaults) {
        Some(keymap) => (keymap, None),
        None => {
            let mut defaults = Keymap::defaults();
            crate::addons::apply_default_keys(&mut defaults);
            (
                defaults,
                Some(t!(
                    "unknown key preset {name}: use jetbrains, vscode or mac",
                    name
                )),
            )
        }
    }
}

/// The text of `config.toml` in the config directory, or an empty text when there is none.
pub fn user_config_text() -> String {
    robotou_core::config::user_config_text()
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
        let (ws, panes, docks, boxes, unresolved_boxes, preserved_boxes, preserved_records) =
            restore_parts(file);
        let mut app = App::assemble(ws, panes, docks, keymap, session_name.to_string());
        app.boxes = boxes;
        app.unresolved_boxes = unresolved_boxes;
        app.preserved_box_records = preserved_boxes;
        app.preserved_session_records = preserved_records;
        app.restore_terminal_root();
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
        let (ws, mut panes, docks, boxes, unresolved_boxes, preserved_boxes, preserved_records) =
            restore_parts(file);
        App::attach_publication_hooks(&self.local_publication_gate, panes.values_mut());
        self.ws = ws;
        self.panes = panes;
        self.docks = docks;
        self.tell_sql_panes(false);
        self.restore_terminal_root();
        self.focus = crate::app::Focus::Center;
        // The boxes are the new session's: the old ones' pane ids may be others' now.
        self.modal = None;
        self.boxes = boxes;
        self.unresolved_boxes = unresolved_boxes;
        self.preserved_box_records = preserved_boxes;
        self.preserved_session_records = preserved_records;
        self.zoomed = false;
    }

    fn restore_terminal_root(&mut self) {
        let root = self.files_root();
        if let Some(terminal) = self.terminal_pane_mut() {
            terminal.restore_workspace_root(root);
        }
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
            .map(|(id, pane)| {
                PaneRecord::new(
                    *id,
                    crate::addons::canonical_kind(pane.kind()),
                    // While a remote workspace is shown, the session keeps the local panes.
                    if *id == self.docks.agent && self.desk.chats.is_some() {
                        serde_json::Value::Null
                    } else {
                        self.remote
                            .local_state(*id)
                            .unwrap_or_else(|| pane.save_state())
                    },
                )
            })
            .collect();
        let mut file = SessionFile::capture(&self.ws, Vec::new());
        if let Some(lock) = self
            .session_lock
            .as_ref()
            .filter(|lock| lock.owns(&self.session_name))
        {
            lock.stamp(&mut file);
        }
        for tab in &mut file.tabs {
            for id in &preview_ids {
                if tab.layout.contains(*id) && !tab.layout.remove(*id) {
                    records.push(PaneRecord::new(
                        *id,
                        PaneKind::Editor,
                        serde_json::Value::Null,
                    ));
                }
            }
            if !tab.layout.contains(tab.focus) {
                if let Some(first) = tab.layout.pane_ids().first().copied() {
                    tab.focus = first;
                }
            }
        }
        let unresolved_box_panes: HashSet<PaneId> = self
            .unresolved_boxes
            .iter()
            .flat_map(|record| record.layout.pane_ids())
            .collect();
        for record in &mut records {
            if let Some(preserved) = self.preserved_session_records.get(&record.id) {
                if preserved.kind == record.kind
                    && (unresolved_box_panes.contains(&record.id)
                        || !crate::panes::addon_pane_has_factory(&record.kind))
                {
                    *record = preserved.clone();
                }
            }
        }
        for (id, record) in &self.preserved_session_records {
            if !records.iter().any(|item| item.id == *id) {
                records.push(record.clone());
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
                self.boxes.get(&launcher).map(|area| {
                    let mut record = self
                        .preserved_box_records
                        .get(&launcher)
                        .cloned()
                        .unwrap_or_else(|| {
                            BoxRecord::new(
                                launcher.label().to_string(),
                                area.layout.clone(),
                                area.focus,
                            )
                        });
                    record.layout = area.layout.clone();
                    record.focus = area.focus;
                    record
                })
            })
            .chain(self.unresolved_boxes.iter().cloned())
            .collect();
        file
    }

    /// Creates the current session without replacing a file made concurrently.
    fn save_new_now(&self) -> anyhow::Result<()> {
        self.save_chats()?;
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
        self.save_chats()?;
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
    Vec<BoxRecord>,
    HashMap<Launcher, BoxRecord>,
    HashMap<PaneId, PaneRecord>,
);

#[cfg(test)]
pub(crate) fn box_has_unavailable_panes(record: &BoxRecord, panes: &[PaneRecord]) -> bool {
    record.layout.pane_ids().into_iter().any(|id| {
        let Some(pane) = panes.iter().find(|pane| pane.id == id) else {
            return true;
        };
        let kind = crate::addons::canonical_kind(pane.kind.clone());
        match record.name.as_str() {
            "mail" => {
                !(matches!(
                    &kind,
                    PaneKind::Addon { addon, view }
                        if addon.as_str() == "mail"
                            && matches!(view.as_str(), "main" | "panel")
                ) && crate::panes::addon_pane_has_factory(&kind))
            }
            "db" => !matches!(kind, PaneKind::Sql | PaneKind::SqlPanel),
            _ => true,
        }
    })
}

fn restore_parts(mut file: SessionFile) -> Restored {
    let saved_boxes = std::mem::take(&mut file.boxes);
    let unresolved_boxes: Vec<BoxRecord> = saved_boxes
        .iter()
        .filter(|record| !matches!(record.name.as_str(), "db" | "mail"))
        .cloned()
        .collect();
    let mut preserved_boxes: HashMap<Launcher, BoxRecord> = HashMap::new();
    for record in &saved_boxes {
        if let Some(launcher @ (Launcher::Db | Launcher::Mail)) = Launcher::from_label(&record.name)
        {
            preserved_boxes
                .entry(launcher)
                .or_insert_with(|| record.clone());
        }
    }
    let unresolved_box_panes: HashSet<PaneId> = unresolved_boxes
        .iter()
        .flat_map(|record| record.layout.pane_ids())
        .collect();
    let (mut ws, records) = file.into_parts();
    let preserved_records: HashMap<PaneId, PaneRecord> = records
        .iter()
        .filter_map(|record| {
            let kind = crate::addons::canonical_kind(record.kind.clone());
            (unresolved_box_panes.contains(&record.id)
                || matches!(kind, PaneKind::Addon { .. })
                    && !crate::panes::addon_pane_has_factory(&kind))
            .then(|| {
                let mut preserved = record.clone();
                preserved.kind = kind;
                (record.id, preserved)
            })
        })
        .collect();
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
            found.any(|r| {
                r.id == *id
                    && (r.kind == PaneKind::Mail
                        || matches!(
                            &r.kind,
                            PaneKind::Addon { addon, view }
                                if addon.as_str() == "mail" && view.as_str() == "main"
                        ))
            })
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
        let pane = if crate::addons::canonical_kind(record.kind.clone())
            == crate::addons::canonical_kind(PaneKind::Otp)
        {
            crate::panes::retired_otp_tile(&record.state)
        } else {
            make_pane(&record.kind, &record.state)
        };
        panes.insert(record.id, pane);
    }

    let docks = DockPanes {
        files: dock_id(&records, DockKind::Files.pane_kind(), &mut ws, &mut panes),
        git: dock_id(&records, DockKind::Git.pane_kind(), &mut ws, &mut panes),
        db: dock_id(&records, PaneKind::SqlPanel, &mut ws, &mut panes),
        mail: addon_dock_id(
            &records,
            &crate::addons::mail_kind("panel"),
            &mut ws,
            &mut panes,
        ),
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
        (
            Launcher::Mail,
            crate::addons::mail_kind("main"),
            docks.mail,
            1,
        ),
    ] {
        let matching: Vec<&BoxRecord> = saved_boxes
            .iter()
            .filter(|record| record.name == launcher.label())
            .collect();
        if let Some(saved) = matching.first() {
            // Keep the saved box layout authoritative, while still folding retired SQL/Mail tabs
            // out of the workspace. If the box had no live main/console, the migrated pane joins
            // this same recognized box.
            let moved = take_box_panes(&mut ws, &mut panes, &kind, Some(saved), most);
            for id in saved.layout.pane_ids() {
                panes.entry(id).or_insert_with(|| {
                    make_pane(
                        &PaneKind::Placeholder("empty".into()),
                        &serde_json::Value::Null,
                    )
                });
            }
            let mut area = BoxArea {
                layout: saved.layout.clone(),
                focus: saved.focus,
            };
            if !area.layout.contains(area.focus) {
                if let Some(first) = area.layout.pane_ids().first().copied() {
                    area.focus = first;
                }
            }
            for id in moved {
                if !area.layout.contains(id) {
                    if let Some(anchor) = area.layout.pane_ids().first().copied() {
                        area.layout.stack_onto(anchor, id);
                    }
                }
            }
            // Old buggy captures could contain duplicate recognized boxes. Fold every additional
            // pane into the one live box rather than restoring an ambiguous opaque duplicate.
            for duplicate in matching.iter().skip(1) {
                for id in duplicate.layout.pane_ids() {
                    panes.entry(id).or_insert_with(|| {
                        make_pane(
                            &PaneKind::Placeholder("empty".into()),
                            &serde_json::Value::Null,
                        )
                    });
                    if !area.layout.contains(id) {
                        if let Some(anchor) = area.layout.pane_ids().first().copied() {
                            area.layout.stack_onto(anchor, id);
                        }
                    }
                }
            }
            boxes.insert(launcher, area);
            continue;
        }
        let moved = take_box_panes(&mut ws, &mut panes, &kind, None, most);
        if !moved.is_empty() {
            boxes.insert(launcher, BoxArea::beside(panel, &moved, moved[0]));
        }
    }
    if let Some(area) = boxes.get_mut(&Launcher::Mail) {
        if let Some(main) = area.pane_ids().into_iter().find(|id| {
            panes.get(id).is_some_and(|pane| {
                crate::addons::canonical_kind(pane.kind()) == crate::addons::mail_kind("main")
            })
        }) {
            area.update_mail_width(docks.mail, main);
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
    (
        ws,
        panes,
        docks,
        boxes,
        unresolved_boxes,
        preserved_boxes,
        preserved_records,
    )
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
        panes
            .get(id)
            .is_some_and(|p| crate::addons::canonical_kind(p.kind()) == *kind)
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

fn addon_dock_id(
    records: &[PaneRecord],
    pane_kind: &PaneKind,
    ws: &mut Workspace,
    panes: &mut HashMap<PaneId, Box<dyn Pane>>,
) -> PaneId {
    if let Some(record) = records.iter().find(|record| {
        record.kind == *pane_kind
            || matches!(
                (&record.kind, pane_kind),
                (PaneKind::MailPanel, PaneKind::Addon { addon, view })
                    if addon.as_str() == "mail" && view.as_str() == "panel"
            )
    }) {
        return record.id;
    }
    let id = ws.alloc_pane_id();
    panes.insert(id, make_pane(pane_kind, &serde_json::Value::Null));
    id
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

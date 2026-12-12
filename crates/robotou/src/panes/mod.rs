//! Pane construction. Every pane is created through [`make_pane`], so that the default
//! workspace and restored sessions share one path.

pub(crate) mod debug;
mod list;
pub mod otp;
pub mod placeholder;
mod problems;
mod replace;
pub(crate) mod sessions;
pub(crate) mod settings;
pub(crate) mod sql;
mod usages;

use robotou_agent::AgentPane;
use robotou_browser::BrowserPane;
use robotou_core::PaneKind;
use robotou_editor::EditorPane;
use robotou_files::FilesPane;
use robotou_git::GitPane;
use robotou_term::TerminalPane;
use serde_json::Value;

pub use placeholder::PlaceholderPane;
pub use problems::ProblemsPane;
pub use replace::{ReplaceFileView, ReplaceLineView, ReplacePane};
use robotou_core::t;
pub use usages::UsagesPane;

/// Creates the pane for `kind`. `state` is the pane's saved state (`Value::Null` when new).
pub fn make_pane(kind: &PaneKind, state: &Value) -> Box<dyn robotou_core::Pane> {
    // Registration is composition-root work; individual panes never import sibling add-ons.
    let _ = crate::addons::registry();
    let (title, lines): (String, Vec<String>) = match kind {
        PaneKind::Editor => return Box::new(EditorPane::from_state(state)),
        PaneKind::Files => return Box::new(FilesPane::from_state(state)),
        PaneKind::Git => return Box::new(GitPane::from_state(state)),
        PaneKind::GitHistory => {
            return Box::new(robotou_git::HistoryPane::from_state(state));
        }
        PaneKind::Terminal => return Box::new(TerminalPane::from_state(state)),
        PaneKind::Agent => return Box::new(AgentPane::from_state(state)),
        PaneKind::Browser => return Box::new(BrowserPane::from_state(state)),
        PaneKind::Sql => return Box::new(sql::SqlPane::from_state(state)),
        PaneKind::SqlPanel => return Box::new(sql::SqlPane::panel(state)),
        PaneKind::MailPanel => {
            return make_addon_pane(&crate::addons::mail_kind("panel"), state);
        }
        PaneKind::Settings => return Box::new(settings::SettingsPane::new()),
        PaneKind::Placeholder(name) if name == "settings" => {
            return Box::new(settings::SettingsPane::new());
        }
        // Upgrade sessions saved before the SQL workspace existed.
        PaneKind::Placeholder(name) if name == "sql" => {
            return Box::new(sql::SqlPane::from_state(state));
        }
        PaneKind::Problems => return Box::new(ProblemsPane::from_state(state)),
        PaneKind::Debug => return Box::new(debug::DebugPane::from_state(state)),
        PaneKind::Sessions => return Box::new(sessions::SessionsPane::new()),
        PaneKind::Otp => return Box::new(otp::OtpPane::new()),
        PaneKind::Mail => return make_addon_pane(&crate::addons::mail_kind("main"), state),
        PaneKind::Addon { .. } => return make_addon_pane(kind, state),
        PaneKind::Usages => return Box::new(UsagesPane::from_state(state)),
        PaneKind::Replace => return Box::new(ReplacePane::expired()),
        PaneKind::Preview => ("preview".into(), vec![t!("This preview was not restored.")]),
        PaneKind::Placeholder(name) if name == "keys" => ("keys".into(), saved_lines(state)),
        PaneKind::Placeholder(name) if name == "empty" => {
            ("empty".into(), vec![t!("Nothing here yet.")])
        }
        PaneKind::Placeholder(name) => (
            name.clone(),
            vec![t!(
                "{name} — coming in a later milestone",
                name = label(name)
            )],
        ),
    };
    Box::new(PlaceholderPane::new(kind.clone(), title, lines))
}

pub(crate) fn addon_pane_has_factory(kind: &PaneKind) -> bool {
    cfg!(feature = "mail")
        && matches!(kind,
            PaneKind::Addon { addon, view }
                if addon.as_str() == "mail"
                    && crate::addons::is_enabled("mail")
                    && matches!(view.as_str(), "main" | "panel")
        )
}

fn make_addon_pane(kind: &PaneKind, state: &Value) -> Box<dyn robotou_core::Pane> {
    if addon_pane_has_factory(kind) {
        #[cfg(feature = "mail")]
        {
            let PaneKind::Addon { view, .. } = kind else {
                unreachable!("checked add-on pane kind")
            };
            #[cfg(not(test))]
            return match view.as_str() {
                "panel" => Box::new(robotou_mail_addon::tui::MailPane::panel()),
                "main" => Box::new(robotou_mail_addon::tui::MailPane::from_state(state)),
                _ => unreachable!("checked Mail view"),
            };
            #[cfg(test)]
            return match view.as_str() {
                "panel" => Box::new(robotou_mail_addon::tui::MailPane::panel_for_test()),
                "main" => Box::new(robotou_mail_addon::tui::MailPane::from_state_for_test(
                    state,
                )),
                _ => unreachable!("checked Mail view"),
            };
        }
        #[cfg(not(feature = "mail"))]
        unreachable!("Mail factories are unavailable without the Mail feature");
    }
    unavailable_addon(kind, state)
}

fn unavailable_addon(kind: &PaneKind, state: &Value) -> Box<dyn robotou_core::Pane> {
    let PaneKind::Addon { addon, view } = kind else {
        unreachable!("add-on placeholder kind")
    };
    let title = t!("Add-on unavailable: {addon}", addon = addon.as_str());
    let registered = crate::addons::registry()
        .lock()
        .is_ok_and(|registry| registry.descriptor(addon).is_some());
    let mut lines = if !registered {
        vec![t!(
            "The {addon} add-on is not included in this build.",
            addon = addon.as_str()
        )]
    } else if !crate::addons::is_enabled(addon.as_str()) {
        vec![
            t!("The {addon} add-on is disabled.", addon = addon.as_str()),
            t!("Enable it in Settings to restore this pane."),
        ]
    } else {
        vec![t!(
            "This build cannot open the {view} view from the {addon} add-on.",
            view = view.as_str(),
            addon = addon.as_str()
        )]
    };
    lines.push(format!("{} / {}", addon.as_str(), view.as_str()));
    Box::new(PlaceholderPane::unavailable_addon(
        kind.clone(),
        title,
        lines,
        state,
    ))
}

fn saved_lines(state: &Value) -> Vec<String> {
    state
        .get("lines")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn label(name: &str) -> String {
    match name {
        "sql" => "SQL".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

//! Pane construction. Every pane is created through [`make_pane`], so that the default
//! workspace and restored sessions share one path. Steps 3 and 4 replace the placeholder
//! arms with real panes.

pub mod placeholder;

use robotou_core::PaneKind;
use serde_json::Value;

pub use placeholder::PlaceholderPane;

/// Creates the pane for `kind`. `state` is the pane's saved state (`Value::Null` when new).
pub fn make_pane(kind: &PaneKind, state: &Value) -> Box<dyn robotou_core::Pane> {
    let (title, lines): (String, Vec<String>) = match kind {
        PaneKind::Editor => ("editor".into(), welcome()),
        PaneKind::Files => ("files".into(), vec!["Project tree: step 3".into()]),
        PaneKind::Git => ("git".into(), vec!["Git status: placeholder".into()]),
        PaneKind::Terminal => ("terminal".into(), vec!["Terminal: step 4".into()]),
        PaneKind::Agent => ("agent".into(), vec!["Agent: later milestone".into()]),
        PaneKind::Placeholder(name) if name == "keys" => ("keys".into(), saved_lines(state)),
        PaneKind::Placeholder(name) if name == "empty" => {
            ("empty".into(), vec!["Nothing here yet.".into()])
        }
        PaneKind::Placeholder(name) => (
            name.clone(),
            vec![format!("{} — coming in a later milestone", label(name))],
        ),
    };
    Box::new(PlaceholderPane::new(kind.clone(), title, lines))
}

fn welcome() -> Vec<String> {
    [
        "Welcome to robotou.",
        "",
        "Esc            menu",
        "Esc /          commands",
        "Ctrl+Shift+A   palette",
        "Alt+PgUp/PgDn  tabs",
        "Ctrl+Q         quit",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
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

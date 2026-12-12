//! A pane that shows a title and a few lines of text. Used until the real panes exist.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::{Pane, PaneKind};
use serde_json::{json, Value};

/// Stand-in pane with a kind, a title and text lines.
pub struct PlaceholderPane {
    kind: PaneKind,
    title: String,
    lines: Vec<String>,
    /// Opaque state of an unavailable add-on, retained without interpreting private fields.
    saved_state: Option<Value>,
}

impl PlaceholderPane {
    /// A placeholder of the given kind.
    pub fn new(kind: PaneKind, title: impl Into<String>, lines: Vec<String>) -> Self {
        PlaceholderPane {
            kind,
            title: title.into(),
            lines,
            saved_state: None,
        }
    }

    /// A missing/disabled add-on page that losslessly retains its non-secret session state.
    pub fn unavailable_addon(
        kind: PaneKind,
        title: impl Into<String>,
        lines: Vec<String>,
        state: &Value,
    ) -> Self {
        Self {
            kind,
            title: title.into(),
            lines,
            saved_state: Some(state.clone()),
        }
    }
}

impl Pane for PlaceholderPane {
    fn kind(&self) -> PaneKind {
        self.kind.clone()
    }

    fn title(&self) -> String {
        self.title.clone()
    }

    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        _focused: bool,
        _scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        let mut lines = vec![
            Line::styled(
                self.title.clone(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Line::raw(""),
        ];
        lines.extend(self.lines.iter().map(|l| Line::raw(l.clone())));
        Paragraph::new(lines).render(area, buf);
    }

    /// Only the key listing carries state; other placeholders are rebuilt from their kind.
    fn save_state(&self) -> Value {
        match &self.kind {
            PaneKind::Placeholder(name) if name == "keys" => json!({ "lines": self.lines }),
            PaneKind::Addon { .. } => self.saved_state.clone().unwrap_or(Value::Null),
            _ => Value::Null,
        }
    }
}

#[cfg(test)]
mod tests {
    use robotou_addon_api::{AddonId, ViewId};

    use super::*;

    #[test]
    fn unavailable_addon_keeps_opaque_state() {
        let kind = PaneKind::Addon {
            addon: AddonId::new("unknown").unwrap(),
            view: ViewId::new("main").unwrap(),
        };
        let state = json!({"version": 7, "future": [1, 2, 3]});
        let pane = PlaceholderPane::unavailable_addon(kind, "Unavailable", vec![], &state);
        assert_eq!(pane.save_state(), state);
    }
}

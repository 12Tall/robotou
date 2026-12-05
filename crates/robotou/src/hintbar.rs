//! The hint line at the bottom: which keys do what right now. Each hint is a key, drawn as a key,
//! and a label; hints that do not fit are left out, the focused pane's first and the way to the
//! command palette last, so it is always there. A click on a hint does what its key does.

use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use robotou_core::i18n::tr;
use robotou_core::keymap::Chord;
use robotou_core::PaneKind;
use unicode_width::UnicodeWidthStr;

use crate::app::App;

/// What a click on a hint does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HintAction {
    /// Runs an app command.
    Command(&'static str),
    /// Presses these keys in turn.
    Keys(Vec<KeyEvent>),
    /// Nothing: the hint names a kind of key ("type", "↑↓") rather than one key.
    None,
}

/// One hint: a key and what it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    pub key: String,
    pub label: String,
    pub action: HintAction,
}

impl Hint {
    /// A hint whose click presses the keys written in `key` (`Ctrl+S`, `Esc e`), when they can be
    /// read as keys.
    pub fn keys(key: impl Into<String>, label: impl Into<String>) -> Self {
        let key = key.into();
        let action = parse_keys(&key).map_or(HintAction::None, HintAction::Keys);
        Self {
            key,
            label: label.into(),
            action,
        }
    }

    fn command(key: impl Into<String>, label: impl Into<String>, id: &'static str) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            action: HintAction::Command(id),
        }
    }

    /// Cells the hint takes, the space before it included.
    fn width(&self) -> usize {
        GAP + self.key.width() + 1 + self.label.width()
    }
}

/// Space between two hints.
const GAP: usize = 2;

/// The keys in `text`, one chord per word: `Esc e` is Esc then `e`. `None` when a word is not a
/// key, as in `type` or `Alt+←/→`.
fn parse_keys(text: &str) -> Option<Vec<KeyEvent>> {
    text.split(' ')
        .map(|word| {
            // Hints write letters as capitals (`Ctrl+S`); only a written Shift means Shift.
            let word = if word.to_ascii_lowercase().contains("shift+") {
                word.to_string()
            } else {
                word.to_lowercase()
            };
            let chord = Chord::parse(&word).ok()?;
            let code = match chord.code {
                // Chords keep letters lowercase with Shift; a typed key carries the capital.
                ratatui::crossterm::event::KeyCode::Char(c)
                    if chord.mods.contains(KeyModifiers::SHIFT) =>
                {
                    ratatui::crossterm::event::KeyCode::Char(c.to_ascii_uppercase())
                }
                code => code,
            };
            Some(KeyEvent::new(code, chord.mods))
        })
        .collect()
}

/// The hints for the current mode and focused pane, the focused pane's first, and the ones that
/// must stay visible (`keep`, the last ones) counted from the end; in the current language.
pub fn hints(app: &App) -> (Vec<Hint>, usize) {
    let (mut hints, keep) = english(app);
    for hint in &mut hints {
        hint.label = tr(&hint.label).to_string();
        if is_key_word(&hint.key) {
            hint.key = tr(&hint.key).to_string();
        }
    }
    (hints, keep)
}

/// Whether a hint's key is a word for a kind of key ("type", "drag", "top right"), translated
/// like a label, rather than keys ("Ctrl+S", "Alt+←/→"), which stay as they are.
pub fn is_key_word(key: &str) -> bool {
    key.len() > 2 && key.chars().all(|c| c.is_ascii_lowercase() || c == ' ')
}

/// [`hints`] as the code writes them, in English.
pub fn english(app: &App) -> (Vec<Hint>, usize) {
    let keys = app.mode.keys();
    if !keys.is_empty() {
        let hints: Vec<Hint> = keys.iter().map(|(k, l)| Hint::keys(*k, *l)).collect();
        // Leaving the mode is the one hint that must not be cut.
        return (hints, 1);
    }
    let mut hints: Vec<Hint> = app
        .panes
        .get(&app.focused_id())
        .map(|pane| {
            pane.hints()
                .into_iter()
                .map(|(key, label)| Hint::keys(key, label))
                .collect()
        })
        .unwrap_or_default();
    let palette = app
        .keymap
        .chord_for("palette.open")
        .unwrap_or_else(|| "Ctrl+Shift+A".to_string());
    let esc_hint = app
        .panes
        .get(&app.focused_id())
        .filter(|p| p.wants_esc())
        .map(|p| p.esc_hint());
    let global = if let Some(label) = esc_hint {
        // The pane takes Esc (a full-screen program, something to
        // cancel); robotou's shortcuts still work.
        let mut global = vec![Hint {
            key: "Esc".into(),
            label,
            action: HintAction::None,
        }];
        if app.focused_kind() == PaneKind::Terminal {
            let leave = app
                .keymap
                .chord_for("panel.toggle_terminal")
                .unwrap_or_else(|| "Alt+F12".to_string());
            global.push(Hint::command(
                leave,
                "terminal panel",
                "panel.toggle_terminal",
            ));
        }
        global.push(Hint::command(palette, "all actions", "palette.open"));
        global
    } else {
        let search = app
            .keymap
            .chord_for("goto.file")
            .unwrap_or_else(|| "Ctrl+Shift+N".to_string());
        vec![
            Hint::command(search, "search", "goto.file"),
            Hint::command(palette, "all actions", "palette.open"),
        ]
    };
    let keep = global.len();
    hints.extend(global);
    (hints, keep)
}

/// Which hints fit in `width` cells after `start` cells: all of the last `keep` (as many as fit),
/// then the others in order while they fit. Returns their indexes in display order.
pub fn fit(hints: &[Hint], keep: usize, start: usize, width: usize) -> Vec<usize> {
    let keep = keep.min(hints.len());
    let first_kept = hints.len() - keep;
    let mut room = width.saturating_sub(start);
    let mut kept = Vec::new();
    for (i, hint) in hints.iter().enumerate().skip(first_kept) {
        if hint.width() > room {
            break;
        }
        room -= hint.width();
        kept.push(i);
    }
    let mut shown = Vec::new();
    for (i, hint) in hints[..first_kept].iter().enumerate() {
        if hint.width() > room {
            break;
        }
        room -= hint.width();
        shown.push(i);
    }
    shown.extend(kept);
    shown
}

/// The spans of the hint line after the mode label, and where each clickable hint is.
pub fn spans(app: &App, area: Rect, start: usize) -> (Vec<Span<'static>>, Vec<(Rect, HintAction)>) {
    let (hints, keep) = hints(app);
    let key_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    // The terminal's own colour, so labels read on light and dark themes alike.
    let label_style = Style::default();
    let mut spans = Vec::new();
    let mut targets = Vec::new();
    let mut x = area.x as usize + start;
    for i in fit(&hints, keep, start, area.width as usize) {
        let hint = &hints[i];
        spans.push(Span::raw(" ".repeat(GAP)));
        spans.push(Span::styled(hint.key.clone(), key_style));
        spans.push(Span::styled(format!(" {}", hint.label), label_style));
        let width = hint.width() - GAP;
        if hint.action != HintAction::None {
            let rect = Rect::new((x + GAP) as u16, area.y, width as u16, 1);
            targets.push((rect, hint.action.clone()));
        }
        x += hint.width();
    }
    (spans, targets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyCode;

    fn hint(key: &str, label: &str) -> Hint {
        Hint::keys(key, label)
    }

    #[test]
    fn keys_are_read_as_chords_and_kinds_of_keys_are_not() {
        assert_eq!(
            Hint::keys("Ctrl+S", "save").action,
            HintAction::Keys(vec![KeyEvent::new(
                KeyCode::Char('s'),
                KeyModifiers::CONTROL
            )])
        );
        assert_eq!(
            Hint::keys("Esc e", "send Esc").action,
            HintAction::Keys(vec![
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
            ])
        );
        assert_eq!(
            Hint::keys("Ctrl+Shift+A", "actions").action,
            HintAction::Keys(vec![KeyEvent::new(
                KeyCode::Char('A'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )])
        );
        for kind in ["type", "↑↓", "Alt+←/→", "→/←", "letter"] {
            assert_eq!(Hint::keys(kind, "x").action, HintAction::None, "{kind}");
        }
    }

    #[test]
    fn the_kept_hints_stay_and_the_others_fill_the_rest_in_order() {
        let hints = vec![
            hint("Ctrl+S", "save"),    // 2 + 6 + 1 + 4 = 13
            hint("Ctrl+Z", "undo"),    // 13
            hint("F5", "refresh"),     // 12
            hint("Ctrl+P", "actions"), // 16, kept
        ];
        assert_eq!(fit(&hints, 1, 0, 100), vec![0, 1, 2, 3]);
        // 16 for the kept one leaves 26: the first two fit, the third does not.
        assert_eq!(fit(&hints, 1, 0, 42), vec![0, 1, 3]);
        // A later hint that would fit is not shown after one that did not: the order stays.
        assert_eq!(fit(&hints, 1, 0, 41), vec![0, 3]);
        assert_eq!(fit(&hints, 1, 0, 16), vec![3]);
        assert_eq!(fit(&hints, 1, 0, 5), Vec::<usize>::new());
    }
}

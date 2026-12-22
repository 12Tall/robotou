//! The hint line at the bottom: which keys do what right now. Each hint is a key, drawn as a key,
//! and a label; hints that do not fit are left out, the focused pane's first and the way to the
//! command palette last, so it is always there. A click on a hint does what its key does.
//!
//! A pane's hints follow what is under its cursor, and a pane writes `>command` for a key to
//! show the key that command is bound to. The row learns (`[ui] hints = "smart"`): pressing a
//! hint's key counts in `<data>/hints.json`, and a hint used [`KNOWN`] times leaves its place to
//! the next one; search and all actions after [`KNOWN_GLOBAL`].

use std::collections::BTreeMap;
use std::path::PathBuf;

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
    /// Runs an app command, with its arguments after spaces.
    Command(String),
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
    /// What learning counts it as: its English label.
    pub id: String,
}

impl Hint {
    /// A hint whose click presses the keys written in `key` (`Ctrl+S`, `Esc e`), when they can be
    /// read as keys.
    pub fn keys(key: impl Into<String>, label: impl Into<String>) -> Self {
        let key = key.into();
        let action = parse_keys(&key).map_or(HintAction::None, HintAction::Keys);
        let label = label.into();
        Self {
            key,
            id: label.clone(),
            label,
            action,
        }
    }

    fn command(key: impl Into<String>, label: impl Into<String>, command: &str) -> Self {
        let label = label.into();
        Self {
            key: key.into(),
            id: label.clone(),
            label,
            action: HintAction::Command(command.to_string()),
        }
    }

    /// Cells the hint takes, the space before it included.
    fn width(&self) -> usize {
        GAP + self.key.width() + 1 + self.label.width()
    }
}

/// Space between two hints.
const GAP: usize = 2;

/// Uses of a pane's hint after which it leaves its place.
pub const KNOWN: u32 = 5;
/// Uses of search and all actions after which they leave theirs.
pub const KNOWN_GLOBAL: u32 = 3;

/// `[ui] hints`: what the hint row does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HintsMode {
    /// Follows the context and learns.
    #[default]
    Smart,
    /// Follows the context; known keys stay.
    Always,
    /// No hint row; the panes get its line.
    Off,
}

impl HintsMode {
    /// The mode `[ui] hints` names.
    pub fn parse(name: &str) -> Option<HintsMode> {
        match name {
            "smart" => Some(HintsMode::Smart),
            "always" => Some(HintsMode::Always),
            "off" => Some(HintsMode::Off),
            _ => None,
        }
    }
}

/// How often each hint's key was pressed, and where that is kept.
#[derive(Debug, Default)]
pub struct Learning {
    pub mode: HintsMode,
    /// Uses by the hint's English label, up to [`KNOWN`].
    pub counts: BTreeMap<String, u32>,
    /// `hints.json`; `None` keeps the counts in memory (tests).
    pub path: Option<PathBuf>,
}

impl Learning {
    /// The counts kept at `path` (none when it is missing or unreadable), in `mode`.
    pub fn load(mode: HintsMode, path: PathBuf) -> Learning {
        let counts = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Learning {
            mode,
            counts,
            path: Some(path),
        }
    }

    /// Uses of the hint `id`.
    pub fn count(&self, id: &str) -> u32 {
        self.counts.get(id).copied().unwrap_or(0)
    }

    /// Counts a use of `id`; the file is written while the count still grows.
    fn bump(&mut self, id: &str) {
        let count = self.counts.entry(id.to_string()).or_insert(0);
        if *count >= KNOWN {
            return;
        }
        *count += 1;
        if let Some(path) = &self.path {
            if let Ok(text) = serde_json::to_string_pretty(&self.counts) {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                if let Err(err) = std::fs::write(path, text) {
                    tracing::warn!("hints not saved to {}: {err}", path.display());
                }
            }
        }
    }
}

/// Counts `key` for the hint it presses, when one shown in the row does (smart mode only).
/// Called before the key runs, in the normal mode.
pub fn learn(app: &mut App, key: &KeyEvent) {
    if app.hint_learning.mode != HintsMode::Smart || !app.mode.keys().is_empty() {
        return;
    }
    let context = app.focused_kind().context().to_string();
    let bound = app.keymap.lookup(key, Some(&context)).map(|b| {
        std::iter::once(b.command.as_str())
            .chain(b.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    });
    let (hints, _) = english(app);
    let pressed = hints.iter().find(|hint| match &hint.action {
        HintAction::Keys(keys) => {
            keys.len() == 1 && keys[0].code == key.code && keys[0].modifiers == key.modifiers
        }
        HintAction::Command(command) => bound.as_deref() == Some(command.as_str()),
        HintAction::None => false,
    });
    if let Some(id) = pressed.map(|hint| hint.id.clone()) {
        app.hint_learning.bump(&id);
    }
}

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

/// Labels stay in English until the hint bar localizes them. A hint also
/// dispatches its key on click, so only advertise actions the current layer owns.
pub(crate) fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|&(key, label)| (key.into(), label.into()))
        .collect()
}

pub(crate) fn completion_hints() -> Vec<(String, String)> {
    pairs(&[("Tab", "complete"), ("↑↓", "choose")])
}

pub(crate) fn choice_hints() -> Vec<(String, String)> {
    pairs(&[("Enter", "apply"), ("↑↓", "choose")])
}

/// Whether a hint's key is a word for a kind of key ("type", "drag", "top right"), translated
/// like a label, rather than keys ("Ctrl+S", "Alt+←/→"), which stay as they are.
pub fn is_key_word(key: &str) -> bool {
    key.len() > 2 && key.chars().all(|c| c.is_ascii_lowercase() || c == ' ')
}

/// Pane actions before learning and width limits hide less relevant hints.
pub(crate) fn pane_hints(app: &App) -> Vec<Hint> {
    let Some(pane) = app.panes.get(&app.focused_id()) else {
        return Vec::new();
    };
    pane.hints()
        .into_iter()
        .filter_map(|(key, label)| {
            let Some(command) = key.strip_prefix('>') else {
                // Active forms get first refusal on their own editing keys.
                if !pane.wants_esc() && app.pane_key_overridden(&key) {
                    return None;
                }
                return Some(Hint::keys(key, label));
            };
            if let Some((prev, next)) = command.split_once('|') {
                let left = app.chord_of(prev);
                let right = app.chord_of(next);
                return match (left.as_str(), right.as_str()) {
                    ("", "") => None,
                    ("", _) => Some(Hint::command(right, label, next)),
                    (_, "") => Some(Hint::command(left, label, prev)),
                    ("Alt+Left", "Alt+Right") => Some(Hint::keys("Alt+←/→", label)),
                    _ => Some(Hint::keys(format!("{left}/{right}"), label)),
                };
            }
            let chord = app.chord_of(command);
            (!chord.is_empty()).then(|| Hint::command(chord, label, command))
        })
        .collect()
}

/// [`hints`] as the code writes them, in English.
pub fn english(app: &App) -> (Vec<Hint>, usize) {
    if app.prefix.pending {
        return (
            vec![
                Hint::keys("Esc", "Cancel shortcut"),
                Hint::keys("Up", "Page up"),
                Hint::keys("Down", "Page down"),
                Hint::keys("[", "Previous tab"),
                Hint::keys("]", "Next tab"),
            ],
            5,
        );
    }
    let keys = app.mode.keys();
    if !keys.is_empty() {
        let hints: Vec<Hint> = keys.iter().map(|(k, l)| Hint::keys(*k, *l)).collect();
        // Leaving the mode is the one hint that must not be cut.
        return (hints, 1);
    }
    let mut hints = pane_hints(app);
    let learning = &app.hint_learning;
    let smart = learning.mode == HintsMode::Smart;
    let known = |hint: &Hint, uses: u32| {
        smart && hint.action != HintAction::None && learning.count(&hint.id) >= uses
    };
    hints.retain(|hint| !known(hint, KNOWN));
    // A removed shortcut must disappear too. A hard-coded fallback might
    // now trigger an entirely different command.
    let mut global = Vec::new();
    let bound_hint = |command: &str, label: &str| {
        let key = app.chord_of(command);
        (!key.is_empty()).then(|| Hint::command(key, label, command))
    };
    let esc_hint = app
        .panes
        .get(&app.focused_id())
        .filter(|p| p.wants_esc())
        .map(|p| p.esc_hint());
    if let Some(label) = esc_hint {
        // Keep a single Escape hint, reserving space even in a narrow window.
        let escape = hints
            .iter()
            .position(|hint| hint.key == "Esc" && hint.label == label)
            .map(|at| hints.remove(at))
            .unwrap_or_else(|| Hint {
                key: "Esc".into(),
                id: label.clone(),
                label,
                action: HintAction::None,
            });
        global.push(escape);
        if app.focused_kind() == PaneKind::Terminal {
            global.extend(bound_hint("panel.toggle_terminal", "terminal panel"));
        }
    } else {
        global.extend(bound_hint("goto.file", "search"));
    }
    global.extend(bound_hint("palette.open", "all actions"));
    let global: Vec<Hint> = global
        .into_iter()
        .filter(|hint| !known(hint, KNOWN_GLOBAL))
        .collect();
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
    // An off hint row is a zero-height rect whose y coordinate may still be on screen. Do not
    // create invisible click targets there.
    if area.width == 0 || area.height == 0 {
        return (Vec::new(), Vec::new());
    }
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
    fn a_hidden_row_has_no_spans_or_click_targets() {
        let app = App::new_default();
        let (spans, targets) = spans(&app, Rect::new(0, 10, 80, 0), 0);
        assert!(spans.is_empty());
        assert!(targets.is_empty());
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

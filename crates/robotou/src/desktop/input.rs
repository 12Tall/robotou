//! Convert window events at the edge. The app continues to own key bindings.
use ratatui::crossterm::event::{
    Event, KeyCode as C, KeyEvent, KeyEventKind, KeyModifiers as M, MouseEventKind as Mouse,
};
use robotou_core::keymap::Keymap;
use winit::event::MouseScrollDelta;
use winit::keyboard::{Key, ModifiersState, NamedKey as N};

pub(super) fn modifiers(m: ModifiersState) -> M {
    let mut out = M::empty();
    out.set(M::SHIFT, m.shift_key());
    out.set(M::ALT, m.alt_key());
    out.set(
        M::CONTROL,
        m.control_key() || cfg!(target_os = "macos") && m.super_key(),
    );
    out
}

pub(super) fn key(key: &Key, text: Option<&str>, mut mods: M, repeat: bool) -> Option<Event> {
    let code = match key {
        Key::Named(n) => match n {
            N::Enter => C::Enter,
            N::Tab if mods.contains(M::SHIFT) => C::BackTab,
            N::Tab => C::Tab,
            N::ArrowDown => C::Down,
            N::ArrowUp => C::Up,
            N::ArrowLeft => C::Left,
            N::ArrowRight => C::Right,
            N::PageDown => C::PageDown,
            N::PageUp => C::PageUp,
            N::Home => C::Home,
            N::End => C::End,
            N::Backspace => C::Backspace,
            N::Delete => C::Delete,
            N::Escape => C::Esc,
            N::Insert => C::Insert,
            N::Space => C::Char(' '),
            N::F1 => C::F(1),
            N::F2 => C::F(2),
            N::F3 => C::F(3),
            N::F4 => C::F(4),
            N::F5 => C::F(5),
            N::F6 => C::F(6),
            N::F7 => C::F(7),
            N::F8 => C::F(8),
            N::F9 => C::F(9),
            N::F10 => C::F(10),
            N::F11 => C::F(11),
            N::F12 => C::F(12),
            N::F13 => C::F(13),
            N::F14 => C::F(14),
            N::F15 => C::F(15),
            N::F16 => C::F(16),
            N::F17 => C::F(17),
            N::F18 => C::F(18),
            N::F19 => C::F(19),
            N::F20 => C::F(20),
            N::F21 => C::F(21),
            N::F22 => C::F(22),
            N::F23 => C::F(23),
            N::F24 => C::F(24),
            _ => return None,
        },
        Key::Character(value) => {
            let value = if mods.intersects(M::CONTROL | M::ALT) {
                value.as_str()
            } else {
                text.unwrap_or(value)
            };
            let mut chars = value.chars();
            let c = chars.next()?;
            if c.is_control() {
                return None;
            }
            if chars.next().is_some() {
                return Some(Event::Paste(value.into()));
            }
            if !c.is_ascii() && mods.intersects(M::ALT | M::CONTROL) {
                mods.remove(M::CONTROL | M::ALT);
            }
            C::Char(c)
        }
        _ => return None,
    };
    let mut key = KeyEvent::new(code, mods);
    if repeat {
        key.kind = KeyEventKind::Repeat;
    }
    Some(Event::Key(key))
}

#[derive(Debug, PartialEq)]
pub(super) enum Shortcut {
    Larger,
    Smaller,
    Reset,
    Paste,
}

/// Only claim desktop defaults after resolving the workspace's active bindings.
/// Some layouts produce Plus as Shift+Equals. Honour both configured forms.
pub(super) fn shortcut(
    key: &mut KeyEvent,
    map: &Keymap,
    context: &str,
    command: bool,
    prefix_pending: bool,
) -> Option<Shortcut> {
    if prefix_pending || !key.modifiers.contains(M::CONTROL) || key.modifiers.contains(M::ALT) {
        return None;
    }
    let action = match key.code {
        C::Char('+' | '=') => Shortcut::Larger,
        C::Char('-') => Shortcut::Smaller,
        C::Char('0') => Shortcut::Reset,
        C::Char('v' | 'V') if command || key.modifiers.contains(M::SHIFT) => Shortcut::Paste,
        _ => return None,
    };
    if map.lookup(key, Some(context)).is_some() {
        return None;
    }
    if key.code == C::Char('+') && key.modifiers.contains(M::SHIFT) {
        let mut plus = *key;
        plus.modifiers.remove(M::SHIFT);
        if map.lookup(&plus, Some(context)).is_some() {
            *key = plus;
            return None;
        }
    }
    Some(action)
}

#[derive(Default)]
pub(super) struct Wheel {
    x: f64,
    y: f64,
}

impl Wheel {
    /// Keep sub-cell motion on each axis. Positive winit deltas move content
    /// right/down, corresponding to X11 wheel buttons 6 (left) and 4 (up).
    pub fn events(
        &mut self,
        delta: MouseScrollDelta,
        cell: (u16, u16),
    ) -> impl Iterator<Item = Mouse> {
        let (x, y) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (f64::from(x), f64::from(y)),
            MouseScrollDelta::PixelDelta(p) => (
                p.x / f64::from(cell.0.max(1)),
                p.y / f64::from(cell.1.max(1)),
            ),
        };
        fn axis(
            rest: &mut f64,
            delta: f64,
            positive: Mouse,
            negative: Mouse,
        ) -> impl Iterator<Item = Mouse> {
            let total = *rest + delta;
            *rest = total.fract();
            let direction = if total > 0. { positive } else { negative };
            std::iter::repeat_n(direction, (total.abs() as usize).min(8))
        }
        axis(&mut self.y, y, Mouse::ScrollUp, Mouse::ScrollDown).chain(axis(
            &mut self.x,
            x,
            Mouse::ScrollLeft,
            Mouse::ScrollRight,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translated(key_value: &Key, text: Option<&str>, mods: M) -> KeyEvent {
        match key(key_value, text, mods, false) {
            Some(Event::Key(event)) => event,
            other => panic!("expected key event, got {other:?}"),
        }
    }

    #[test]
    fn all_configurable_function_keys_reach_the_workspace() {
        let keys = [
            N::F1,
            N::F2,
            N::F3,
            N::F4,
            N::F5,
            N::F6,
            N::F7,
            N::F8,
            N::F9,
            N::F10,
            N::F11,
            N::F12,
            N::F13,
            N::F14,
            N::F15,
            N::F16,
            N::F17,
            N::F18,
            N::F19,
            N::F20,
            N::F21,
            N::F22,
            N::F23,
            N::F24,
        ];
        for (i, named) in keys.into_iter().enumerate() {
            let event = translated(&Key::Named(named), None, M::CONTROL | M::SHIFT);
            assert_eq!(event.code, C::F((i + 1) as u8));
            assert_eq!(event.modifiers, M::CONTROL | M::SHIFT);
        }
    }

    #[test]
    fn held_enter_and_quit_are_not_new_confirmations() {
        for (key_value, mods) in [
            (Key::Named(N::Enter), M::empty()),
            (Key::Character("q".into()), M::ALT),
        ] {
            let Some(Event::Key(event)) = key(&key_value, None, mods, true) else {
                panic!()
            };
            assert_eq!(event.kind, KeyEventKind::Repeat);
            assert_eq!(event.modifiers, mods);
        }
    }

    #[test]
    fn zoom_and_paste_respect_global_and_pane_bindings_and_the_prefix() {
        let mut map = Keymap::defaults();
        map.merge_toml(
            r#"
            [[bind]]
            key = "ctrl+0"
            command = "keys.show"
            [[bind]]
            key = "ctrl+shift+v"
            command = "pane.key"
            when = "terminal"
            [[bind]]
            key = "ctrl+plus"
            command = "palette.open"
        "#,
        )
        .unwrap();
        let mut reset = KeyEvent::new(C::Char('0'), M::CONTROL);
        assert_eq!(shortcut(&mut reset, &map, "editor", false, false), None);
        let mut paste = KeyEvent::new(C::Char('V'), M::CONTROL | M::SHIFT);
        assert_eq!(shortcut(&mut paste, &map, "terminal", false, false), None);
        assert_eq!(
            shortcut(&mut paste, &map, "editor", false, false),
            Some(Shortcut::Paste)
        );
        let mut plus = KeyEvent::new(C::Char('+'), M::CONTROL | M::SHIFT);
        assert_eq!(shortcut(&mut plus, &map, "editor", false, false), None);
        assert_eq!(
            map.lookup(&plus, Some("editor")).unwrap().command.as_str(),
            "palette.open"
        );
        let mut minus = KeyEvent::new(C::Char('-'), M::CONTROL);
        assert_eq!(shortcut(&mut minus, &map, "editor", false, true), None);
        assert_eq!(
            shortcut(&mut minus, &map, "editor", false, false),
            Some(Shortcut::Smaller)
        );
    }

    #[test]
    fn wheel_accumulates_each_axis_in_physical_cells() {
        let mut wheel = Wheel::default();
        let mut pixels = |x, y| {
            wheel
                .events(
                    MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(x, y)),
                    (9, 18),
                )
                .collect::<Vec<_>>()
        };
        assert!(pixels(4., 12.).is_empty());
        assert_eq!(pixels(5., 6.), [Mouse::ScrollUp, Mouse::ScrollLeft]);
        assert_eq!(
            pixels(-18., -18.),
            [Mouse::ScrollDown, Mouse::ScrollRight, Mouse::ScrollRight]
        );
        assert_eq!(
            wheel
                .events(MouseScrollDelta::LineDelta(100., 0.), (9, 18))
                .collect::<Vec<_>>(),
            vec![Mouse::ScrollLeft; 8]
        );
    }

    #[test]
    fn named_keys_preserve_modifiers_and_shift_tab_becomes_backtab() {
        let event = translated(&Key::Named(N::Tab), None, M::SHIFT | M::ALT);
        assert_eq!(event.code, C::BackTab);
        assert_eq!(event.modifiers, M::SHIFT | M::ALT);

        let event = translated(&Key::Named(N::F12), None, M::CONTROL);
        assert_eq!(event.code, C::F(12));
        assert_eq!(event.modifiers, M::CONTROL);
    }

    #[test]
    fn unmodified_character_uses_composed_text_and_multichar_text_is_paste() {
        let event = translated(&Key::Character("a".into()), Some("é"), M::empty());
        assert_eq!(event.code, C::Char('é'));

        assert_eq!(
            key(
                &Key::Character("x".into()),
                Some("hello"),
                M::empty(),
                false
            ),
            Some(Event::Paste("hello".into()))
        );
    }

    #[test]
    fn modified_character_uses_physical_value_and_non_ascii_drops_shortcut_modifiers() {
        let event = translated(&Key::Character("a".into()), Some("A"), M::CONTROL);
        assert_eq!(event.code, C::Char('a'));
        assert_eq!(event.modifiers, M::CONTROL);

        let event = translated(&Key::Character("界".into()), None, M::ALT | M::SHIFT);
        assert_eq!(event.code, C::Char('界'));
        assert_eq!(event.modifiers, M::SHIFT);
    }

    #[test]
    fn unsupported_and_control_character_input_is_ignored() {
        assert_eq!(key(&Key::Named(N::CapsLock), None, M::empty(), false), None);
        assert_eq!(
            key(&Key::Character("\n".into()), None, M::empty(), false),
            None
        );
    }
}

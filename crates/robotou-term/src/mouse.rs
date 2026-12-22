//! Mouse support for the terminal pane: encoding of mouse events as SGR sequences for a program
//! that asked for mouse reporting, and the sub-tab strip hit test.

use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use vt100::MouseProtocolMode;

/// The SGR (`1006`) encoding of one mouse report: `ESC [ < code ; column ; row M` for a press
/// or `m` for a release. `column` and `row` are 0-based cells, sent 1-based.
pub fn sgr_sequence(code: u8, column: u16, row: u16, press: bool) -> Vec<u8> {
    let final_byte = if press { 'M' } else { 'm' };
    format!(
        "\x1b[<{code};{};{}{final_byte}",
        u32::from(column) + 1,
        u32::from(row) + 1
    )
    .into_bytes()
}

/// The button number of a mouse button in the xterm protocol.
fn button_number(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    }
}

/// The bits xterm adds for Shift, Alt and Ctrl.
fn modifier_bits(modifiers: KeyModifiers) -> u8 {
    let mut bits = 0;
    if modifiers.contains(KeyModifiers::SHIFT) {
        bits += 4;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        bits += 8;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        bits += 16;
    }
    bits
}

/// The bytes to send to a program for `ev` (already in the program's own cell coordinates),
/// given the mouse reporting mode it asked for. `None` when the mode does not report this
/// event. Releases are not reported in X10 mode; motion only with a button held (`ButtonMotion`)
/// or always (`AnyMotion`).
pub fn report(ev: &MouseEvent, mode: MouseProtocolMode) -> Option<Vec<u8>> {
    if mode == MouseProtocolMode::None {
        return None;
    }
    let mods = modifier_bits(ev.modifiers);
    let (code, press) = match ev.kind {
        MouseEventKind::Down(button) => (button_number(button) + mods, true),
        MouseEventKind::Up(button) => {
            if mode == MouseProtocolMode::Press {
                return None;
            }
            (button_number(button) + mods, false)
        }
        MouseEventKind::Drag(button) => {
            if !matches!(
                mode,
                MouseProtocolMode::ButtonMotion | MouseProtocolMode::AnyMotion
            ) {
                return None;
            }
            (32 + button_number(button) + mods, true)
        }
        MouseEventKind::Moved => {
            if mode != MouseProtocolMode::AnyMotion {
                return None;
            }
            (35 + mods, true)
        }
        MouseEventKind::ScrollUp => (64 + mods, true),
        MouseEventKind::ScrollDown => (65 + mods, true),
        MouseEventKind::ScrollLeft => (66 + mods, true),
        MouseEventKind::ScrollRight => (67 + mods, true),
    };
    Some(sgr_sequence(code, ev.column, ev.row, press))
}

/// The tab and whether its × was hit. Each label ends in " × " and is followed by
/// one space; `widths` holds the text widths in cells.
pub fn strip_hit(widths: impl IntoIterator<Item = usize>, column: u16) -> Option<(usize, bool)> {
    let mut start = 0usize;
    for (index, width) in widths.into_iter().enumerate() {
        let end = start + width + 1;
        if usize::from(column) < end {
            return Some((index, width >= 3 && usize::from(column) + 3 == end));
        }
        start = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: MouseEventKind, column: u16, row: u16, modifiers: KeyModifiers) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers,
        }
    }

    const NONE: KeyModifiers = KeyModifiers::NONE;

    #[test]
    fn sgr_sequences_are_one_based_and_end_in_m_or_lowercase_m() {
        assert_eq!(sgr_sequence(0, 0, 0, true), b"\x1b[<0;1;1M");
        assert_eq!(sgr_sequence(0, 0, 0, false), b"\x1b[<0;1;1m");
        assert_eq!(sgr_sequence(64, 79, 23, true), b"\x1b[<64;80;24M");
    }

    #[test]
    fn buttons_presses_releases_and_wheel_are_encoded() {
        let left = MouseEventKind::Down(MouseButton::Left);
        assert_eq!(
            report(&ev(left, 4, 2, NONE), MouseProtocolMode::Press),
            Some(b"\x1b[<0;5;3M".to_vec())
        );
        let right = MouseEventKind::Down(MouseButton::Right);
        assert_eq!(
            report(&ev(right, 0, 0, NONE), MouseProtocolMode::PressRelease),
            Some(b"\x1b[<2;1;1M".to_vec())
        );
        let release = MouseEventKind::Up(MouseButton::Left);
        assert_eq!(
            report(&ev(release, 0, 0, NONE), MouseProtocolMode::PressRelease),
            Some(b"\x1b[<0;1;1m".to_vec())
        );
        assert_eq!(
            report(
                &ev(MouseEventKind::ScrollUp, 3, 3, NONE),
                MouseProtocolMode::PressRelease
            ),
            Some(b"\x1b[<64;4;4M".to_vec())
        );
        assert_eq!(
            report(
                &ev(MouseEventKind::ScrollDown, 3, 3, NONE),
                MouseProtocolMode::AnyMotion
            ),
            Some(b"\x1b[<65;4;4M".to_vec())
        );
    }

    #[test]
    fn modifiers_add_their_bits() {
        let shift_ctrl = KeyModifiers::SHIFT | KeyModifiers::CONTROL;
        let kind = MouseEventKind::Down(MouseButton::Left);
        assert_eq!(
            report(&ev(kind, 9, 9, shift_ctrl), MouseProtocolMode::Press),
            Some(b"\x1b[<20;10;10M".to_vec())
        );
        assert_eq!(
            report(&ev(kind, 0, 0, KeyModifiers::ALT), MouseProtocolMode::Press),
            Some(b"\x1b[<8;1;1M".to_vec())
        );
    }

    #[test]
    fn drags_and_motion_need_the_mode_that_asks_for_them() {
        let drag = MouseEventKind::Drag(MouseButton::Left);
        assert_eq!(
            report(&ev(drag, 1, 1, NONE), MouseProtocolMode::Press),
            None
        );
        assert_eq!(
            report(&ev(drag, 1, 1, NONE), MouseProtocolMode::PressRelease),
            None
        );
        assert_eq!(
            report(&ev(drag, 1, 1, NONE), MouseProtocolMode::ButtonMotion),
            Some(b"\x1b[<32;2;2M".to_vec())
        );
        assert_eq!(
            report(
                &ev(MouseEventKind::Moved, 1, 1, NONE),
                MouseProtocolMode::ButtonMotion
            ),
            None
        );
        assert_eq!(
            report(
                &ev(MouseEventKind::Moved, 1, 1, NONE),
                MouseProtocolMode::AnyMotion
            ),
            Some(b"\x1b[<35;2;2M".to_vec())
        );
    }

    #[test]
    fn x10_mode_reports_no_releases_and_no_mode_reports_nothing() {
        let release = MouseEventKind::Up(MouseButton::Left);
        assert_eq!(
            report(&ev(release, 0, 0, NONE), MouseProtocolMode::Press),
            None
        );
        let press = MouseEventKind::Down(MouseButton::Left);
        assert_eq!(
            report(&ev(press, 0, 0, NONE), MouseProtocolMode::None),
            None
        );
        assert_eq!(
            report(
                &ev(MouseEventKind::ScrollUp, 0, 0, NONE),
                MouseProtocolMode::None
            ),
            None
        );
    }

    #[test]
    fn strip_index_follows_the_labels() {
        // Each label ends in a close button and padding.
        let widths = [8, 7];
        assert_eq!(strip_hit(widths, 0), Some((0, false)));
        assert_eq!(
            strip_hit(widths, 8),
            Some((0, false)),
            "the space after the first label"
        );
        assert_eq!(strip_hit(widths, 9), Some((1, false)));
        assert_eq!(strip_hit(widths, 16), Some((1, false)));
        assert_eq!(strip_hit(widths, 6), Some((0, true)));
        assert_eq!(strip_hit(widths, 14), Some((1, true)));
        assert_eq!(strip_hit(widths, 17), None);
    }
}

//! Terminal pane tests. The `#[cfg(unix)]` smoke test starts a real shell, and the host session
//! test one in an in-process server; everything else uses detached sessions.

use std::time::{Duration, Instant};

use ratatui::buffer::{Buffer, CellDiffOption, CellWidth};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use robotou_core::{Ctx, Handled, Pane, PaneEvent, PaneKind};
use serde_json::json;

use crate::completion::{
    Item as CompletionItem, Kind as CompletionKind, Popup as CompletionPopup,
    Status as CompletionStatus,
};
use crate::keys::{encode_key, map_color, paste_bytes};
use crate::session::TermSession;
use crate::TerminalPane;

fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, mods)
}

fn bytes(code: KeyCode, mods: KeyModifiers, app_cursor: bool) -> Option<Vec<u8>> {
    encode_key(key(code, mods), app_cursor)
}

const NONE: KeyModifiers = KeyModifiers::NONE;

#[test]
fn printable_keys_and_alt_prefix() {
    assert_eq!(bytes(KeyCode::Char('x'), NONE, false), Some(b"x".to_vec()));
    assert_eq!(
        bytes(KeyCode::Char('é'), NONE, false),
        Some("é".as_bytes().to_vec())
    );
    assert_eq!(
        bytes(KeyCode::Char('x'), KeyModifiers::ALT, false),
        Some(vec![0x1b, b'x'])
    );
}

#[test]
fn control_letters_and_punctuation() {
    assert_eq!(
        bytes(KeyCode::Char('c'), KeyModifiers::CONTROL, false),
        Some(vec![3])
    );
    assert_eq!(
        bytes(KeyCode::Char('Q'), KeyModifiers::CONTROL, false),
        Some(vec![17]),
        "Ctrl+Q is 0x11 whatever the case"
    );
    assert_eq!(
        bytes(KeyCode::Char('['), KeyModifiers::CONTROL, false),
        Some(vec![27])
    );
    assert_eq!(
        bytes(KeyCode::Char('/'), KeyModifiers::CONTROL, false),
        Some(vec![31])
    );
    assert_eq!(
        bytes(
            KeyCode::Char('x'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            false
        ),
        Some(vec![0x1b, 24])
    );
    assert_eq!(
        bytes(KeyCode::Char('~'), KeyModifiers::CONTROL, false),
        None
    );
}

#[test]
fn enter_tab_backspace_escape() {
    assert_eq!(bytes(KeyCode::Enter, NONE, false), Some(b"\r".to_vec()));
    assert_eq!(bytes(KeyCode::Tab, NONE, false), Some(b"\t".to_vec()));
    assert_eq!(bytes(KeyCode::Backspace, NONE, false), Some(vec![0x7f]));
    assert_eq!(bytes(KeyCode::Esc, NONE, false), Some(vec![0x1b]));
    assert_eq!(
        bytes(KeyCode::BackTab, KeyModifiers::SHIFT, false),
        Some(b"\x1b[Z".to_vec())
    );
}

#[test]
fn ineligible_ctrl_space_forwards_native_nul() {
    let mut pane = TerminalPane::new_detached();
    pane.sessions.push(TermSession::detached(
        "bash",
        std::path::Path::new("/workspace"),
        (4, 20),
    ));
    pane.active = 0;
    pane.assistance_focused = true;
    assert_eq!(
        pane.handle_key(
            key(KeyCode::Char(' '), KeyModifiers::CONTROL),
            &mut Ctx::new()
        ),
        Handled::Yes
    );
    assert_eq!(pane.sessions[0].unsent(), [0]);

    pane.handle_key(
        key(KeyCode::Char('2'), KeyModifiers::CONTROL),
        &mut Ctx::new(),
    );
    assert_eq!(pane.sessions[0].unsent(), [0, 0]);
}

fn popup_fixture(status: CompletionStatus) -> (tempfile::TempDir, TerminalPane) {
    let dir = tempfile::tempdir().unwrap();
    let history = crate::history::WorkspaceHistory::open(
        dir.path(),
        crate::history::WorkspaceIdentity::local(dir.path(), "bash"),
    );
    crate::history::wait_service();
    let mut session = TermSession::detached("bash", dir.path(), (4, 20));
    session.admit_completion_for_test("cat w", dir.path(), history);
    let context = session
        .completion_context()
        .expect("the popup fixture is a live admitted presentation");
    let mut pane = TerminalPane::new_detached();
    pane.sessions.push(session);
    pane.active = 0;
    pane.assistance_focused = true;
    pane.completion_popup = Some(CompletionPopup {
        context,
        generation: 1,
        deadline: Instant::now() + crate::completion::PROVIDER_DEADLINE,
        status,
        selected: 0,
        first: 0,
        area: None,
        hit_area: None,
        displayed: None,
        visible_indices: Vec::new(),
        viewport_rows: 0,
    });
    (dir, pane)
}

#[test]
#[cfg_attr(windows, ignore = "the completion popup is disabled on Windows")]
fn eligible_ctrl_2_forwards_native_nul_without_opening_completion() {
    let _policy = crate::history::TEST_POLICY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::history::configure_policy(true, Vec::new()).unwrap();
    let (_dir, mut pane) = popup_fixture(CompletionStatus::Loading);
    pane.dismiss_completion();
    assert_eq!(
        pane.handle_key(
            key(KeyCode::Char('2'), KeyModifiers::CONTROL),
            &mut Ctx::new()
        ),
        Handled::Yes
    );
    assert!(pane.completion_popup.is_none());
    assert_eq!(pane.sessions[0].unsent(), [0]);
}

#[test]
fn remote_pane_never_opens_popup_and_keeps_native_ctrl_space() {
    let mut pane = TerminalPane::new_detached();
    pane.remote = true;
    pane.sessions.push(TermSession::detached(
        "remote",
        std::path::Path::new("/host"),
        (4, 20),
    ));
    pane.active = 0;
    pane.assistance_focused = true;
    pane.handle_key(
        key(KeyCode::Char(' '), KeyModifiers::CONTROL),
        &mut Ctx::new(),
    );
    assert!(pane.completion_popup.is_none());
    assert_eq!(pane.sessions[0].unsent(), [0]);
}

#[test]
#[cfg_attr(windows, ignore = "the completion popup is disabled on Windows")]
fn popup_tab_and_backtab_forward_exactly_once_in_every_state() {
    let _policy = crate::history::TEST_POLICY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::history::configure_policy(true, Vec::new()).unwrap();
    let selected = CompletionItem {
        value: "with one.txt".into(),
        insertion: "ith\\ one.txt".into(),
        kind: CompletionKind::File,
        history_line: None,
    };
    let states = [
        (CompletionStatus::Loading, false),
        (CompletionStatus::Ready(Vec::new()), false),
        (
            CompletionStatus::Ready(vec![CompletionItem {
                value: "with space.txt".into(),
                insertion: "ith\\ space.txt".into(),
                kind: CompletionKind::File,
                history_line: None,
            }]),
            false,
        ),
        (
            CompletionStatus::Ready(vec![
                selected.clone(),
                CompletionItem {
                    value: "with two.txt".into(),
                    insertion: "ith\\ two.txt".into(),
                    kind: CompletionKind::File,
                    history_line: None,
                },
            ]),
            true,
        ),
    ];
    for (status, has_drawn_selection) in states {
        for (code, expected) in [
            (KeyCode::Tab, b"\t".as_slice()),
            (KeyCode::BackTab, b"\x1b[Z".as_slice()),
        ] {
            let (_dir, mut pane) = popup_fixture(status.clone());
            assert!(pane.completion_popup_is_live());
            if has_drawn_selection {
                let popup = pane.completion_popup.as_mut().unwrap();
                popup.displayed = Some(crate::completion::DisplayedCompletion {
                    identity: popup.context.identity,
                    index: 0,
                    item: selected.clone(),
                });
            }
            assert_eq!(
                pane.handle_key(key(code, NONE), &mut Ctx::new()),
                Handled::Yes
            );
            assert!(pane.completion_popup.is_none());
            assert_eq!(pane.sessions[0].unsent(), expected);
        }
    }
}

#[test]
#[cfg_attr(windows, ignore = "the completion popup is disabled on Windows")]
fn popup_navigation_escape_other_key_and_mouse_close_follow_policy() {
    let _policy = crate::history::TEST_POLICY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::history::configure_policy(true, Vec::new()).unwrap();
    let ready = || {
        CompletionStatus::Ready(vec![
            CompletionItem {
                value: "one".into(),
                insertion: "ne".into(),
                kind: CompletionKind::File,
                history_line: None,
            },
            CompletionItem {
                value: "two".into(),
                insertion: "wo".into(),
                kind: CompletionKind::File,
                history_line: None,
            },
        ])
    };
    let (_dir, mut pane) = popup_fixture(ready());
    pane.handle_key(key(KeyCode::Down, NONE), &mut Ctx::new());
    assert_eq!(pane.completion_popup.as_ref().unwrap().selected, 1);
    assert!(pane.sessions[0].unsent().is_empty());

    let (_dir, mut pane) = popup_fixture(ready());
    pane.handle_key(key(KeyCode::Char('x'), NONE), &mut Ctx::new());
    assert!(pane.completion_popup.is_none());
    assert_eq!(pane.sessions[0].unsent(), b"x");

    let (_dir, mut pane) = popup_fixture(CompletionStatus::Loading);
    pane.handle_key(key(KeyCode::Enter, NONE), &mut Ctx::new());
    assert!(pane.completion_popup.is_none());
    assert_eq!(pane.sessions[0].unsent(), b"\r");

    let (_dir, mut pane) = popup_fixture(ready());
    pane.completion_popup.as_mut().unwrap().hit_area = Some(Rect::new(2, 2, 8, 2));
    let event = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 0,
        row: 1,
        modifiers: NONE,
    };
    pane.handle_mouse(event, &mut Ctx::new());
    assert!(pane.completion_popup.is_none());
}

#[test]
#[cfg_attr(windows, ignore = "the completion popup is disabled on Windows")]
fn app_owned_keys_and_non_left_mouse_events_dismiss_the_popup() {
    let _policy = crate::history::TEST_POLICY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::history::configure_policy(true, Vec::new()).unwrap();
    let (_dir, mut pane) = popup_fixture(CompletionStatus::Loading);
    Pane::app_key(&mut pane, key(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert!(pane.completion_popup.is_none());

    let (_dir, mut pane) = popup_fixture(CompletionStatus::Loading);
    Pane::app_mouse(
        &mut pane,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: NONE,
        },
    );
    assert!(pane.completion_popup.is_none());

    let (_dir, mut pane) = popup_fixture(CompletionStatus::Loading);
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: 2,
            row: 2,
            modifiers: NONE,
        },
        &mut Ctx::new(),
    );
    assert!(pane.completion_popup.is_none());
}

#[test]
fn arrows_follow_application_cursor_mode() {
    assert_eq!(bytes(KeyCode::Up, NONE, false), Some(b"\x1b[A".to_vec()));
    assert_eq!(bytes(KeyCode::Up, NONE, true), Some(b"\x1bOA".to_vec()));
    assert_eq!(bytes(KeyCode::Left, NONE, false), Some(b"\x1b[D".to_vec()));
    assert_eq!(bytes(KeyCode::Home, NONE, false), Some(b"\x1b[H".to_vec()));
    assert_eq!(bytes(KeyCode::End, NONE, true), Some(b"\x1bOF".to_vec()));
}

#[test]
fn modified_cursor_keys_use_the_xterm_form() {
    assert_eq!(
        bytes(KeyCode::Right, KeyModifiers::CONTROL, false),
        Some(b"\x1b[1;5C".to_vec())
    );
    assert_eq!(
        bytes(KeyCode::Up, KeyModifiers::SHIFT, true),
        Some(b"\x1b[1;2A".to_vec()),
        "a modifier overrides application mode"
    );
}

#[test]
fn editing_and_paging_keys() {
    assert_eq!(
        bytes(KeyCode::Insert, NONE, false),
        Some(b"\x1b[2~".to_vec())
    );
    assert_eq!(
        bytes(KeyCode::Delete, NONE, false),
        Some(b"\x1b[3~".to_vec())
    );
    assert_eq!(
        bytes(KeyCode::PageUp, NONE, false),
        Some(b"\x1b[5~".to_vec())
    );
    assert_eq!(
        bytes(KeyCode::PageDown, KeyModifiers::CONTROL, false),
        Some(b"\x1b[6;5~".to_vec())
    );
}

#[test]
fn function_keys() {
    assert_eq!(bytes(KeyCode::F(1), NONE, false), Some(b"\x1bOP".to_vec()));
    assert_eq!(bytes(KeyCode::F(4), NONE, false), Some(b"\x1bOS".to_vec()));
    assert_eq!(
        bytes(KeyCode::F(5), NONE, false),
        Some(b"\x1b[15~".to_vec())
    );
    assert_eq!(
        bytes(KeyCode::F(12), NONE, false),
        Some(b"\x1b[24~".to_vec())
    );
    assert_eq!(bytes(KeyCode::F(13), NONE, false), None);
}

#[test]
fn release_events_send_nothing() {
    let mut release = key(KeyCode::Char('a'), NONE);
    release.kind = ratatui::crossterm::event::KeyEventKind::Release;
    assert_eq!(encode_key(release, false), None);
}

#[test]
fn paste_is_wrapped_only_when_bracketed_paste_is_on() {
    assert_eq!(paste_bytes("ls", false), b"ls".to_vec());
    assert_eq!(paste_bytes("ls", true), b"\x1b[200~ls\x1b[201~".to_vec());
    assert_eq!(
        paste_bytes("a\x1b[201~b", true),
        b"\x1b[200~a[201~b\x1b[201~".to_vec(),
        "every escape byte in pasted content is removed"
    );
}

#[test]
fn colours_map_to_ratatui() {
    assert_eq!(map_color(vt100::Color::Default), Color::Reset);
    assert_eq!(map_color(vt100::Color::Idx(1)), Color::Red);
    assert_eq!(map_color(vt100::Color::Idx(15)), Color::White);
    assert_eq!(map_color(vt100::Color::Idx(200)), Color::Indexed(200));
    assert_eq!(map_color(vt100::Color::Rgb(1, 2, 3)), Color::Rgb(1, 2, 3));
}

fn detached() -> TerminalPane {
    TerminalPane::new_detached()
}

fn names(pane: &TerminalPane) -> Vec<String> {
    pane.session_names()
}

fn screen_text(pane: &mut TerminalPane, width: u16, height: u16, focused: bool) -> String {
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    pane.render(area, &mut buf, focused, &mut Vec::new());
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn parser_with(input: &str, rows: u16, cols: u16) -> vt100::Parser {
    let mut parser = vt100::Parser::new(
        std::num::NonZeroU16::new(rows).unwrap(),
        std::num::NonZeroU16::new(cols).unwrap(),
        100,
    );
    parser.process(input.as_bytes());
    parser
}

fn draw_parser(parser: &vt100::Parser, rows: u16, cols: u16) -> Buffer {
    let area = Rect::new(0, 0, cols, rows);
    let mut buf = Buffer::empty(area);
    crate::view::draw_screen(area, &mut buf, parser.screen(), false, None);
    buf
}

#[test]
fn one_column_symbols_preserve_combining_marks_and_sanitize_mismatches() {
    assert_eq!(crate::view::one_column_symbol("e\u{0301}"), "e\u{0301}");
    assert_eq!(crate::view::one_column_symbol("\u{0007}"), " ");
    assert_eq!(crate::view::one_column_symbol("中"), " ");
}

#[test]
fn ghost_clipping_keeps_cjk_combining_and_emoji_clusters_whole() {
    assert_eq!(
        crate::view::ghost_slice("中e\u{0301}😀x", 6),
        "中e\u{0301}😀x"
    );
    assert_eq!(crate::view::ghost_slice("中e\u{0301}😀x", 4), "中e\u{0301}");
    assert_eq!(crate::view::ghost_slice("a中", 2), "a");
    assert_eq!(crate::view::ghost_slice("🇯🇵x", 1), "");
    assert_eq!(crate::view::ghost_slice("🇯🇵x", 2), "🇯🇵");

    let area = Rect::new(0, 0, 6, 1);
    let mut buf = Buffer::empty(area);
    crate::view::draw_ghost(area, &mut buf, (0, 0), "中e\u{0301}😀x");
    assert_eq!(buf[(0, 0)].symbol(), "中");
    assert_eq!(buf[(1, 0)].diff_option, CellDiffOption::Skip);
    assert_eq!(buf[(2, 0)].symbol(), "e\u{0301}");
    assert_eq!(buf[(3, 0)].symbol(), "😀");
    assert_eq!(buf[(4, 0)].diff_option, CellDiffOption::Skip);
    assert_eq!(buf[(5, 0)].symbol(), "x");
    for col in [0, 2, 3, 5] {
        assert_eq!(buf[(col, 0)].fg, Color::DarkGray);
    }
    assert!(
        !buf[(0, 0)].modifier.contains(Modifier::DIM),
        "the cursor cell"
    );
    assert!(buf[(0, 0)].modifier.contains(Modifier::REVERSED));
    for col in [2, 3, 5] {
        assert!(buf[(col, 0)].modifier.contains(Modifier::DIM));
    }
}

#[test]
fn ghost_rendering_is_safe_in_one_two_and_three_column_panes_and_at_the_edge() {
    for (width, expected) in [(1, " "), (2, "中"), (3, "中a")] {
        let area = Rect::new(0, 0, width, 1);
        let mut buf = Buffer::empty(area);
        crate::view::draw_ghost(area, &mut buf, (0, 0), "中a");
        let shown = (0..width)
            .filter(|col| buf[(*col, 0)].diff_option != CellDiffOption::Skip)
            .map(|col| buf[(col, 0)].symbol())
            .collect::<String>();
        assert_eq!(shown, expected, "width {width}");
    }

    let area = Rect::new(0, 0, 6, 1);
    let mut buf = Buffer::empty(area);
    crate::view::draw_ghost(area, &mut buf, (0, 4), "a中");
    assert_eq!(buf[(4, 0)].symbol(), "a");
    assert_eq!(
        buf[(5, 0)].symbol(),
        " ",
        "wide suffix was split at the edge"
    );
}

#[test]
fn wide_table_cells_skip_continuations_without_erasing_them_on_the_next_diff() {
    let parser = parser_with("┌──────┐\r\n│ 中文 │\r\n└──────┘", 3, 8);
    let next = draw_parser(&parser, 3, 8);

    for col in [3, 5] {
        assert_eq!(
            next[(col, 1)].diff_option,
            CellDiffOption::Skip,
            "column {col} is covered by its wide lead"
        );
    }

    let mut previous = next.clone();
    previous[(3, 1)].reset();
    previous[(3, 1)]
        .set_symbol("overlay")
        .set_diff_option(CellDiffOption::None);
    let diff = previous.diff(&next);
    assert!(
        diff.iter().all(|(x, y, _)| (*x, *y) != (3, 1)),
        "the continuation must be covered by 中, not cleared separately: {diff:?}"
    );
}

#[test]
fn variation_selector_grapheme_has_safe_width_and_keeps_the_table_border() {
    let parser = parser_with("| ⚠️ | ok |", 1, 11);
    let warning = parser.screen().cell(0, 2).expect("warning cell");
    assert_eq!(warning.contents(), "⚠️");
    assert!(
        warning.is_wide(),
        "vt100 0.18 accounts for emoji presentation selectors"
    );

    let next = draw_parser(&parser, 1, 11);
    assert_eq!(next[(2, 0)].cell_width(), 2);
    assert_eq!(next[(3, 0)].diff_option, CellDiffOption::Skip);
    for col in [0, 1, 4, 5, 6, 7, 8, 9, 10] {
        assert_eq!(
            next[(col, 0)].cell_width(),
            1,
            "narrow cell {col} was widened by the grapheme: {:?}",
            next[(col, 0)].symbol()
        );
    }
    assert_eq!(next[(5, 0)].symbol(), "|");

    let mut previous = Buffer::empty(Rect::new(0, 0, 11, 1));
    for col in 0..11 {
        previous[(col, 0)].set_symbol("x");
    }
    let diff = previous.diff(&next);
    assert!(
        diff.iter()
            .any(|(x, y, cell)| (*x, *y, cell.symbol()) == (5, 0, "|")),
        "the border after the grapheme was skipped by the diff: {diff:?}"
    );
}

#[test]
fn a_wide_character_at_the_terminal_right_edge_is_rendered_as_one_safe_cell() {
    let parser = parser_with("\x1b[1;8H中", 1, 8);
    let buf = draw_parser(&parser, 1, 8);
    let edge = &buf[(7, 0)];
    assert_eq!(edge.cell_width(), 1);
    assert_eq!(edge.diff_option, CellDiffOption::None);
    assert_ne!(edge.symbol(), "中", "a width-two symbol would overflow");
}

#[test]
fn scrollbar_cleanup_only_runs_for_a_drawn_bar_and_preserves_lead_style() {
    let area = Rect::new(0, 0, 4, 2);
    let position = robotou_core::ScrollPosition::new(3, 2, 0);
    let style = Style::default()
        .fg(Color::Yellow)
        .bg(Color::Blue)
        .add_modifier(Modifier::REVERSED);
    let mut buf = Buffer::empty(area);
    buf[(2, 0)]
        .set_symbol("中")
        .set_style(style)
        .set_diff_option(CellDiffOption::None);
    buf[(3, 0)].set_diff_option(CellDiffOption::Skip);

    robotou_core::scrollbar::set_enabled(false);
    let hidden = crate::draw_terminal_scrollbar(area, position, 1, true, &mut buf);
    robotou_core::scrollbar::set_enabled(true);
    assert!(hidden.is_none());
    assert_eq!(buf[(2, 0)].symbol(), "中");
    assert_eq!(buf[(3, 0)].diff_option, CellDiffOption::Skip);

    assert!(crate::draw_terminal_scrollbar(area, position, 1, true, &mut buf).is_some());
    assert_eq!(buf[(2, 0)].symbol(), " ");
    assert_eq!(buf[(2, 0)].fg, Color::Yellow);
    assert_eq!(buf[(2, 0)].bg, Color::Blue);
    assert_eq!(buf[(2, 0)].modifier, Modifier::REVERSED);
    assert_eq!(buf[(2, 0)].diff_option, CellDiffOption::None);
    assert_eq!(buf[(3, 0)].diff_option, CellDiffOption::None);
}

#[test]
fn a_scrollback_bar_clears_a_wide_character_split_by_its_column() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    screen_text(&mut pane, 8, 4, true);
    for _ in 0..8 {
        pane.sessions[0].write("aaaaaa中\r\n".as_bytes()).unwrap();
    }
    let history = pane.sessions[0].scrollback_len();
    assert!(history > 0);

    let (scrollback, row) = (1..=history)
        .find_map(|scrollback| {
            pane.sessions[0].set_scrollback(scrollback);
            pane.sessions[0].screen_with(|screen| {
                (0..3).find_map(|row| {
                    let lead = screen.cell(row, 6)?;
                    let tail = screen.cell(row, 7)?;
                    (lead.is_wide() && tail.is_wide_continuation()).then_some((scrollback, row))
                })
            })
        })
        .expect("a scrolled-back wide character at the right edge");
    pane.sessions[0].set_scrollback(scrollback);

    let area = Rect::new(0, 0, 8, 4);
    let mut buf = Buffer::empty(area);
    let mut bars = Vec::new();
    pane.render(area, &mut buf, true, &mut bars);
    let y = row + 1;
    assert_eq!(buf[(6, y)].cell_width(), 1, "orphaned wide lead");
    assert_eq!(buf[(6, y)].diff_option, CellDiffOption::None);
    assert_eq!(
        buf[(7, y)].diff_option,
        CellDiffOption::None,
        "scrollbar track must not inherit continuation state"
    );
    assert!(bars
        .iter()
        .any(|bar| bar.part == robotou_core::ScrollbarPart::Terminal));
}

#[test]
fn detached_pane_without_sessions_says_not_started() {
    let mut pane = detached();
    assert!(screen_text(&mut pane, 40, 3, false).contains("terminal (not started)"));
    assert!(names(&pane).is_empty());
    assert_eq!(pane.kind(), PaneKind::Terminal);
    assert_eq!(pane.title(), "terminal");
}

#[test]
fn new_sub_tabs_are_named_and_switch_with_wrap() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    assert_eq!(names(&pane), ["shell 1", "shell 2"]);
    assert_eq!(pane.active_index(), 1);

    pane.handle_event(&PaneEvent::SubTab(1), &mut ctx);
    assert_eq!(pane.active_index(), 0, "next wraps to the first");
    pane.handle_event(&PaneEvent::SubTab(-1), &mut ctx);
    assert_eq!(pane.active_index(), 1, "previous wraps to the last");
    assert!(ctx.is_empty());
}

#[test]
fn rename_and_run_commands_by_id() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    assert!(pane.run_command("term.new", &["build".into()], &mut ctx));
    assert_eq!(names(&pane), ["build"]);
    assert!(pane.run_command("term.rename", &["ci".into()], &mut ctx));
    assert_eq!(names(&pane), ["ci"]);
    assert!(pane.run_command("term.run", &["echo".into(), "hi".into()], &mut ctx));
    assert_eq!(pane.pending_writes(), b"echo hi\r".to_vec());
    assert!(!pane.run_command("editor.save", &[], &mut ctx));
    assert!(ctx.is_empty());
}

#[test]
fn run_without_a_session_opens_one_first() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command("term.run", &["ls".into()], &mut ctx);
    assert_eq!(names(&pane), ["shell 1"]);
    assert_eq!(pane.pending_writes(), b"ls\r".to_vec());
}

#[test]
fn empty_arguments_are_refused_with_a_message() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command("term.run", &[], &mut ctx);
    pane.run_command("term.rename", &["   ".into()], &mut ctx);
    assert_eq!(
        ctx.take_requests(),
        vec![
            robotou_core::Request::Notify("usage: term run <command>".into()),
            robotou_core::Request::Notify("usage: term rename <name>".into()),
        ]
    );
    assert!(names(&pane).is_empty(), "refused commands open nothing");
}

#[test]
fn closing_the_last_sub_tab_hides_the_panel() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
    assert_eq!(names(&pane), ["shell 1"]);
    assert!(pane.tick_ctx(&mut ctx) || ctx.is_empty());
    assert!(ctx.is_empty(), "a session is left: the panel stays");
    pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
    assert!(names(&pane).is_empty(), "no fresh shell takes its place");
    pane.tick_ctx(&mut ctx);
    assert_eq!(
        ctx.take_requests(),
        vec![robotou_core::Request::Run {
            command: "panel.hide_terminal".into(),
            args: Vec::new()
        }]
    );
    pane.tick_ctx(&mut ctx);
    assert!(ctx.is_empty(), "asked once");
}

#[test]
fn in_a_remote_workspace_new_sessions_are_asked_of_the_app() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command("term.remote_mode", &["on".into()], &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.run_command("term.new", &["build".into()], &mut ctx);
    assert!(names(&pane).is_empty(), "no local shell starts");
    pane.tick_ctx(&mut ctx);
    assert_eq!(
        ctx.take_requests(),
        vec![robotou_core::Request::Run {
            command: "remote.terminal_new".into(),
            args: vec!["build".into()]
        }],
        "the newest request wins"
    );
    pane.run_command("term.remote_mode", &["off".into()], &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    assert_eq!(names(&pane), ["shell 1"], "local again");
}

#[test]
fn the_scrollback_thumb_can_start_a_drag() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    screen_text(&mut pane, 20, 6, true);
    let text = (0..30).map(|n| format!("line {n}\n")).collect::<String>();
    pane.run_command("term.run", &[text], &mut ctx);
    pane.handle_key(key(KeyCode::PageUp, KeyModifiers::SHIFT), &mut ctx);
    let area = Rect::new(0, 0, 20, 6);
    let mut buf = Buffer::empty(area);
    let mut bars = Vec::new();
    pane.render(area, &mut buf, true, &mut bars);
    let region = bars
        .into_iter()
        .find(|region| region.part == robotou_core::ScrollbarPart::Terminal)
        .expect("terminal bar");
    assert!(robotou_core::scrollbar::ScrollDrag::start(region, region.bar.thumb.y).is_some());
}

#[test]
fn scrolling_with_shift_page_keys_and_reset_on_other_keys() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    // Render once so the pane knows its size: a page is the height of the screen area.
    screen_text(&mut pane, 20, 6, true);
    let mut text = String::new();
    for i in 0..100 {
        text.push_str(&format!("line {i}\r"));
    }
    pane.run_command("term.run", &[text], &mut ctx);
    let page_up = key(KeyCode::PageUp, KeyModifiers::SHIFT);
    assert_eq!(pane.handle_key(page_up, &mut ctx), Handled::Yes);
    assert_eq!(
        pane.sessions[pane.active].scrollback(),
        5,
        "one page of 5 rows"
    );
    let shown = screen_text(&mut pane, 20, 6, true);
    assert!(
        !shown.contains("line 99"),
        "the view moved back into history"
    );
    assert!(shown.contains("line 9"));

    pane.handle_key(key(KeyCode::Char('x'), NONE), &mut ctx);
    assert_eq!(
        pane.sessions[pane.active].scrollback(),
        0,
        "a typed key returns to the live screen"
    );
    assert!(pane.pending_writes().ends_with(b"x"));
}

#[test]
fn keys_and_paste_reach_a_detached_session() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    assert_eq!(
        pane.handle_key(key(KeyCode::Char('o'), NONE), &mut ctx),
        Handled::Yes
    );
    assert_eq!(
        pane.handle_key(key(KeyCode::Char('k'), NONE), &mut ctx),
        Handled::Yes
    );
    assert_eq!(pane.pending_writes(), b"ok".to_vec());
    assert!(pane.run_command("term.paste", &["pasted".into()], &mut ctx));
    assert_eq!(pane.pending_writes(), b"okpasted".to_vec());
    assert!(screen_text(&mut pane, 30, 4, true).contains("okpasted"));
}

#[test]
fn alternate_screen_gives_esc_to_the_program() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    assert!(!pane.wants_esc());
    pane.run_command("term.run", &["\x1b[?1049h".into()], &mut ctx);
    assert!(pane.wants_esc(), "vim-like programs own Esc");
    assert_eq!(
        pane.handle_key(key(KeyCode::Esc, NONE), &mut ctx),
        Handled::Yes
    );
    assert_eq!(pane.pending_writes().last(), Some(&0x1b));
}

#[test]
fn save_state_round_trip_keeps_names_and_active_tab() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command("term.new", &["build".into()], &mut ctx);
    pane.run_command("term.new", &["logs".into()], &mut ctx);
    pane.handle_event(&PaneEvent::SubTab(-1), &mut ctx);
    let state = pane.save_state();
    assert_eq!(state["active"], json!(0));

    let back = TerminalPane::from_state(&state);
    assert!(
        back.session_names().is_empty(),
        "shells start on the first render"
    );
    assert_eq!(back.pending_active, 0);
    let specs: Vec<String> = back.pending.iter().map(|s| s.name.clone()).collect();
    assert_eq!(specs, ["build", "logs"]);
}

#[test]
fn from_state_skips_missing_directories() {
    let state = json!({
        "root": "/definitely/not/here",
        "sessions": [{"name": "one", "cwd": "/definitely/not/here/either"}],
        "active": 0,
    });
    let back = TerminalPane::from_state(&state);
    assert_eq!(back.pending.len(), 1);
    assert_eq!(
        back.pending[0].cwd,
        std::path::PathBuf::from("/definitely/not/here")
    );
}

#[test]
fn rendering_a_new_size_resizes_active_and_background_terminal_tabs() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    assert_eq!(pane.active_index(), 1);

    screen_text(&mut pane, 53, 12, true);
    assert_eq!(pane.size, (11, 53));
    for (index, session) in pane.sessions.iter().enumerate() {
        assert_eq!(
            session.screen_with(|screen| {
                let (rows, cols) = screen.size();
                (rows.get(), cols.get())
            }),
            (11, 53),
            "sub-tab {index} kept stale geometry"
        );
    }
}

#[test]
fn term_resize_updates_the_pane_and_sessions_before_any_render() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);

    assert!(pane.run_command("term.resize", &["17".into(), "61".into()], &mut ctx));
    assert_eq!(pane.size, (17, 61));
    for session in &pane.sessions {
        assert_eq!(
            session.screen_with(|screen| {
                let (rows, cols) = screen.size();
                (rows.get(), cols.get())
            }),
            (17, 61)
        );
    }
}

#[test]
fn output_on_a_background_sub_tab_marks_it_unread_until_shown() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::SubTab(-1), &mut ctx);
    assert_eq!(pane.active_index(), 0);

    pane.sessions[1].write(b"build finished\r").unwrap();
    assert!(pane.tick(), "the output sets the dirty flag");
    assert!(!pane.tick(), "and it is consumed by tick");
    let labels = pane.tab_labels();
    assert!(labels[1].0.contains('●'), "background tab shows the mark");
    assert!(!labels[0].0.contains('●'));

    pane.handle_event(&PaneEvent::SubTab(1), &mut ctx);
    assert!(
        !pane.tab_labels()[1].0.contains('●'),
        "viewing clears the mark"
    );
}

#[test]
fn events_on_an_empty_pane_are_harmless() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::SubTab(3), &mut ctx);
    assert!(names(&pane).is_empty());
    assert!(ctx.is_empty());
}

/// Polls `check` until it returns true or five seconds pass.
#[cfg(unix)]
fn wait_for(mut check: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[cfg(unix)]
#[test]
fn smoke_a_real_shell_prints_into_the_screen() {
    let dir = std::env::temp_dir();
    let mut session =
        TermSession::spawn("sh", &dir, (24, 80), "/bin/sh").expect("/bin/sh must start on unix");
    session.write(b"echo robotou-$((40+2))\r").unwrap();
    let found = wait_for(|| {
        session.take_dirty();
        session.screen_with(|s| s.contents().contains("robotou-42"))
    });
    session.kill();
    assert!(found, "the shell output reached the vt100 screen");
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn wheel_without_mouse_reporting_is_not_sent_to_the_shell() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command("term.paste", &["hi".into()], &mut ctx);
    let before = pane.pending_writes();
    assert_eq!(
        pane.handle_mouse(mouse(MouseEventKind::ScrollUp, 2, 3), &mut ctx),
        Handled::Yes
    );
    assert_eq!(
        pane.pending_writes(),
        before,
        "the wheel scrolls the view instead"
    );
}

#[test]
fn a_program_that_asked_for_mouse_reporting_gets_sgr_sequences() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    // Turn on button reporting with SGR encoding, the way vim and htop do.
    pane.run_command("term.paste", &["\x1b[?1002h\x1b[?1006h".into()], &mut ctx);
    // The strip is row 0, so body row 2 is terminal row 3 here and row 3 in the program.
    pane.handle_mouse(mouse(MouseEventKind::ScrollUp, 2, 3), &mut ctx);
    pane.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 4, 1),
        &mut ctx,
    );
    let sent = pane.pending_writes();
    assert!(sent.ends_with(b"\x1b[<64;3;3M\x1b[<0;5;1M"), "got {sent:?}");
}

#[test]
fn clicking_the_strip_switches_sub_tabs() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    assert_eq!(pane.active_index(), 1);
    // The first label is followed by a space; clicking its last text cell selects it.
    let first_width = pane.tab_labels()[0].0.chars().count() as u16;
    pane.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), first_width - 1, 0),
        &mut ctx,
    );
    assert_eq!(pane.active_index(), 0);
}

/// Ticks `pane` until `done`, or fails after 10 s.
fn tick_until(
    pane: &mut TerminalPane,
    what: &str,
    mut done: impl FnMut(&mut TerminalPane) -> bool,
) {
    let start = Instant::now();
    while !done(pane) {
        assert!(start.elapsed() < Duration::from_secs(10), "{what}");
        pane.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn launch_count(file: &std::path::Path) -> usize {
    std::fs::read_to_string(file)
        .map(|t| t.lines().count())
        .unwrap_or(0)
}

/// A command that, like `ssh` losing its connection, exits with 255 the first two times, then
/// stays up. Each start appends a line to `count`, so the starts can be counted.
#[cfg(unix)]
fn flaky_command(count: &std::path::Path) -> Vec<String> {
    let script = format!(
        "echo start >> '{c}'; n=$(wc -l < '{c}'); echo run-$n; if [ $n -lt 3 ]; then exit 255; fi; exec sleep 30",
        c = count.display()
    );
    vec!["-c".into(), script]
}

#[cfg(unix)]
#[test]
fn a_lost_connection_starts_the_command_again_one_at_a_time() {
    let dir = std::env::temp_dir().join(format!("robotou-relaunch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let count = dir.join("starts");
    let _ = std::fs::remove_file(&count);
    let mut pane = TerminalPane::new(dir.clone());
    pane.open_command(
        "dev (remote)",
        "sh",
        &flaky_command(&count),
        true,
        Duration::from_millis(50),
    )
    .unwrap();
    tick_until(&mut pane, "never reached the third start", |_| {
        launch_count(&count) >= 3
    });
    // The third run stays up: no more starts, and the screen is the third run's.
    std::thread::sleep(Duration::from_millis(400));
    pane.tick();
    assert_eq!(
        launch_count(&count),
        3,
        "one start after each loss, never two at once"
    );
    tick_until(&mut pane, "the third run never printed", |p| {
        p.recent_output(5).unwrap_or_default().contains("run-3")
    });
    let session = &pane.sessions[pane.active];
    assert_eq!(session.relaunch.as_ref().unwrap().launches, 3);
    assert!(!session.exited());
    // Not saved: it means nothing without its connection.
    let state = pane.save_state();
    assert!(!state.to_string().contains("dev (remote)"), "{state}");
    // Opening it again switches to it rather than starting a second one.
    pane.open_command(
        "dev (remote)",
        "sh",
        &flaky_command(&count),
        true,
        Duration::from_millis(50),
    )
    .unwrap();
    assert_eq!(
        pane.session_names()
            .iter()
            .filter(|n| *n == "dev (remote)")
            .count(),
        1
    );
    pane.close_named("dev (remote)");
    assert!(pane.session_names().iter().all(|n| n != "dev (remote)"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_reconnect_that_cannot_start_shows_when_it_gives_up() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing").to_string_lossy().into_owned();
    let mut pane = TerminalPane::new(dir.path().to_path_buf());
    let mut session = TermSession::detached("dev (remote)", dir.path(), (24, 80));
    let mut relaunch = crate::relaunch::Relaunch::new(&missing, &[], Duration::from_millis(1));
    relaunch.state = crate::relaunch::RelaunchState::Waiting(Instant::now());
    session.relaunch = Some(relaunch);
    pane.sessions.push(session);

    tick_until(&mut pane, "the exhausted retries were not shown", |pane| {
        pane.recent_output(20)
            .unwrap_or_default()
            .contains("gave up after 3 tries")
    });
    let output = pane.recent_output(20).unwrap();
    assert!(output.contains("cannot reconnect"), "{output}");
}

#[cfg(unix)]
#[test]
fn a_session_that_gave_up_reconnecting_starts_again_when_opened() {
    let dir = std::env::temp_dir().join(format!("robotou-relaunch-gave-up-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let count = dir.join("starts");
    let _ = std::fs::remove_file(&count);
    let mut pane = TerminalPane::new(dir.clone());
    // Always lost at once (ssh's 255).
    let script = format!("echo start >> '{}'; exit 255", count.display());
    let args = vec!["-c".to_string(), script];
    pane.open_command("dev (remote)", "sh", &args, true, Duration::from_millis(10))
        .unwrap();
    let ended = |p: &mut TerminalPane| {
        p.recent_output(5)
            .unwrap_or_default()
            .contains("gave up after 3 tries")
    };
    tick_until(&mut pane, "never gave up", ended);
    let tries = 1 + robotou_core::RECONNECT_TRIES as usize;
    assert_eq!(launch_count(&count), tries);
    // `remote terminal` again: a fresh start in its place, not the dead sub-tab.
    pane.open_command("dev (remote)", "sh", &args, true, Duration::from_millis(10))
        .unwrap();
    tick_until(&mut pane, "never started again", |_| {
        launch_count(&count) > tries
    });
    assert_eq!(
        pane.session_names()
            .iter()
            .filter(|n| *n == "dev (remote)")
            .count(),
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_session_that_ends_by_itself_is_not_started_again() {
    let dir = std::env::temp_dir().join(format!("robotou-relaunch-end-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let count = dir.join("starts");
    let _ = std::fs::remove_file(&count);
    let mut pane = TerminalPane::new(dir.clone());
    let script = format!("echo start >> '{}'; exit 0", count.display());
    pane.open_command(
        "dev (remote)",
        "sh",
        &["-c".into(), script],
        true,
        Duration::from_millis(50),
    )
    .unwrap();
    let gone = |p: &mut TerminalPane| p.session_names().iter().all(|n| n != "dev (remote)");
    tick_until(&mut pane, "never ended", gone);
    std::thread::sleep(Duration::from_millis(300));
    pane.tick();
    assert_eq!(launch_count(&count), 1);
    assert!(gone(&mut pane), "its sub-tab went with it");
    let _ = std::fs::remove_dir_all(&dir);
}

fn with_mods(mut ev: MouseEvent, mods: KeyModifiers) -> MouseEvent {
    ev.modifiers = mods;
    ev
}

/// Presses at `from`, drags to `to` and releases there, in pane cells (row 0 is the strip).
fn drag(pane: &mut TerminalPane, from: (u16, u16), to: (u16, u16), mods: KeyModifiers) {
    let mut ctx = Ctx::new();
    for (kind, (column, row)) in [
        (MouseEventKind::Down(MouseButton::Left), from),
        (MouseEventKind::Drag(MouseButton::Left), to),
        (MouseEventKind::Up(MouseButton::Left), to),
    ] {
        pane.handle_mouse(with_mods(mouse(kind, column, row), mods), &mut ctx);
    }
}

#[test]
fn a_program_that_copies_with_osc_52_puts_the_text_on_the_clipboard() {
    // Claude Code, vim and tmux take the mouse, select themselves and copy with OSC 52.
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.sessions[0]
        .write(b"\x1b]52;c;aMOpbGxvIHdvcmxk\x07")
        .unwrap();
    pane.tick();
    assert_eq!(pane.clipboard.get().as_deref(), Some("h\u{e9}llo world"));

    // The last copy wins, from a background sub-tab too, ended by ST as well as BEL.
    pane.sessions[1]
        .write(b"\x1b]52;c;b25l\x1b\\\x1b]52;;dHdv\x07")
        .unwrap();
    pane.tick();
    assert_eq!(pane.clipboard.get().as_deref(), Some("two"));

    // A query, bad base64 or text that is not UTF-8 changes nothing.
    pane.sessions[0]
        .write(b"\x1b]52;c;?\x07\x1b]52;c;!!!\x07\x1b]52;c;/w==\x07")
        .unwrap();
    pane.tick();
    assert_eq!(pane.clipboard.get().as_deref(), Some("two"));
}

#[test]
fn dragging_over_text_selects_it_and_the_release_copies_it() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command("term.paste", &["hello world".into()], &mut ctx);
    let before = pane.pending_writes();
    drag(&mut pane, (6, 1), (10, 1), KeyModifiers::NONE);
    assert_eq!(pane.clipboard.get().as_deref(), Some("world"));
    assert_eq!(pane.pending_writes(), before, "the shell is not told");
    assert!(
        pane.selection.is_some_and(|s| s.contains(0, 8)),
        "still shown"
    );

    // A click without a drag clears the selection and copies nothing.
    drag(&mut pane, (2, 1), (2, 1), KeyModifiers::NONE);
    assert_eq!(pane.selection, None);
    assert_eq!(pane.clipboard.get().as_deref(), Some("world"));

    // Typing clears it too.
    drag(&mut pane, (0, 1), (4, 1), KeyModifiers::NONE);
    assert_eq!(pane.clipboard.get().as_deref(), Some("hello"));
    pane.handle_key(key(KeyCode::Char('x'), KeyModifiers::NONE), &mut ctx);
    assert_eq!(pane.selection, None);
}

#[test]
fn a_double_click_copies_the_word() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command("term.paste", &["cargo test --workspace".into()], &mut ctx);
    ctx.set_double_click(true);
    pane.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 14, 1),
        &mut ctx,
    );
    assert_eq!(pane.clipboard.get().as_deref(), Some("--workspace"));
}

#[test]
fn with_a_program_using_the_mouse_shift_selects_and_a_plain_drag_goes_to_it() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command(
        "term.paste",
        &["\x1b[?1002h\x1b[?1006hhello".into()],
        &mut ctx,
    );
    drag(&mut pane, (0, 1), (4, 1), KeyModifiers::NONE);
    assert_eq!(pane.clipboard.get(), None);
    let sent = pane.pending_writes();
    assert!(
        sent.ends_with(b"\x1b[<0;1;1M\x1b[<32;5;1M\x1b[<0;5;1m"),
        "press, drag and release go to the program: {sent:?}"
    );
    drag(&mut pane, (0, 1), (4, 1), KeyModifiers::SHIFT);
    assert_eq!(pane.clipboard.get().as_deref(), Some("hello"));
    assert_eq!(pane.pending_writes(), sent, "nothing more for the program");
}

#[test]
fn ctrl_shift_c_and_v_copy_and_paste_and_never_reach_the_program() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command("term.paste", &["echo one".into()], &mut ctx);
    let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
    let before = pane.pending_writes();
    assert_eq!(
        pane.handle_key(key(KeyCode::Char('C'), ctrl_shift), &mut ctx),
        Handled::Yes
    );
    assert_eq!(
        pane.pending_writes(),
        before,
        "no selection: nothing, not Ctrl+C"
    );

    drag(&mut pane, (5, 1), (7, 1), KeyModifiers::NONE);
    pane.clipboard.set("other");
    pane.handle_key(key(KeyCode::Char('C'), ctrl_shift), &mut ctx);
    assert_eq!(pane.clipboard.get().as_deref(), Some("one"));

    pane.handle_key(key(KeyCode::Char('V'), ctrl_shift), &mut ctx);
    assert!(pane.pending_writes().ends_with(b"echo oneone"));
    // The menu's entries do the same.
    pane.run_command("term.paste_clipboard", &[], &mut ctx);
    assert!(pane.pending_writes().ends_with(b"echo oneoneone"));
}

/// The pane is its programs' terminal: a cursor position query gets the cursor's place.
#[cfg(unix)]
#[test]
fn the_pane_answers_where_its_cursor_is() {
    let dir = std::env::temp_dir();
    let script = "stty -icanon -echo min 6; printf 'abc\\033[6n'; r=$(head -c 6 | tr -d '\\033'); echo; echo \"got$r\"";
    let session = TermSession::spawn_argv(
        "dsr",
        &dir,
        (24, 80),
        "/bin/sh",
        &["-c".to_string(), format!("{script}; sleep 5")],
    )
    .expect("/bin/sh must start on unix");
    let got = || session.screen_with(|s| s.contents());
    assert!(wait_for(|| got().contains("got[1;4R")), "{:?}", got());
}

#[test]
fn ctrl_click_on_a_file_place_opens_it_and_a_triple_click_selects_the_row() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command(
        "term.paste",
        &["error at src/main.rs:12:5 see https://x.org/a".into()],
        &mut ctx,
    );
    let mut ctx = Ctx::new();
    let click = with_mods(
        mouse(MouseEventKind::Down(MouseButton::Left), 12, 1),
        KeyModifiers::CONTROL,
    );
    assert_eq!(pane.handle_mouse(click, &mut ctx), Handled::Yes);
    let opened: Vec<_> = ctx
        .take_requests()
        .into_iter()
        .filter_map(|r| match r {
            robotou_core::Request::OpenAt { path, line, col } => Some((path, line, col)),
            _ => None,
        })
        .collect();
    assert_eq!(opened.len(), 1, "{opened:?}");
    let (path, line, col) = &opened[0];
    assert!(
        path.is_absolute() && path.ends_with("src/main.rs"),
        "{path:?}"
    );
    assert_eq!(
        (*line, *col),
        (11, 4),
        "1-based in the output, 0-based asked"
    );

    // Tooltips say what Ctrl+click does.
    assert_eq!(
        pane.tooltip(12, 1).unwrap(),
        ["src/main.rs:12", "Ctrl+click opens it in the editor"]
    );
    assert_eq!(pane.tooltip(38, 1).unwrap()[0], "https://x.org/a");
    assert_eq!(pane.tooltip(2, 1), None, "a plain word");

    // A triple click selects the row and copies it.
    let mut ctx = Ctx::new();
    ctx.set_triple_click(true);
    pane.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 3, 1),
        &mut ctx,
    );
    assert_eq!(
        pane.clipboard.get().as_deref(),
        Some("error at src/main.rs:12:5 see https://x.org/a")
    );

    // Clear empties the screen and asks the shell to draw its prompt again.
    let before = pane.pending_writes();
    pane.run_command("term.clear", &[], &mut ctx);
    assert!(!screen_text(&mut pane, 60, 4, false).contains("error at"));
    assert_eq!(&pane.pending_writes()[before.len()..], b"\x0c");
}

fn protocol_client(
    handler: impl FnOnce(std::io::PipeReader, std::io::PipeWriter) + Send + 'static,
) -> (robotou_server::Client, std::thread::JoinHandle<()>) {
    use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Welcome, VERSION};

    let (mut server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, mut server_out) = std::io::pipe().unwrap();
    let thread = std::thread::spawn(move || {
        assert_eq!(
            read_frame(&mut server_in).unwrap().unwrap().kind,
            Kind::Hello
        );
        write_frame(
            &mut server_out,
            &Frame::json(
                Kind::Welcome,
                &Welcome {
                    commit: None,
                    version: VERSION,
                    server: String::new(),
                    error: None,
                    info: None,
                    can: Vec::new(),
                },
            ),
        )
        .unwrap();
        handler(server_in, server_out);
    });
    let client = robotou_server::Client::over(client_in, client_out).unwrap();
    (client, thread)
}

struct BlockingResizeWriter {
    inner: std::io::PipeWriter,
    blocked: Option<std::sync::mpsc::Sender<()>>,
    release: std::sync::mpsc::Receiver<()>,
}

impl std::io::Write for BlockingResizeWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        std::io::Write::write_all(&mut self.inner, bytes)?;
        let resize = b"\"op\":\"resize\"";
        if bytes.windows(resize.len()).any(|window| window == resize) {
            if let Some(blocked) = self.blocked.take() {
                blocked.send(()).unwrap();
                let _ = self.release.recv();
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::Write::flush(&mut self.inner)
    }
}

fn next_request(input: &mut std::io::PipeReader) -> robotou_server::proto::Request {
    use robotou_server::proto::{read_frame, Kind};
    let frame = read_frame(input).unwrap().unwrap();
    assert_eq!(frame.kind, Kind::Request);
    frame.parse().unwrap()
}

fn open_attachment(output: &mut std::io::PipeWriter, request: u64, channel: u32, created: bool) {
    open_attachment_with_snapshot(output, request, channel, created, None);
}

fn open_attachment_with_snapshot(
    output: &mut std::io::PipeWriter,
    request: u64,
    channel: u32,
    created: bool,
    snapshot_bytes: Option<u64>,
) {
    use robotou_server::proto::{write_frame, Frame, Kind, Opened, Reply};
    write_frame(
        output,
        &Frame::json(
            Kind::Reply,
            &Reply::ok(
                request,
                Opened {
                    channel,
                    attachment: None,
                    foreign_sequence: 0,
                    foreign_count: 0,
                    created,
                    snapshot_bytes,
                    integration: None,
                },
            ),
        ),
    )
    .unwrap();
}

fn close_attachment(output: &mut std::io::PipeWriter, channel: u32, code: u32) {
    use robotou_server::proto::{write_frame, Closed, Frame};
    write_frame(
        output,
        &Frame::close(
            channel,
            &Closed {
                code: Some(code),
                ..Closed::default()
            },
        ),
    )
    .unwrap();
}

fn host_session(client: robotou_server::Client) -> TermSession {
    let dialer: crate::session::HostDialer = std::sync::Arc::new(move || Ok(client.clone()));
    TermSession::spawn_argv_with_host(
        "dev (remote)",
        std::path::Path::new("."),
        (24, 80),
        crate::session::HOST_PROGRAM,
        &["host-test".into(), ".".into()],
        Some(&dialer),
    )
    .unwrap()
}

fn assert_quick(what: &str, action: impl FnOnce()) {
    let started = Instant::now();
    action();
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "{what} waited {:?}",
        started.elapsed()
    );
}

fn wait_for_host(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(3), "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn resizing_a_waiting_host_session_marks_it_dirty() {
    let dialer: crate::session::HostDialer = std::sync::Arc::new(|| {
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "host unavailable",
        ))
    });
    let mut session = TermSession::spawn_argv_with_host(
        "dev (remote)",
        std::path::Path::new("."),
        (24, 80),
        crate::session::HOST_PROGRAM,
        &["host-test".into(), ".".into()],
        Some(&dialer),
    )
    .unwrap();
    while session.take_dirty() {}

    session.resize((25, 81));

    assert!(session.take_dirty());
}

#[test]
fn host_work_does_not_wait_for_an_attachment() {
    use robotou_server::proto::{write_frame, Frame, Kind, Op, Reply};
    let (asked, request) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (killed, saw_kill) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let attach = next_request(&mut input);
        assert!(matches!(attach.op, Op::Attach { .. }));
        asked.send(()).unwrap();
        held.recv().unwrap();
        open_attachment(&mut output, attach.id, 7, true);
        let kill = next_request(&mut input);
        assert!(matches!(kill.op, Op::Kill { .. }));
        write_frame(
            &mut output,
            &Frame::json(Kind::Reply, &Reply::ok(kill.id, ())),
        )
        .unwrap();
        killed.send(()).unwrap();
    });

    let started = Instant::now();
    let mut session = host_session(client);
    assert!(started.elapsed() < Duration::from_millis(100));
    request.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_quick("write", || session.write(b"before attach").unwrap());
    assert_quick("resize", || session.resize((40, 120)));
    assert_quick("close", || session.kill());
    release.send(()).unwrap();
    saw_kill.recv_timeout(Duration::from_secs(2)).unwrap();
    server.join().unwrap();
}

#[test]
fn ending_during_an_attachment_waits_only_to_its_deadline_and_kills_the_late_session() {
    use robotou_server::proto::{write_frame, Frame, Kind, Op, Reply};
    let (asked, request) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (killed, saw_kill) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let attach = next_request(&mut input);
        assert!(matches!(attach.op, Op::Attach { .. }));
        asked.send(()).unwrap();
        held.recv().unwrap();
        open_attachment(&mut output, attach.id, 8, true);
        let kill = next_request(&mut input);
        assert!(matches!(kill.op, Op::Kill { .. }));
        write_frame(
            &mut output,
            &Frame::json(Kind::Reply, &Reply::ok(kill.id, ())),
        )
        .unwrap();
        killed.send(()).unwrap();
    });
    let session = host_session(client);
    request.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_quick("end", || {
        session.end_host(Instant::now() + Duration::from_secs(1));
    });
    let started = Instant::now();
    session.wait_host_closed(started + Duration::from_millis(30));
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "the shared deadline was exceeded: {:?}",
        started.elapsed()
    );
    assert!(saw_kill.try_recv().is_err(), "the held attachment answered");
    release.send(()).unwrap();
    saw_kill.recv_timeout(Duration::from_secs(2)).unwrap();
    session.wait_host_closed(Instant::now() + Duration::from_secs(2));
    server.join().unwrap();
}

#[test]
fn detaching_during_an_attachment_preserves_the_late_session() {
    use robotou_server::proto::{read_frame, Kind, Op};
    let (asked, request) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (closed, saw_close) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let attach = next_request(&mut input);
        assert!(matches!(attach.op, Op::Attach { .. }));
        asked.send(()).unwrap();
        held.recv().unwrap();
        open_attachment(&mut output, attach.id, 8, true);
        let frame = read_frame(&mut input).unwrap().unwrap();
        closed.send(frame.kind).unwrap();
    });
    let session = host_session(client);
    request.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_quick("detach", || {
        session.detach_host_for_exit(Instant::now() + Duration::from_secs(1));
    });
    release.send(()).unwrap();
    assert_eq!(
        saw_close.recv_timeout(Duration::from_secs(2)).unwrap(),
        Kind::Close
    );
    session.wait_host_closed(Instant::now() + Duration::from_secs(2));
    server.join().unwrap();
}

#[test]
fn queued_input_precedes_ending_a_shown_host_terminal() {
    use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Op, Reply};
    let (opened, attached) = std::sync::mpsc::channel();
    let (received, order) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let attach = next_request(&mut input);
        assert!(matches!(attach.op, Op::Attach { .. }));
        open_attachment(&mut output, attach.id, 8, true);
        opened.send(()).unwrap();
        let data = read_frame(&mut input).unwrap().unwrap();
        assert_eq!(data.kind, Kind::Data);
        let (_, bytes) = data.channel().unwrap();
        write_frame(
            &mut output,
            &Frame::credit(8, u32::try_from(bytes.len()).unwrap()),
        )
        .unwrap();
        let kill = next_request(&mut input);
        assert!(matches!(kill.op, Op::Kill { .. }));
        write_frame(
            &mut output,
            &Frame::json(Kind::Reply, &Reply::ok(kill.id, ())),
        )
        .unwrap();
        received.send(bytes.to_vec()).unwrap();
    });
    let mut session = host_session(client);
    attached.recv_timeout(Duration::from_secs(2)).unwrap();
    let started = Instant::now();
    while !session.host_is_shown() {
        assert!(started.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(1));
    }
    session.write(b"before quit").unwrap();
    session.end_host(Instant::now() + Duration::from_secs(1));
    assert_eq!(
        order.recv_timeout(Duration::from_secs(2)).unwrap(),
        b"before quit"
    );
    session.wait_host_closed(Instant::now() + Duration::from_secs(2));
    server.join().unwrap();
}

#[test]
fn ending_stops_waiting_for_credit_in_time_to_try_the_kill() {
    use std::sync::{Arc, Mutex};

    use robotou_server::proto::{
        read_frame, write_frame, Closed, Frame, Kind, Op, Opened, Reply, Request, Welcome, VERSION,
        WINDOW,
    };
    let (mut server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, server_out) = std::io::pipe().unwrap();
    let output = Arc::new(Mutex::new(server_out));
    let (full, window_full) = std::sync::mpsc::channel();
    let (killed, kill_seen) = std::sync::mpsc::channel();
    let server_output = Arc::clone(&output);
    let server = std::thread::spawn(move || {
        assert_eq!(
            read_frame(&mut server_in).unwrap().unwrap().kind,
            Kind::Hello
        );
        write_frame(
            &mut *server_output.lock().unwrap(),
            &Frame::json(
                Kind::Welcome,
                &Welcome {
                    commit: None,
                    version: VERSION,
                    server: String::new(),
                    error: None,
                    info: None,
                    can: Vec::new(),
                },
            ),
        )
        .unwrap();
        let attach = next_request(&mut server_in);
        write_frame(
            &mut *server_output.lock().unwrap(),
            &Frame::json(
                Kind::Reply,
                &Reply::ok(
                    attach.id,
                    Opened {
                        channel: 10,
                        attachment: None,
                        foreign_sequence: 0,
                        foreign_count: 0,
                        created: true,
                        snapshot_bytes: None,
                        integration: None,
                    },
                ),
            ),
        )
        .unwrap();
        let mut received = 0;
        while let Some(frame) = read_frame(&mut server_in).unwrap() {
            match frame.kind {
                Kind::Data => {
                    received += frame.channel().unwrap().1.len();
                    if received == WINDOW as usize {
                        full.send(()).unwrap();
                    }
                }
                Kind::Request => {
                    let request: Request = frame.parse().unwrap();
                    if matches!(request.op, Op::Kill { .. }) {
                        write_frame(
                            &mut *server_output.lock().unwrap(),
                            &Frame::json(Kind::Reply, &Reply::ok(request.id, ())),
                        )
                        .unwrap();
                        write_frame(
                            &mut *server_output.lock().unwrap(),
                            &Frame::close(
                                10,
                                &Closed {
                                    code: Some(0),
                                    ..Closed::default()
                                },
                            ),
                        )
                        .unwrap();
                        killed.send(()).unwrap();
                        break;
                    }
                }
                _ => {}
            }
        }
    });
    let (cancel_rescue, rescue_cancelled) = std::sync::mpsc::channel();
    let rescue_output = Arc::clone(&output);
    let rescue = std::thread::spawn(move || {
        if rescue_cancelled
            .recv_timeout(Duration::from_millis(300))
            .is_err()
        {
            let _ = write_frame(
                &mut *rescue_output.lock().unwrap(),
                &Frame::credit(10, WINDOW as u32),
            );
        }
    });
    let client = robotou_server::Client::over(client_in, client_out).unwrap();
    let mut session = host_session(client);
    wait_for_host("attachment", || session.host_is_shown());
    session.write(&vec![b'x'; WINDOW as usize + 1]).unwrap();
    window_full.recv_timeout(Duration::from_secs(2)).unwrap();
    let started = Instant::now();
    session.end_host(started + Duration::from_millis(100));
    kill_seen.recv_timeout(Duration::from_secs(2)).unwrap();
    let elapsed = started.elapsed();
    let _ = cancel_rescue.send(());
    rescue.join().unwrap();
    server.join().unwrap();
    assert!(
        elapsed < Duration::from_millis(200),
        "stuck input delayed the kill for {elapsed:?}"
    );
}

#[test]
fn host_work_does_not_wait_for_flow_credit_or_the_writer() {
    use robotou_server::proto::Op;
    let (opened, attached) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let request = next_request(&mut input);
        assert!(matches!(request.op, Op::Attach { .. }));
        open_attachment(&mut output, request.id, 9, true);
        opened.send(()).unwrap();
        held.recv().unwrap();
    });
    let mut session = host_session(client);
    attached.recv_timeout(Duration::from_secs(2)).unwrap();
    let started = Instant::now();
    while !session.host_is_shown() {
        assert!(started.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(1));
    }
    let paste = vec![b'x'; robotou_server::proto::WINDOW as usize + 1];
    assert_quick("write past the flow window", || {
        session.write(&paste).unwrap()
    });
    assert_quick("resize behind a blocked write", || {
        session.resize((50, 130))
    });
    assert_quick("close behind a blocked write", || session.kill());
    release.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn a_blocked_host_resize_updates_geometry_before_repaint_without_holding_ui_locks() {
    use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Op, Welcome, VERSION};

    let (mut server_in, client_out) = std::io::pipe().unwrap();
    let (client_in, mut server_out) = std::io::pipe().unwrap();
    let (blocked, resize_blocked) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let writer = BlockingResizeWriter {
        inner: client_out,
        blocked: Some(blocked),
        release: held,
    };
    let (snapshot_done, snapshot_completed) = std::sync::mpsc::channel();
    let (painted, repaint_sent) = std::sync::mpsc::channel();
    let (finish, keep_open) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        assert_eq!(
            read_frame(&mut server_in).unwrap().unwrap().kind,
            Kind::Hello
        );
        write_frame(
            &mut server_out,
            &Frame::json(
                Kind::Welcome,
                &Welcome {
                    commit: None,
                    version: VERSION,
                    server: String::new(),
                    error: None,
                    info: None,
                    can: Vec::new(),
                },
            ),
        )
        .unwrap();
        let attach = next_request(&mut server_in);
        open_attachment_with_snapshot(&mut server_out, attach.id, 10, true, Some(4));
        write_frame(&mut server_out, &Frame::data(10, b"\x1b[6n")).unwrap();
        loop {
            let frame = read_frame(&mut server_in).unwrap().unwrap();
            if frame.kind == Kind::Data {
                assert_eq!(frame.channel().unwrap(), (10, &b"\x1b[1;1R"[..]));
                break;
            }
        }
        snapshot_done.send(()).unwrap();
        let resize = next_request(&mut server_in);
        assert!(matches!(
            resize.op,
            Op::Resize {
                rows: 4,
                cols: 92,
                ..
            }
        ));
        let mut repaint = vec![b'a'; 92];
        repaint.push(b'B');
        write_frame(&mut server_out, &Frame::data(10, &repaint)).unwrap();
        painted.send(()).unwrap();
        keep_open.recv().unwrap();
        close_attachment(&mut server_out, 10, 0);
    });
    let client = robotou_server::Client::over(client_in, writer).unwrap();
    let mut session = host_session(client);
    wait_for_host("snapshot attachment", || session.host_is_shown());
    snapshot_completed
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    while session.take_dirty() {}

    session.resize((4, 92));
    resize_blocked.recv_timeout(Duration::from_secs(2)).unwrap();
    repaint_sent.recv_timeout(Duration::from_secs(2)).unwrap();
    session.screen_with(|screen| {
        let (rows, cols) = screen.size();
        assert_eq!((rows.get(), cols.get()), (4, 92));
    });
    assert!(
        session.take_dirty(),
        "the parser resize itself is visible work"
    );
    assert_quick("screen access during a blocked transport write", || {
        session.screen_with(|screen| screen.size());
    });
    assert_quick(
        "sync timeout check during a blocked transport write",
        || {
            session.flush_stale_sync(Instant::now() + Duration::from_secs(1));
        },
    );

    release.send(()).unwrap();
    wait_for_host("post-resize repaint", || {
        session_text(&session).contains('B')
    });
    session.screen_with(|screen| {
        assert_eq!(screen.cell(1, 0).unwrap().contents(), "B");
    });
    finish.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn input_before_the_first_attachment_survives_a_failed_try_once_and_in_order() {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Op};
    let (first, first_server) = protocol_client(move |mut input, _| {
        let request = next_request(&mut input);
        assert!(matches!(request.op, Op::Attach { .. }));
    });
    let expected = b"first-second".to_vec();
    let expected_on_server = expected.clone();
    let (received, input_received) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (second, second_server) = protocol_client(move |mut input, mut output| {
        let request = next_request(&mut input);
        assert!(matches!(request.op, Op::Attach { .. }));
        open_attachment(&mut output, request.id, 11, true);
        let mut bytes = Vec::new();
        while bytes.len() < expected_on_server.len() {
            let frame = read_frame(&mut input).unwrap().unwrap();
            assert_eq!(frame.kind, Kind::Data);
            let (channel, part) = frame.channel().unwrap();
            assert_eq!(channel, 11);
            bytes.extend_from_slice(part);
            write_frame(
                &mut output,
                &Frame::credit(11, u32::try_from(part.len()).unwrap()),
            )
            .unwrap();
        }
        received.send(bytes).unwrap();
        held.recv().unwrap();
        close_attachment(&mut output, 11, 0);
    });
    let clients = Arc::new(Mutex::new(VecDeque::from([first, second])));
    let dial = Arc::clone(&clients);
    let mut pane = TerminalPane::new(std::path::PathBuf::from("."));
    pane.started = true;
    pane.set_host_dialer(Arc::new(move || {
        Ok(dial
            .lock()
            .unwrap()
            .pop_front()
            .expect("one client per try"))
    }));
    pane.open_command(
        "dev (remote)",
        crate::session::HOST_PROGRAM,
        &["host-test".into(), ".".into()],
        true,
        Duration::from_millis(1),
    )
    .unwrap();
    pane.sessions[0].write(b"first-").unwrap();
    pane.sessions[0].write(b"second").unwrap();
    let started = Instant::now();
    let got = loop {
        pane.tick();
        if let Ok(bytes) = input_received.try_recv() {
            break bytes;
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(got, expected);
    assert_eq!(pane.sessions[0].relaunch.as_ref().unwrap().launches, 1);
    release.send(()).unwrap();
    first_server.join().unwrap();
    second_server.join().unwrap();
}

#[test]
fn input_while_a_lost_terminal_waits_is_not_sent_after_reconnect() {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use robotou_server::proto::{read_frame, Kind, Op};
    let (first_open, first_opened) = std::sync::mpsc::channel();
    let (lose, lost) = std::sync::mpsc::channel();
    let (first, first_server) = protocol_client(move |mut input, mut output| {
        let request = next_request(&mut input);
        assert!(matches!(request.op, Op::Attach { .. }));
        open_attachment(&mut output, request.id, 13, true);
        first_open.send(()).unwrap();
        lost.recv().unwrap();
    });
    let (second_open, second_opened) = std::sync::mpsc::channel();
    let (first_frame, next_frame) = std::sync::mpsc::channel();
    let (second, second_server) = protocol_client(move |mut input, mut output| {
        let request = next_request(&mut input);
        assert!(matches!(request.op, Op::Attach { .. }));
        open_attachment(&mut output, request.id, 15, true);
        second_open.send(()).unwrap();
        let frame = read_frame(&mut input).unwrap().unwrap();
        first_frame.send(frame.kind).unwrap();
    });
    let clients = Arc::new(Mutex::new(VecDeque::from([first, second])));
    let dial = Arc::clone(&clients);
    let mut pane = TerminalPane::new(std::path::PathBuf::from("."));
    pane.started = true;
    pane.set_host_dialer(Arc::new(move || {
        Ok(dial
            .lock()
            .unwrap()
            .pop_front()
            .expect("one client per try"))
    }));
    pane.open_command(
        "dev (remote)",
        crate::session::HOST_PROGRAM,
        &["host-test".into(), ".".into()],
        true,
        Duration::from_millis(20),
    )
    .unwrap();
    first_opened.recv_timeout(Duration::from_secs(2)).unwrap();
    let started = Instant::now();
    while !pane.sessions[0].host_is_shown() {
        pane.tick();
        assert!(started.elapsed() < Duration::from_secs(2));
    }
    lose.send(()).unwrap();
    let started = Instant::now();
    loop {
        pane.tick();
        if matches!(
            pane.sessions[0].relaunch.as_ref().unwrap().state,
            crate::relaunch::RelaunchState::Waiting(_)
        ) {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(1));
    }
    pane.sessions[0].write(b"must-not-run").unwrap();
    let started = Instant::now();
    loop {
        pane.tick();
        if second_opened.try_recv().is_ok() {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(1));
    }
    let started = Instant::now();
    while !pane.sessions[0].host_is_shown() {
        pane.tick();
        assert!(started.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(1));
    }
    pane.close_named("dev (remote)");
    assert_eq!(
        next_frame.recv_timeout(Duration::from_secs(2)).unwrap(),
        Kind::Close,
        "no old input preceded the detach"
    );
    first_server.join().unwrap();
    second_server.join().unwrap();
}

#[test]
fn host_terminal_query_answers_go_through_its_worker() {
    use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Op};
    let (answered, answer) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let attach = next_request(&mut input);
        assert!(matches!(attach.op, Op::Attach { .. }));
        open_attachment(&mut output, attach.id, 16, true);
        write_frame(&mut output, &Frame::data(16, b"ab\x1b[6n")).unwrap();
        loop {
            let frame = read_frame(&mut input).unwrap().unwrap();
            if frame.kind != Kind::Data {
                continue;
            }
            let (channel, bytes) = frame.channel().unwrap();
            assert_eq!(channel, 16);
            answered.send(bytes.to_vec()).unwrap();
            break;
        }
        close_attachment(&mut output, 16, 0);
    });
    let _session = host_session(client);
    assert_eq!(
        answer.recv_timeout(Duration::from_secs(2)).unwrap(),
        b"\x1b[1;3R"
    );
    server.join().unwrap();
}

#[test]
fn synchronized_host_output_is_atomic_and_a_stale_frame_is_released() {
    use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Op};

    fn wait_for_zero_credit(input: &mut std::io::PipeReader, channel: u32) {
        loop {
            let frame = read_frame(input).unwrap().unwrap();
            if frame.kind == Kind::Credit && frame.parse_credit().unwrap() == (channel, 0) {
                return;
            }
        }
    }

    let (advance, next_step) = std::sync::mpsc::channel();
    let (checkpoint, reached) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let attach = next_request(&mut input);
        assert!(matches!(attach.op, Op::Attach { .. }));
        let baseline = b"\x1b[2J\x1b[Hstable screen\x1b[6n";
        open_attachment_with_snapshot(
            &mut output,
            attach.id,
            117,
            true,
            Some(baseline.len() as u64),
        );
        write_frame(&mut output, &Frame::data(117, baseline)).unwrap();
        loop {
            let frame = read_frame(&mut input).unwrap().unwrap();
            if frame.kind == Kind::Data {
                assert_eq!(frame.channel().unwrap(), (117, &b"\x1b[1;14R"[..]));
                break;
            }
        }
        checkpoint.send("baseline").unwrap();

        next_step.recv().unwrap();
        write_frame(
            &mut output,
            &Frame::data(117, "\x1b[?2026h\x1b[2J\x1b[H┌──".as_bytes()),
        )
        .unwrap();
        write_frame(&mut output, &Frame::data(117, b"")).unwrap();
        wait_for_zero_credit(&mut input, 117);
        checkpoint.send("partial").unwrap();

        next_step.recv().unwrap();
        write_frame(
            &mut output,
            &Frame::data(117, "──┐\r\n│ok│\r\n└──┘".as_bytes()),
        )
        .unwrap();
        write_frame(&mut output, &Frame::data(117, b"")).unwrap();
        wait_for_zero_credit(&mut input, 117);
        checkpoint.send("body").unwrap();

        next_step.recv().unwrap();
        write_frame(&mut output, &Frame::data(117, b"\x1b[?2026l")).unwrap();
        write_frame(&mut output, &Frame::data(117, b"")).unwrap();
        wait_for_zero_credit(&mut input, 117);
        checkpoint.send("complete").unwrap();

        next_step.recv().unwrap();
        write_frame(
            &mut output,
            &Frame::data(117, b"\x1b[?2026h\x1b[2J\x1b[Htimeout frame"),
        )
        .unwrap();
        write_frame(&mut output, &Frame::data(117, b"")).unwrap();
        wait_for_zero_credit(&mut input, 117);
        checkpoint.send("stale").unwrap();

        next_step.recv().unwrap();
        close_attachment(&mut output, 117, 0);
    });
    let session = host_session(client);

    assert_eq!(
        reached.recv_timeout(Duration::from_secs(2)).unwrap(),
        "baseline"
    );
    assert!(session_text(&session).contains("stable screen"));

    advance.send(()).unwrap();
    assert_eq!(
        reached.recv_timeout(Duration::from_secs(2)).unwrap(),
        "partial"
    );
    assert!(session_text(&session).contains("stable screen"));
    assert!(!session_text(&session).contains('┌'));

    advance.send(()).unwrap();
    assert_eq!(
        reached.recv_timeout(Duration::from_secs(2)).unwrap(),
        "body"
    );
    assert!(session_text(&session).contains("stable screen"));
    assert!(!session_text(&session).contains("│ok│"));

    advance.send(()).unwrap();
    assert_eq!(
        reached.recv_timeout(Duration::from_secs(2)).unwrap(),
        "complete"
    );
    let text = session_text(&session);
    assert!(text.contains("┌────┐") && text.contains("│ok│"), "{text:?}");
    assert!(!text.contains("stable screen"), "{text:?}");

    advance.send(()).unwrap();
    assert_eq!(
        reached.recv_timeout(Duration::from_secs(2)).unwrap(),
        "stale"
    );
    assert!(!session_text(&session).contains("timeout frame"));
    assert!(session.flush_stale_sync(Instant::now() + Duration::from_secs(1)));
    assert!(session_text(&session).contains("timeout frame"));

    advance.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn a_two_mibibyte_paste_arrives_complete_and_in_order() {
    use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Op};
    let input: Vec<u8> = (0..2 * 1024 * 1024).map(|n| (n % 251) as u8).collect();
    let expected = input.clone();
    let (received, got) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut from_client, mut to_client| {
        let request = next_request(&mut from_client);
        assert!(matches!(request.op, Op::Attach { .. }));
        open_attachment(&mut to_client, request.id, 17, true);
        let mut bytes = Vec::with_capacity(expected.len());
        while bytes.len() < expected.len() {
            let frame = read_frame(&mut from_client).unwrap().unwrap();
            assert_eq!(frame.kind, Kind::Data);
            let (channel, part) = frame.channel().unwrap();
            assert_eq!(channel, 17);
            bytes.extend_from_slice(part);
            std::thread::sleep(Duration::from_millis(1));
            write_frame(
                &mut to_client,
                &Frame::credit(17, u32::try_from(part.len()).unwrap()),
            )
            .unwrap();
        }
        received.send(bytes).unwrap();
        held.recv().unwrap();
        close_attachment(&mut to_client, 17, 0);
    });
    let mut session = host_session(client);
    assert_quick("large paste", || session.write(&input).unwrap());
    assert_eq!(got.recv_timeout(Duration::from_secs(10)).unwrap(), input);
    release.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn the_host_input_limit_refuses_a_whole_write_and_reports_it() {
    use robotou_server::proto::Op;
    let (asked, request) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, _| {
        let request = next_request(&mut input);
        assert!(matches!(request.op, Op::Attach { .. }));
        asked.send(()).unwrap();
        held.recv().unwrap();
    });
    let dialer: crate::session::HostDialer = std::sync::Arc::new(move || Ok(client.clone()));
    let mut pane = TerminalPane::new(std::path::PathBuf::from("."));
    pane.started = true;
    pane.set_host_dialer(dialer);
    pane.open_command(
        "dev (remote)",
        crate::session::HOST_PROGRAM,
        &["host-test".into(), ".".into()],
        true,
        Duration::from_millis(1),
    )
    .unwrap();
    request.recv_timeout(Duration::from_secs(2)).unwrap();
    pane.sessions[0]
        .write(&vec![b'x'; crate::session::HOST_INPUT_LIMIT])
        .unwrap();
    let mut ctx = Ctx::new();
    pane.run_command("term.paste", &["y".into()], &mut ctx);
    assert!(ctx.take_requests().iter().any(|request| matches!(
        request,
        robotou_core::Request::Notify(message) if message.contains("4 MiB") && message.contains("nothing was sent")
    )));
    assert_quick("close a full pending queue", || {
        pane.close_named("dev (remote)")
    });
    release.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn only_the_last_waiting_host_size_is_sent() {
    use robotou_server::proto::{write_frame, Frame, Kind, Op, Reply};
    let (asked, attach_seen) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (resized, size_seen) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let attach = next_request(&mut input);
        let Op::Attach { rows, cols, .. } = attach.op else {
            panic!("not an attachment")
        };
        asked.send((rows, cols)).unwrap();
        held.recv().unwrap();
        open_attachment_with_snapshot(&mut output, attach.id, 19, true, Some(0));
        let resize = next_request(&mut input);
        let Op::Resize { rows, cols, .. } = resize.op else {
            panic!("not a resize")
        };
        resized.send((rows, cols)).unwrap();
        write_frame(
            &mut output,
            &Frame::json(Kind::Reply, &Reply::ok(resize.id, ())),
        )
        .unwrap();
        close_attachment(&mut output, 19, 0);
    });
    let mut session = host_session(client);
    assert_eq!(
        attach_seen.recv_timeout(Duration::from_secs(2)).unwrap(),
        (24, 80)
    );
    assert_quick("first resize", || session.resize((30, 90)));
    assert_quick("second resize", || session.resize((31, 91)));
    assert_quick("last resize", || session.resize((32, 92)));
    release.send(()).unwrap();
    assert_eq!(
        size_seen.recv_timeout(Duration::from_secs(2)).unwrap(),
        (32, 92)
    );
    server.join().unwrap();
}

#[test]
fn a_multiframe_host_snapshot_keeps_attach_geometry_then_splits_live_output() {
    use robotou_server::proto::{write_frame, Frame, Kind, Op, Reply, CHUNK};

    let (attached_at, attach_seen) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (resized_to, resize_seen) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let attach = next_request(&mut input);
        let Op::Attach { rows, cols, .. } = attach.op else {
            panic!("not an attachment")
        };
        attached_at.send((rows, cols)).unwrap();
        held.recv().unwrap();

        let mut snapshot = vec![0; CHUNK + 200];
        snapshot.extend_from_slice(b"\x1b[2J\x1b[H");
        snapshot.extend(std::iter::repeat_n(b'a', 80));
        snapshot.push(b'B');
        open_attachment_with_snapshot(
            &mut output,
            attach.id,
            119,
            true,
            Some(snapshot.len() as u64),
        );

        write_frame(&mut output, &Frame::data(119, &snapshot[..CHUNK])).unwrap();
        let mut last_snapshot_and_live = snapshot[CHUNK..].to_vec();
        last_snapshot_and_live.extend_from_slice(b"\x1b[10;1H");
        last_snapshot_and_live.extend(std::iter::repeat_n(b'c', 92));
        last_snapshot_and_live.push(b'D');
        write_frame(&mut output, &Frame::data(119, &last_snapshot_and_live)).unwrap();

        let resize = loop {
            let frame = robotou_server::proto::read_frame(&mut input)
                .unwrap()
                .unwrap();
            if frame.kind == Kind::Request {
                break frame.parse::<robotou_server::proto::Request>().unwrap();
            }
        };
        let Op::Resize { rows, cols, .. } = resize.op else {
            panic!("not a resize")
        };
        resized_to.send((rows, cols)).unwrap();
        write_frame(
            &mut output,
            &Frame::json(Kind::Reply, &Reply::ok(resize.id, ())),
        )
        .unwrap();
        close_attachment(&mut output, 119, 0);
    });

    let mut session = host_session(client);
    assert_eq!(
        attach_seen.recv_timeout(Duration::from_secs(2)).unwrap(),
        (24, 80)
    );
    session.resize((32, 92));
    release.send(()).unwrap();
    assert_eq!(
        resize_seen.recv_timeout(Duration::from_secs(2)).unwrap(),
        (32, 92)
    );
    wait_for_host("multi-frame snapshot delivery", || session.exited());
    let (size, b, d, contents) = session.screen_with(|screen| {
        let (rows, cols) = screen.size();
        (
            (rows.get(), cols.get()),
            screen.cell(1, 0).map(|cell| cell.contents().to_string()),
            screen.cell(10, 0).map(|cell| cell.contents().to_string()),
            screen.contents(),
        )
    });
    assert_eq!(size, (32, 92));
    assert_eq!(b.as_deref(), Some("B"), "{contents:?}");
    assert_eq!(d.as_deref(), Some("D"), "{contents:?}");
    server.join().unwrap();
}

#[test]
fn an_exact_chunk_legacy_snapshot_defers_resize_until_timeout_and_repaints_at_new_width() {
    use robotou_server::proto::{read_frame, write_frame, Frame, Kind, Op, CHUNK};

    let (snapshot_sent, snapshot_ready) = std::sync::mpsc::channel();
    let (resized, resize_seen) = std::sync::mpsc::channel();
    let (repainted, repaint_sent) = std::sync::mpsc::channel();
    let (finish, keep_open) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let attach = next_request(&mut input);
        open_attachment_with_snapshot(&mut output, attach.id, 121, true, None);
        let mut snapshot = b"\x1b[2J\x1b[H".to_vec();
        snapshot.extend(std::iter::repeat_n(b'a', 80));
        snapshot.push(b'B');
        snapshot.resize(CHUNK, 0);
        write_frame(&mut output, &Frame::data(121, &snapshot)).unwrap();
        snapshot_sent.send(()).unwrap();

        let resize = loop {
            let frame = read_frame(&mut input).unwrap().unwrap();
            if frame.kind == Kind::Request {
                break frame.parse::<robotou_server::proto::Request>().unwrap();
            }
        };
        let Op::Resize { rows, cols, .. } = resize.op else {
            panic!("not a resize")
        };
        resized.send((rows, cols)).unwrap();

        let mut repaint = b"\x1b[2J\x1b[H".to_vec();
        repaint.extend(std::iter::repeat_n(b'c', 92));
        repaint.push(b'D');
        write_frame(&mut output, &Frame::data(121, &repaint)).unwrap();
        repainted.send(()).unwrap();
        keep_open.recv().unwrap();
        close_attachment(&mut output, 121, 0);
    });

    let mut session = host_session(client);
    snapshot_ready.recv_timeout(Duration::from_secs(2)).unwrap();
    wait_for_host("exact-chunk legacy snapshot", || {
        session.screen_with(|screen| screen.cell(1, 0).is_some_and(|cell| cell.contents() == "B"))
    });
    session.resize((32, 92));
    assert!(
        resize_seen.recv_timeout(Duration::from_millis(50)).is_err(),
        "resize reached the server before the legacy snapshot completed"
    );
    assert_eq!(
        session.screen_with(|screen| screen.size().1.get()),
        80,
        "the snapshot keeps its attachment geometry until completion"
    );
    while session.take_dirty() {}

    assert!(session.flush_stale_sync(Instant::now() + Duration::from_secs(1)));
    assert_eq!(
        resize_seen.recv_timeout(Duration::from_secs(2)).unwrap(),
        (32, 92)
    );
    repaint_sent.recv_timeout(Duration::from_secs(2)).unwrap();
    wait_for_host("SIGWINCH repaint at the resized width", || {
        session.screen_with(|screen| {
            let (rows, cols) = screen.size();
            (rows.get(), cols.get()) == (32, 92)
                && screen.cell(1, 0).is_some_and(|cell| cell.contents() == "D")
        })
    });
    assert!(
        session.take_dirty(),
        "timeout completion with only a resize must mark the screen dirty"
    );

    finish.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn an_empty_host_snapshot_completes_before_any_output() {
    use robotou_server::proto::{write_frame, Frame, Kind, Op, Reply};

    let (attached_at, attach_seen) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (resized_to, resize_seen) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let attach = next_request(&mut input);
        assert!(matches!(attach.op, Op::Attach { .. }));
        attached_at.send(()).unwrap();
        held.recv().unwrap();
        open_attachment_with_snapshot(&mut output, attach.id, 120, true, Some(0));
        let resize = next_request(&mut input);
        let Op::Resize { rows, cols, .. } = resize.op else {
            panic!("not a resize")
        };
        resized_to.send((rows, cols)).unwrap();
        write_frame(
            &mut output,
            &Frame::json(Kind::Reply, &Reply::ok(resize.id, ())),
        )
        .unwrap();
        close_attachment(&mut output, 120, 0);
    });

    let mut session = host_session(client);
    attach_seen.recv_timeout(Duration::from_secs(2)).unwrap();
    session.resize((32, 92));
    release.send(()).unwrap();
    assert_eq!(
        resize_seen.recv_timeout(Duration::from_secs(2)).unwrap(),
        (32, 92)
    );
    wait_for_host("empty snapshot completion", || {
        session.screen_with(|screen| {
            let (rows, cols) = screen.size();
            (rows.get(), cols.get()) == (32, 92)
        })
    });
    server.join().unwrap();
}

#[test]
fn manually_retrying_before_any_attachment_keeps_accepted_input() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use robotou_server::proto::{read_frame, Kind};
    let (received, got) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let request = next_request(&mut input);
        open_attachment(&mut output, request.id, 101, true);
        let mut bytes = Vec::new();
        loop {
            let frame = read_frame(&mut input).unwrap().unwrap();
            if frame.kind == Kind::Data {
                bytes.extend_from_slice(frame.channel().unwrap().1);
                if bytes.ends_with(b"after-retry\r") {
                    break;
                }
            }
        }
        received.send(bytes).unwrap();
        held.recv().unwrap();
        close_attachment(&mut output, 101, 0);
    });
    let ready = Arc::new(AtomicBool::new(false));
    let dial_ready = Arc::clone(&ready);
    let mut pane = TerminalPane::new(".".into());
    pane.started = true;
    pane.set_host_dialer(Arc::new(move || {
        if dial_ready.load(Ordering::SeqCst) {
            Ok(client.clone())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
        }
    }));
    let args = ["host-test".into(), ".".into()];
    pane.open_command(
        "dev (remote)",
        crate::session::HOST_PROGRAM,
        &args,
        true,
        Duration::from_millis(1),
    )
    .unwrap();
    pane.sessions[0]
        .write(b"remote-run-before-first-success\r")
        .unwrap();
    let mut ctx = Ctx::new();
    let now = Instant::now();
    for n in 0..10 {
        pane.relaunch_due(now + Duration::from_secs(n), &mut ctx);
        if matches!(
            pane.sessions[0].relaunch.as_ref().unwrap().state,
            crate::relaunch::RelaunchState::Ended(_)
        ) {
            break;
        }
    }
    assert!(!pane.sessions[0].host_was_shown());
    ready.store(true, Ordering::SeqCst);
    pane.open_command(
        "dev (remote)",
        crate::session::HOST_PROGRAM,
        &args,
        true,
        Duration::from_millis(1),
    )
    .unwrap();
    pane.sessions[0].write(b"after-retry\r").unwrap();
    let bytes = got.recv_timeout(Duration::from_secs(3)).unwrap();
    release.send(()).unwrap();
    server.join().unwrap();
    assert_eq!(bytes, b"remote-run-before-first-success\rafter-retry\r");
}

#[test]
fn a_quick_real_exit_after_reconnecting_replaces_the_old_lost_status() {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use robotou_server::proto::{write_frame, Frame};
    let (lose, lost) = std::sync::mpsc::channel();
    let (first, first_server) = protocol_client(move |mut input, mut output| {
        let request = next_request(&mut input);
        open_attachment(&mut output, request.id, 102, true);
        lost.recv().unwrap();
    });
    let (release, held) = std::sync::mpsc::channel();
    let (second, second_server) = protocol_client(move |mut input, mut output| {
        let request = next_request(&mut input);
        open_attachment(&mut output, request.id, 103, false);
        write_frame(&mut output, &Frame::data(103, b"new attachment exited")).unwrap();
        close_attachment(&mut output, 103, 0);
        held.recv().unwrap();
    });
    let clients = Arc::new(Mutex::new(VecDeque::from([first, second])));
    let mut pane = TerminalPane::new(".".into());
    pane.started = true;
    pane.set_host_dialer(Arc::new(move || {
        Ok(clients
            .lock()
            .unwrap()
            .pop_front()
            .expect("one client per try"))
    }));
    pane.open_command(
        "dev (remote)",
        crate::session::HOST_PROGRAM,
        &["host-test".into(), ".".into()],
        true,
        Duration::from_secs(10),
    )
    .unwrap();
    wait_for_host("first attachment", || {
        pane.tick();
        pane.sessions[0].host_is_shown()
            && pane.sessions[0].relaunch.as_ref().unwrap().launches == 1
    });
    lose.send(()).unwrap();
    first_server.join().unwrap();
    wait_for_host("first connection loss", || {
        pane.tick();
        matches!(
            pane.sessions[0].relaunch.as_ref().unwrap().state,
            crate::relaunch::RelaunchState::Waiting(_)
        )
    });
    assert_eq!(pane.sessions[0].exit_status().unwrap().exit_code(), 255);
    let mut ctx = Ctx::new();
    wait_for_host("second attachment", || {
        pane.relaunch_due(Instant::now() + Duration::from_secs(60), &mut ctx);
        matches!(
            pane.sessions[0].relaunch.as_ref().unwrap().state,
            crate::relaunch::RelaunchState::Connecting
        )
    });
    wait_for_host("second shell exit", || {
        pane.sessions[0].exited()
            && session_text(&pane.sessions[0]).contains("new attachment exited")
    });
    pane.tick();
    let names = pane.session_names();
    let note = pane.sessions.first().map(session_text).unwrap_or_default();
    release.send(()).unwrap();
    second_server.join().unwrap();
    assert!(names.is_empty(), "exit 0 kept/retried the tab: {note}");
}

#[test]
fn a_detached_host_reader_finishes_without_a_server_close_answer() {
    use robotou_server::proto::{read_frame, Kind};
    let (closed, saw_close) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let request = next_request(&mut input);
        open_attachment(&mut output, request.id, 104, true);
        loop {
            let frame = read_frame(&mut input).unwrap().unwrap();
            if frame.kind == Kind::Close {
                closed.send(()).unwrap();
                break;
            }
        }
        held.recv().unwrap();
    });
    let session = host_session(client);
    wait_for_host("attachment", || session.host_is_shown());
    session.detach_host_for_exit(Instant::now() + Duration::from_secs(1));
    saw_close.recv_timeout(Duration::from_secs(2)).unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        session.wait_host_closed(Instant::now() + Duration::from_secs(2));
        done.send(()).unwrap();
    });
    let finished_while_connected = finished.recv_timeout(Duration::from_millis(200)).is_ok();
    release.send(()).unwrap();
    waiter.join().unwrap();
    server.join().unwrap();
    assert!(
        finished_while_connected,
        "the detached reader waited for the whole connection to end"
    );
}

#[test]
fn opening_an_attached_host_name_does_not_wait_for_the_old_attachment() {
    use robotou_server::proto::Op;
    let (attached, second_attached) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let first = next_request(&mut input);
        assert!(matches!(first.op, Op::Attach { .. }));
        open_attachment(&mut output, first.id, 107, true);
        let second = next_request(&mut input);
        assert!(matches!(second.op, Op::Attach { .. }));
        open_attachment(&mut output, second.id, 108, false);
        attached.send(()).unwrap();
        held.recv().unwrap();
        close_attachment(&mut output, 107, 0);
        close_attachment(&mut output, 108, 0);
    });
    let first = host_session(client.clone());
    wait_for_host("first attachment", || first.host_is_shown());
    let second = host_session(client);
    second_attached
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    wait_for_host("second attachment", || second.host_is_shown());
    release.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn ending_before_a_waiting_worker_runs_still_kills_the_name() {
    use robotou_server::proto::{
        read_frame, write_frame, Frame, Kind, Op, Reply, Request, SessionInfo,
    };
    let (asked, first_asked) = std::sync::mpsc::channel();
    let (continue_first, release_first) = std::sync::mpsc::channel();
    let (killed, kill_seen) = std::sync::mpsc::channel();
    let (finish, keep_server) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let first = next_request(&mut input);
        assert!(matches!(first.op, Op::Attach { .. }));
        asked.send(()).unwrap();
        release_first.recv().unwrap();
        open_attachment(&mut output, first.id, 109, false);
        let mut saw_kill = false;
        loop {
            let frame = read_frame(&mut input).unwrap().unwrap();
            if frame.kind != Kind::Request {
                continue;
            }
            let request: Request = frame.parse().unwrap();
            match request.op {
                Op::Attach { .. } => panic!("the cancelled worker attached instead of killing"),
                Op::Kill { .. } => {
                    saw_kill = true;
                    write_frame(
                        &mut output,
                        &Frame::json(Kind::Reply, &Reply::ok(request.id, ())),
                    )
                    .unwrap();
                }
                Op::List if saw_kill => {
                    write_frame(
                        &mut output,
                        &Frame::json(
                            Kind::Reply,
                            &Reply::ok(request.id, Vec::<SessionInfo>::new()),
                        ),
                    )
                    .unwrap();
                    killed.send(()).unwrap();
                    keep_server.recv().unwrap();
                    return;
                }
                _ => {}
            }
        }
    });
    let mut first = host_session(client.clone());
    first_asked.recv_timeout(Duration::from_secs(2)).unwrap();
    let second = host_session(client);
    assert!(second.end_host(Instant::now() + Duration::from_secs(1)));
    continue_first.send(()).unwrap();
    wait_for_host("first attachment", || first.host_is_shown());
    first.kill();
    kill_seen.recv_timeout(Duration::from_secs(2)).unwrap();
    finish.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn closing_during_attachment_waits_until_the_killed_name_is_gone_before_reopening() {
    use robotou_server::proto::{
        read_frame, write_frame, Frame, Kind, Op, Reply, Request, SessionInfo,
    };
    let (asked, first_asked) = std::sync::mpsc::channel();
    let (continue_first, second_exists) = std::sync::mpsc::channel();
    let (attached, second_attached) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let (client, server) = protocol_client(move |mut input, mut output| {
        let first = next_request(&mut input);
        assert!(matches!(first.op, Op::Attach { .. }));
        asked.send(()).unwrap();
        second_exists.recv().unwrap();
        open_attachment(&mut output, first.id, 105, true);
        let mut killed = false;
        let mut listed_running = false;
        let mut listed_gone = false;
        let second = loop {
            let frame = read_frame(&mut input).unwrap().unwrap();
            if frame.kind != Kind::Request {
                continue;
            }
            let request: Request = frame.parse().unwrap();
            match request.op {
                Op::Kill { .. } => {
                    assert!(!killed);
                    killed = true;
                    write_frame(
                        &mut output,
                        &Frame::json(Kind::Reply, &Reply::ok(request.id, ())),
                    )
                    .unwrap();
                }
                Op::List if killed && !listed_running => {
                    listed_running = true;
                    write_frame(
                        &mut output,
                        &Frame::json(
                            Kind::Reply,
                            &Reply::ok(
                                request.id,
                                vec![SessionInfo {
                                    display_name: String::new(),
                                    name: "host-test".into(),
                                    clients: 0,
                                    activity: 0,
                                    command: "sh".into(),
                                    dir: ".".into(),
                                }],
                            ),
                        ),
                    )
                    .unwrap();
                }
                Op::List if listed_running => {
                    listed_gone = true;
                    write_frame(
                        &mut output,
                        &Frame::json(
                            Kind::Reply,
                            &Reply::ok(request.id, Vec::<SessionInfo>::new()),
                        ),
                    )
                    .unwrap();
                }
                Op::Attach { .. } if listed_gone => break request.id,
                Op::Attach { .. } => panic!("replacement attached before the old shell was gone"),
                _ => {}
            }
        };
        open_attachment(&mut output, second, 106, true);
        attached.send(()).unwrap();
        held.recv().unwrap();
        close_attachment(&mut output, 106, 0);
    });
    let mut first = host_session(client.clone());
    first_asked.recv_timeout(Duration::from_secs(2)).unwrap();
    first.kill();
    let second = host_session(client);
    continue_first.send(()).unwrap();
    second_attached
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    wait_for_host("replacement attachment", || second.host_is_shown());
    release.send(()).unwrap();
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn closing_a_live_host_tab_then_reusing_its_name_starts_fresh() {
    let run = tempfile::tempdir().unwrap();
    let place = robotou_server::Place::at(run.path().join("run"));
    let (ready, started) = std::sync::mpsc::channel();
    let at = place.clone();
    let server = std::thread::spawn(move || {
        robotou_server::daemon::serve(&at, Duration::from_secs(60), move || {
            ready.send(()).unwrap();
        })
    });
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    let client = robotou_server::Client::connect(&place).unwrap();
    let dial = client.clone();
    let mut pane = TerminalPane::new(run.path().into());
    pane.remote = true;
    pane.set_host_dialer(std::sync::Arc::new(move || Ok(dial.clone())));
    let open = |pane: &mut TerminalPane| {
        pane.open_command(
            "dev (remote) 2",
            crate::session::HOST_PROGRAM,
            &[
                "host-test-2".into(),
                run.path().to_string_lossy().into_owned(),
            ],
            true,
            Duration::from_secs(1),
        )
        .unwrap();
    };
    open(&mut pane);
    let mut ctx = Ctx::new();
    for keyboard in [true, false] {
        pane.sessions[0]
            .write(b"RT_TAB_MARK=old; echo prev-$RT_TAB_MARK\r")
            .unwrap();
        wait_session(&pane.sessions[0], "old shell", |t| t.contains("prev-old"));
        if keyboard {
            pane.handle_event(&PaneEvent::CloseSubTab, &mut ctx);
        } else {
            pane.run_command("term.close", &[], &mut ctx);
        }
        assert!(pane.sessions.is_empty());
        // Reopen immediately: do not give the asynchronous kill a head start.
        open(&mut pane);
        pane.sessions[0]
            .write(b"echo next-${RT_TAB_MARK:-fresh}\r")
            .unwrap();
        wait_session(&pane.sessions[0], "new shell", |t| {
            t.contains("next-old") || t.contains("next-fresh")
        });
        let screen = session_text(&pane.sessions[0]);
        assert!(
            screen.contains("next-fresh") && !screen.contains("prev-old"),
            "{screen}"
        );
    }
    client.stop().unwrap();
    server.join().unwrap().unwrap();
}

#[cfg(unix)]
#[test]
fn reopening_after_end_gets_a_new_live_shell() {
    let run = tempfile::tempdir().unwrap();
    let place = robotou_server::Place::at(run.path().join("run"));
    let (ready, started) = std::sync::mpsc::channel();
    let at = place.clone();
    let server = std::thread::spawn(move || {
        robotou_server::daemon::serve(&at, Duration::from_secs(600), move || {
            ready.send(()).unwrap();
        })
    });
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    let client = robotou_server::Client::connect(&place).unwrap();
    let first = host_session(client.clone());
    wait_for_host("first attachment", || first.host_is_shown());
    assert!(first.end_host(Instant::now() + Duration::from_secs(1)));
    let mut second = host_session(client.clone());
    wait_for_host("replacement attachment", || {
        second.host_is_shown() || second.exited()
    });
    let since = Instant::now();
    while !second.exited() && since.elapsed() < Duration::from_millis(300) {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !second.exited(),
        "the replacement inherited the killed shell"
    );
    second.kill();
    client.stop().unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn a_refused_host_attachment_is_reported_and_leaves_no_tab() {
    use robotou_server::proto::{write_frame, Frame, Kind, Op, Reply};
    let (client, server) = protocol_client(move |mut input, mut output| {
        let request = next_request(&mut input);
        assert!(matches!(request.op, Op::Attach { .. }));
        write_frame(
            &mut output,
            &Frame::json(
                Kind::Reply,
                &Reply::error(request.id, "spawn", "the host refused it"),
            ),
        )
        .unwrap();
    });
    let dialer: crate::session::HostDialer = std::sync::Arc::new(move || Ok(client.clone()));
    let mut pane = TerminalPane::new(std::path::PathBuf::from("."));
    pane.started = true;
    pane.set_host_dialer(dialer);
    pane.open_command(
        "dev (remote)",
        crate::session::HOST_PROGRAM,
        &["host-test".into(), ".".into()],
        true,
        Duration::from_millis(1),
    )
    .unwrap();
    assert!(pane.tab_labels()[0].0.contains("(connecting…)"));
    let mut ctx = Ctx::new();
    let started = Instant::now();
    while !pane.session_names().is_empty() {
        pane.tick_ctx(&mut ctx);
        assert!(started.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(ctx.take_requests().iter().any(|request| matches!(
        request,
        robotou_core::Request::Notify(message)
            if message.contains("cannot show the terminal on the host")
                && message.contains("the host refused it")
    )));
    server.join().unwrap();
}

/// The visible rows of `session`, joined.
fn session_text(session: &TermSession) -> String {
    session.screen_with(|screen| screen.contents())
}

fn wait_session(session: &TermSession, what: &str, ok: impl Fn(&str) -> bool) {
    let since = Instant::now();
    loop {
        let text = session_text(session);
        if ok(&text) {
            return;
        }
        assert!(
            since.elapsed() < Duration::from_secs(20),
            "{what}: {text:?}"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn a_host_session_is_shown_through_the_server_and_kept_when_hidden() {
    use crate::session::{use_host, HOST_PROGRAM};
    let run = tempfile::tempdir().unwrap();
    let place = robotou_server::Place::at(run.path().join("run"));
    let (ready, started) = std::sync::mpsc::channel();
    let at = place.clone();
    std::thread::spawn(move || {
        robotou_server::daemon::serve(&at, Duration::from_secs(600), move || {
            let _ = ready.send(());
        })
    });
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    let dial = place.clone();
    use_host(Some(std::sync::Arc::new(move || {
        robotou_server::Client::connect(&dial)
    })));
    let dir = tempfile::tempdir().unwrap();
    let args = [
        "host-1".to_string(),
        dir.path().to_string_lossy().into_owned(),
        "dev".to_string(),
    ];
    let mut session =
        TermSession::spawn_argv("dev (remote)", dir.path(), (24, 80), HOST_PROGRAM, &args).unwrap();
    session.write(b"echo robotou-$((6*7))\r").unwrap();
    let want = if cfg!(windows) {
        "robotou-$((6*7))"
    } else {
        "robotou-42"
    };
    if cfg!(windows) {
        session.write(b"\r").unwrap();
    }
    wait_session(&session, "the command's output", |t| t.contains(want));

    // Hidden (the workspace detached, or the connection dropped): the host keeps it.
    drop(session);
    let client = robotou_server::Client::connect(&place).unwrap();
    let inventory = client.workspaces().unwrap();
    let workspace = &inventory.workspaces[0];
    assert_eq!(
        workspace.root,
        dir.path().canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(workspace.sessions[0].session.name, "host-1");
    let since = Instant::now();
    while !client
        .list()
        .unwrap()
        .iter()
        .any(|s| s.name == "host-1" && s.clients == 0)
    {
        assert!(
            since.elapsed() < Duration::from_secs(10),
            "still kept, unshown"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    let again =
        TermSession::spawn_argv("dev (remote)", dir.path(), (24, 80), HOST_PROGRAM, &args).unwrap();
    wait_session(&again, "the screen comes back", |t| t.contains(want));

    // Another robotou takes it for itself: told apart from a lost connection, so it is not
    // shown again on its own; it keeps running on the host.
    assert_eq!(client.detach_others("host-1").unwrap(), 1);
    let since = Instant::now();
    // Its reader sets the one, then the other.
    while !(again.taken_elsewhere() && again.exited()) {
        assert!(since.elapsed() < Duration::from_secs(10), "never told");
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(client.list().unwrap().iter().any(|s| s.name == "host-1"));
    let mut again =
        TermSession::spawn_argv("dev (remote)", dir.path(), (24, 80), HOST_PROGRAM, &args).unwrap();
    wait_session(&again, "shown again when asked", |t| t.contains(want));
    assert!(!again.taken_elsewhere());

    // The server goes: the session ends as a lost connection does, for the relaunch.
    client.stop().unwrap();
    let since = Instant::now();
    while again.exit_status().is_none() {
        assert!(
            since.elapsed() < Duration::from_secs(10),
            "noticed the loss"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(again.exit_status().unwrap().exit_code(), 255);
    use_host(None);
    assert!(
        TermSession::spawn_argv("x", dir.path(), (24, 80), HOST_PROGRAM, &args).is_err(),
        "no host without a connection"
    );
}

/// Chinese characters take two cells: clicks go by cells, not by characters.
#[test]
fn clicks_after_wide_characters_land_where_the_text_is_drawn() {
    use robotou_core::cells;
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.run_command("term.rename", &["编译服务器".into()], &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    let first = cells::width(&pane.tab_labels()[0].0) as u16;
    for (column, shown) in [(first - 1, 0), (first + 1, 1)] {
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), column, 0),
            &mut ctx,
        );
        assert_eq!(pane.active_index(), shown, "column {column}");
    }

    let line = "错误 在 src/main.rs:12 见 https://x.org/a";
    pane.run_command("term.paste", &[line.into()], &mut ctx);
    for (word, says) in [
        ("src/main.rs:12", "src/main.rs:12"),
        ("https://x.org/a", "https://x.org/a"),
    ] {
        let start = cells::width(&line[..line.find(word).unwrap()]) as u16;
        let end = start + word.len() as u16;
        assert_eq!(pane.tooltip(start, 1).unwrap()[0], says);
        assert_eq!(pane.tooltip(end - 1, 1).unwrap()[0], says);
        assert_eq!(pane.tooltip(end, 1), None, "after {word}");
    }
}

#[test]
fn terminal_image_links_preview_without_pasting_or_opening_a_text_editor() {
    for (text, needle, image) in [
        ("生成：图表.PNG。", "图表", "图表.PNG"),
        ("see `out/my image.jpg`", "my", "out/my image.jpg"),
        ("![demo](./plots/test.webp)", "test", "./plots/test.webp"),
        ("(screens/a.jpeg), next", "screens", "screens/a.jpeg"),
        ("saved: 'photos/a (2).gif'", "(2)", "photos/a (2).gif"),
        ("test image.bmp", "image", "image.bmp"),
    ] {
        let mut pane = detached();
        let mut ctx = Ctx::new();
        pane.run_command("term.paste", &[text.into()], &mut ctx);
        let col = robotou_core::cells::width(text.split_once(needle).unwrap().0) as u16;
        let before = pane.pending_writes();
        assert_eq!(
            pane.tooltip(col, 1).unwrap(),
            [
                image,
                if image.ends_with(".bmp") || image.ends_with(".webp") {
                    "Ctrl+click previews this image in a separate window"
                } else {
                    "Ctrl+click previews this image in the terminal"
                }
            ]
        );
        let mut ctx = Ctx::new();
        let click = with_mods(
            mouse(MouseEventKind::Down(MouseButton::Left), col, 1),
            KeyModifiers::CONTROL,
        );
        pane.handle_mouse(click, &mut ctx);
        assert_eq!(
            ctx.take_requests(),
            vec![robotou_core::Request::Run {
                command: if image.ends_with(".bmp") || image.ends_with(".webp") {
                    "file.preview_window"
                } else {
                    "file.preview_image"
                }
                .into(),
                args: vec![pane.place_path(image).to_string_lossy().into_owned()]
            }],
            "{text}"
        );
        assert_eq!(pane.pending_writes(), before);
    }
}

#[test]
fn terminal_image_links_keep_urls_mouse_capture_and_selection_separate() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command(
        "term.paste",
        &["a.png https://test.org/a.png [Image #1]".into()],
        &mut ctx,
    );
    assert_eq!(
        pane.tooltip(15, 1).unwrap()[1],
        "Ctrl+click opens it in the browser"
    );
    assert!(pane.tooltip(34, 1).is_none());
    assert!(pane.tooltip(40, 1).is_none());
    drag(&mut pane, (0, 1), (4, 1), KeyModifiers::NONE);
    assert_eq!(pane.preview_selection(), Some(pane.place_path("a.png")));
    assert!(pane
        .context_menu()
        .iter()
        .any(|item| item.command.as_str() == "file.preview_window"));
    pane.run_command("term.paste", &["\x1b[?1002h\x1b[?1006h".into()], &mut ctx);
    assert!(pane.tooltip(1, 1).is_none());
    let mut ctx = Ctx::new();
    pane.handle_mouse(
        with_mods(
            mouse(MouseEventKind::Down(MouseButton::Left), 1, 1),
            KeyModifiers::CONTROL,
        ),
        &mut ctx,
    );
    assert!(ctx.is_empty());
}

#[test]
fn terminal_image_links_span_wrapped_rows_in_a_narrow_pane() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.run_command("term.resize", &["9".into(), "24".into()], &mut ctx);
    let image = "images/generated/01234567890123456789.png";
    pane.run_command("term.paste", &[image.into()], &mut ctx);
    for (row, col) in [(1, 3), (2, 1)] {
        assert_eq!(pane.tooltip(col, row).unwrap()[0], image);
    }
}

#[test]
fn close_buttons_use_the_drawn_session_even_after_an_exit() {
    use robotou_core::cells;
    let mut pane = detached();
    let mut ctx = Ctx::new();
    for name in ["构建", "run", "logs"] {
        pane.run_command("term.new", &[name.into()], &mut ctx);
    }
    screen_text(&mut pane, 70, 5, true);
    let x = cells::width(" 1 构建 ") as u16;
    let click = mouse(MouseEventKind::Down(MouseButton::Left), x, 0);
    assert_eq!(pane.tooltip(x, 0).unwrap()[1], "构建");
    let (old, active) = pane.terminal_tab_at(x).unwrap();
    assert!(!active);
    pane.handle_mouse(click, &mut ctx);
    assert_eq!(names(&pane), ["run", "logs"]);
    assert_eq!(pane.active_index(), 1);
    pane.handle_mouse(click, &mut ctx);
    pane.run_command("term.close_tab", &[old.to_string()], &mut ctx);
    assert_eq!(names(&pane), ["run", "logs"]);
    pane.run_command(
        "term.rename",
        &["A very long session name".into()],
        &mut ctx,
    );
    let narrow = screen_text(&mut pane, 10, 5, true);
    let x = narrow.lines().next().unwrap().find('×').unwrap();
    let close = mouse(
        MouseEventKind::Down(MouseButton::Left),
        cells::width(&narrow[..x]) as u16,
        0,
    );
    ctx.set_double_click(true);
    pane.handle_mouse(close, &mut ctx);
    assert_eq!(names(&pane).len(), 2);
    ctx.set_double_click(false);
    pane.handle_mouse(close, &mut ctx);
    assert_eq!(names(&pane), ["run"]);
    screen_text(&mut pane, 30, 5, true);
    pane.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 7, 0),
        &mut ctx,
    );
    assert!(pane.sessions.is_empty() && pane.hide);
}

#[test]
fn nested_terminal_splits_resize_focus_and_collapse_without_killing_tabs() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    for right in [true, false] {
        let previous = pane.active_session_id().unwrap();
        pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
        pane.split_from(previous, right);
    }
    let drawn = screen_text(&mut pane, 81, 12, true);
    assert!(drawn.contains('│') && drawn.contains('─'));
    let sizes = |p: &TerminalPane| {
        p.sessions
            .iter()
            .map(|s| {
                s.screen_with(|scr| {
                    let (rows, cols) = scr.size();
                    (rows.get(), cols.get())
                })
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(sizes(&pane), [(11, 40), (5, 40), (5, 40)]);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    screen_text(&mut pane, 81, 12, true);
    assert_eq!(sizes(&pane), [(11, 40), (5, 40), (5, 40), (11, 81)]);
    pane.close_tab(3);
    screen_text(&mut pane, 81, 12, true);
    let left = MouseButton::Left;
    pane.split_mouse(mouse(MouseEventKind::Down(left), 2, 4), false)
        .unwrap();
    for kind in [MouseEventKind::Drag(left), MouseEventKind::Up(left)] {
        let event = pane.split_mouse(mouse(kind, 76, 3), false).unwrap();
        assert_eq!((event.column, event.row), (39, 3));
    }
    for (kind, x) in [
        (MouseEventKind::Down(left), 40),
        (MouseEventKind::Drag(left), 20),
        (MouseEventKind::Up(left), 20),
    ] {
        pane.handle_mouse(mouse(kind, x, 3), &mut ctx);
    }
    screen_text(&mut pane, 81, 12, true);
    assert_eq!(sizes(&pane), [(11, 20), (5, 60), (5, 60)]);
    pane.handle_mouse(mouse(MouseEventKind::Down(left), 4, 4), &mut ctx);
    pane.handle_mouse(mouse(MouseEventKind::Up(left), 4, 4), &mut ctx);
    assert_eq!(pane.active_index(), 0);
    screen_text(&mut pane, 12, 4, true);
    assert_eq!(pane.size, (3, 12));
    screen_text(&mut pane, 81, 12, true);
    assert_eq!(pane.size, (11, 20));
    pane.close_tab(0);
    screen_text(&mut pane, 81, 12, true);
    assert_eq!(sizes(&pane), [(5, 81), (5, 81)]);
    pane.close_tab(1);
    screen_text(&mut pane, 81, 12, true);
    assert_eq!(sizes(&pane), [(11, 81)]);
}

#[cfg(unix)]
#[test]
fn imported_host_shell_resumes_only_that_instance_without_persistence_or_ownership() {
    let run = tempfile::tempdir().unwrap();
    let place = robotou_server::Place::at(run.path().join("run"));
    let (ready, started) = std::sync::mpsc::channel();
    let at = place.clone();
    let worker = std::thread::spawn(move || {
        robotou_server::daemon::serve(&at, Duration::from_secs(60), move || {
            let _ = ready.send(());
        })
    });
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    let client = robotou_server::Client::connect(&place).unwrap();
    let dial: crate::session::HostDialer =
        std::sync::Arc::new(move || robotou_server::Client::connect(&place));
    let name = "existing-shell";
    let args = [name.into(), run.path().display().to_string()];
    let mut first = TermSession::on_host(
        "source",
        run.path(),
        (6, 80),
        &args,
        Some(dial.clone()),
        None,
    )
    .unwrap();
    first
        .write(b"for i in $(seq 1 30); do echo prior-$i; done; echo ready-$((9*9))\r")
        .unwrap();
    wait_session(&first, "original shell", |t| t.contains("ready-81"));
    let inventory = client.workspaces().unwrap();
    let live = inventory
        .workspaces
        .iter()
        .flat_map(|g| g.sessions.iter())
        .chain(&inventory.unassigned)
        .find(|s| s.session.name == name)
        .unwrap();
    let instance = live.instance.as_deref().unwrap();
    let mut pane = TerminalPane::new_detached();
    pane.size = (6, 80);
    pane.set_remote(true);
    pane.bind_host(Some(dial));
    pane.resume_host_session(name, instance).unwrap();
    pane.resume_host_session(name, instance).unwrap();
    assert_eq!(pane.sessions.len(), 1);
    wait_session(&pane.sessions[0], "server snapshot", |t| {
        t.contains("ready-81")
    });
    pane.sessions[0].set_scrollback(100);
    let history = session_text(&pane.sessions[0]);
    assert!(history.contains("prior-1"), "{history:?}");
    pane.sessions[0].set_scrollback(0);
    pane.sessions[0].write(b"echo live-$((8*8))\r").unwrap();
    wait_session(&first, "shared input", |t| t.contains("live-64"));
    assert!(pane.host_terminal_sessions().is_empty());
    assert_eq!(pane.terminal_exit_options(), (false, false));
    let state = pane.save_state().to_string();
    for transient in [name, instance, "prior-1", "live-64"] {
        assert!(!state.contains(transient), "{state}");
    }
    pane.close_tab(0);
    let until = Instant::now() + Duration::from_secs(10);
    while !client
        .list()
        .unwrap()
        .iter()
        .any(|s| s.name == name && s.clients == 1)
    {
        assert!(Instant::now() < until, "closing the tab must detach only");
        std::thread::sleep(Duration::from_millis(20));
    }
    client.kill(name).unwrap();
    drop(first);
    // Kill acknowledges the signal before the exit watcher removes the old name.
    let until = Instant::now() + Duration::from_secs(10);
    while client.list().unwrap().iter().any(|s| s.name == name) {
        assert!(Instant::now() < until, "old shell still listed");
        std::thread::sleep(Duration::from_millis(20));
    }
    let replacement = client.attach(name, &args[1], "", 6, 80).unwrap();
    assert!(replacement.created());
    pane.resume_host_session(name, instance).unwrap();
    let mut ctx = Ctx::new();
    let until = Instant::now() + Duration::from_secs(10);
    while !pane.sessions.is_empty() {
        pane.relaunch_due(Instant::now(), &mut ctx);
        assert!(Instant::now() < until, "must reject a stale instance");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(client
        .list()
        .unwrap()
        .iter()
        .any(|s| s.name == name && s.clients == 1));
    replacement.detach();
    client.stop().unwrap();
    worker.join().unwrap().unwrap();
}

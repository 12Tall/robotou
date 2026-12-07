//! Terminal pane tests. The `#[cfg(unix)]` smoke test starts a real shell, and the host session
//! test one in an in-process server; everything else uses detached sessions.

use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::Color;
use robotou_core::{Ctx, Handled, Pane, PaneEvent, PaneKind};
use serde_json::json;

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
        b"\x1b[200~ab\x1b[201~".to_vec(),
        "an end marker inside the text is removed"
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
    pane.render(area, &mut buf, focused);
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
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
fn output_on_a_background_sub_tab_marks_it_unread_until_shown() {
    let mut pane = detached();
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::NewSubTab, &mut ctx);
    pane.handle_event(&PaneEvent::SubTab(-1), &mut ctx);
    assert_eq!(pane.active_index(), 0);

    pane.sessions[1].write(b"build finished\r");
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
    session.write(b"echo robotou-$((40+2))\r");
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
#[cfg(unix)]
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

/// Whether robotou's tmux server has the session `name`.
#[cfg(unix)]
fn kept_alive(name: &str) -> bool {
    std::process::Command::new("tmux")
        .args([
            "-L",
            crate::kept::SOCKET,
            "has-session",
            "-t",
            &format!("={name}"),
        ])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(unix)]
#[test]
fn a_kept_shell_outlives_the_pane_and_is_reattached_then_ended() {
    if !crate::kept::available() {
        eprintln!("skipped: no tmux");
        return;
    }
    let dir = std::env::temp_dir().join(format!("robotou-kept-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut ctx = Ctx::new();
    let mut pane = TerminalPane::new(dir.clone());
    pane.run_command("term.keep_running", &["on".into()], &mut ctx);
    pane.ensure_started();
    assert_eq!(pane.sessions.len(), 1);
    let name = pane.sessions[pane.active]
        .kept
        .clone()
        .expect("kept in tmux");
    tick_until(&mut pane, "tmux never started", |_| kept_alive(&name));
    pane.run_command("term.paste", &["echo kept-$((40+2))".into()], &mut ctx);
    pane.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut ctx);
    let start = Instant::now();
    while !pane
        .recent_output(10)
        .unwrap_or_default()
        .contains("kept-42")
    {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the command never ran: {:?}",
            pane.recent_output(10)
        );
        pane.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
    let state = pane.save_state();
    assert!(state.to_string().contains(&name), "{state}");

    // Detach: robotou goes, the shell stays.
    drop(pane);
    std::thread::sleep(Duration::from_millis(200));
    assert!(kept_alive(&name), "the tmux session outlived robotou");

    // The next start reattaches to it: the earlier output is there.
    let mut again = TerminalPane::from_state(&state);
    again.run_command("term.keep_running", &["on".into()], &mut ctx);
    again.ensure_started();
    assert_eq!(again.sessions[0].kept.as_deref(), Some(name.as_str()));
    tick_until(&mut again, "not reattached", |p| {
        p.recent_output(20).unwrap_or_default().contains("kept-42")
    });

    // Quit: it ends.
    again.run_command("term.end_kept", &[], &mut ctx);
    tick_until(&mut again, "the tmux session did not end", |_| {
        !kept_alive(&name)
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn two_robotous_in_one_folder_never_share_a_kept_shell() {
    if !crate::kept::available() {
        eprintln!("skipped: no tmux");
        return;
    }
    let dir = std::env::temp_dir().join(format!("robotou-kept-two-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut ctx = Ctx::new();
    let mut first = TerminalPane::new(dir.clone());
    first.run_command("term.keep_running", &["on".into()], &mut ctx);
    first.ensure_started();
    let name = first.sessions[0].kept.clone().expect("kept in tmux");
    tick_until(&mut first, "the first shell is not shown", |_| {
        crate::kept::attached(&name)
    });
    // tmux forks the pane, then changes to its folder: until then the shell's folder reads as
    // the tmux server's (the folder of whichever robotou started it, another test's here).
    let folder = dir.file_name().unwrap().to_string_lossy().into_owned();
    let mut here = None;
    let start = Instant::now();
    while !here.as_deref().is_some_and(|h: &str| h.ends_with(&folder)) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the shell's folder is {here:?}, not {folder}"
        );
        here = crate::kept::current_dir(&name);
        first.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
    let state = first.save_state();

    // A second robotou in the same folder, resuming the same session, while the first runs.
    let mut second = TerminalPane::from_state(&state);
    second.run_command("term.keep_running", &["on".into()], &mut ctx);
    second.ensure_started();
    let other = second.sessions[0].kept.clone().expect("kept in tmux");
    assert_ne!(other, name, "the shell the first one shows is left to it");
    // A new shell in either is not the other's either.
    second.run_command("term.new", &[], &mut ctx);
    let third = second.sessions[1].kept.clone().expect("kept in tmux");
    assert!(third != name && third != other, "{third}");

    // Asked for by name (the Sessions tab), it is shown here too, in a sub-tab of its own.
    second.run_command("term.attach_kept", std::slice::from_ref(&name), &mut ctx);
    assert_eq!(second.sessions.len(), 3);
    assert_eq!(second.sessions[2].kept.as_deref(), Some(name.as_str()));
    assert_eq!(second.active, 2);
    let shown: Vec<String> = second.kept_sessions().into_iter().map(|(_, k)| k).collect();
    assert_eq!(shown, [other.clone(), third.clone(), name.clone()]);
    // Asked again, it switches to that sub-tab rather than opening another.
    second.run_command(
        "term.show_named",
        &[second.sessions[0].name.clone()],
        &mut ctx,
    );
    assert_eq!(second.active, 0);
    second.run_command("term.attach_kept", std::slice::from_ref(&name), &mut ctx);
    assert_eq!((second.sessions.len(), second.active), (3, 2));

    first.run_command("term.end_kept", &[], &mut ctx);
    second.run_command("term.end_kept", &[], &mut ctx);
    tick_until(&mut second, "the tmux sessions did not end", |_| {
        !kept_alive(&name) && !kept_alive(&other) && !kept_alive(&third)
    });
    let _ = std::fs::remove_dir_all(&dir);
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
    ];
    let mut session =
        TermSession::spawn_argv("dev (remote)", dir.path(), (24, 80), HOST_PROGRAM, &args).unwrap();
    session.write(b"echo robotou-$((6*7))\r");
    let want = if cfg!(windows) {
        "robotou-$((6*7))"
    } else {
        "robotou-42"
    };
    if cfg!(windows) {
        session.write(b"\r");
    }
    wait_session(&session, "the command's output", |t| t.contains(want));

    // Hidden (the sub-tab closed, or the connection dropped): the host keeps it.
    drop(session);
    let client = robotou_server::Client::connect(&place).unwrap();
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

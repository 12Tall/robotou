//! Inline TUIs draw on the shell's main screen. Keep one checkpoint for a recognized
//! interactive agent, so leaving it also releases its scrollback. Both a live terminal
//! and the server's reattach screen must see the same transitions.

use vt100::{Callbacks, Parser, Screen};

/// Reattaching panes accept this many rows. Bound the daemon's live grid and
/// its checkpoint at the source, before vt100 clones any scrollback cells.
pub(crate) const HISTORY_ROWS: usize = 2_000;

#[derive(Default)]
pub struct AgentScreen {
    prompt_column: Option<u16>,
    saved: Option<Box<Screen>>,
    interactive: bool,
    marked: bool,
    awaiting_prompt: bool,
}

impl AsMut<AgentScreen> for AgentScreen {
    fn as_mut(&mut self) -> &mut AgentScreen {
        self
    }
}

impl Callbacks for AgentScreen {
    fn unhandled_osc(&mut self, screen: &mut Screen, params: &[&[u8]]) {
        match params {
            [b"777", b"robotou-agent-v1", kind @ (b"marked" | b"plain" | b"returning")]
                if self.saved.is_none() =>
            {
                self.saved = Some(Box::new(screen.clone()));
                self.marked = *kind == b"marked";
                self.awaiting_prompt = *kind == b"returning";
                self.interactive = true;
            }
            [b"133", b"B"] => self.prompt_column = Some(screen.cursor_position().1),
            [b"133", b"C"] => {
                if let Some(column) = self.prompt_column.take() {
                    self.begin(screen, Some(column));
                }
            }
            [b"133", b"D" | b"A", ..] => self.finish(screen),
            _ => {}
        }
    }
}

impl AgentScreen {
    fn begin(&mut self, screen: &Screen, prompt: Option<u16>) {
        if self.saved.is_some() || screen.alternate_screen() || screen.scrollback() != 0 {
            return;
        }
        // Readline echoes the accepted command followed by CRLF, even at the bottom
        // of the viewport. Follow soft wraps but never cross a hard line boundary.
        let (row, col) = screen.cursor_position();
        // A resize between the prompt marker and Enter can invalidate its column.
        if row == 0 || col != 0 || prompt.is_some_and(|start| start >= screen.size().1.get()) {
            return;
        }
        let mut first = row - 1;
        while first > 0 && screen.row_wrapped(first - 1) {
            first -= 1;
        }
        let line = screen.contents_between(first, prompt.unwrap_or(0), row, 0);
        let command = match prompt {
            Some(_) => line.as_str(),
            None => {
                // Without shell marks, require a recognizable prompt, not just an
                // agent's name somewhere in the output or in another command's args.
                let Some((prefix, command)) = line.split_once(['$', '#', '>', '%', '❯', '➜'])
                else {
                    return;
                };
                // Never treat a comment, expansion or redirect inside an ordinary
                // command as a new prompt. Be conservative on ambiguous prompts.
                if prefix.contains(char::is_whitespace)
                    || command.contains(['$', '#', '>', '%', '❯', '➜'])
                {
                    return;
                }
                command
            }
        };
        if !agent_command(command) {
            return;
        }
        self.saved = Some(Box::new(screen.clone()));
        self.marked = prompt.is_some();
        self.interactive = false;
    }

    fn finish(&mut self, screen: &mut Screen) {
        self.marked = false;
        self.awaiting_prompt = false;
        self.prompt_column = None;
        let Some(mut saved) = self.saved.take() else {
            return;
        };
        // Keep ordinary output (e.g. a missing executable or a startup error).
        if self.interactive {
            let (rows, cols) = screen.size();
            if saved.size() != (rows, cols) {
                saved.set_size(rows, cols);
            }
            *screen = *saved;
        }
    }

    fn modes(&mut self, screen: &mut Screen, was_pasting: bool, was_hidden: bool, was_alt: bool) {
        if screen.alternate_screen() {
            if self.saved.is_some() {
                self.interactive = true;
            }
            return;
        }
        // Pi disables paste *inside* the alternate screen, then replays its UI
        // onto the main screen. Without OSC 133, readline enabling paste is
        // the first reliable boundary before the returning shell prompt.
        if was_alt && self.saved.is_some() && !self.marked {
            self.awaiting_prompt = !screen.bracketed_paste();
        }
        if self.saved.is_some()
            && ((!was_hidden && screen.hide_cursor())
                || (self.marked && !was_pasting && screen.bracketed_paste()))
        {
            self.interactive = true;
        }
        // A shell without OSC 133 (e.g. a remote Bash) disables bracketed paste on
        // Enter. Inline TUIs enable it themselves and disable it when they leave.
        if was_pasting && !screen.bracketed_paste() && !self.marked {
            let leaving_ui = self.saved.is_some() && self.interactive;
            if self.saved.is_some() {
                self.finish(screen);
            }
            // A failed launch did not run a TUI: this may be the next shell command.
            if !leaving_ui && self.prompt_column.is_none() {
                self.begin(screen, None);
            }
        }
    }
}

fn agent_command(command: &str) -> bool {
    if command.contains(['|', '&', ';', '<', '>', '`']) {
        return false;
    }
    let mut words = command.split_whitespace();
    let Some(program) = words.next() else {
        return false;
    };
    matches!(
        program.rsplit('/').next(),
        Some("pi" | "claude" | "codex" | "opencode" | "gemini")
    ) && !words.any(|arg| {
        matches!(
            arg.split('=').next().unwrap_or_default(),
            "-p" | "--print"
                | "--prompt"
                | "--help"
                | "-h"
                | "--version"
                | "-v"
                | "exec"
                | "run"
                | "--mode"
        )
    })
}

/// Called with the publication lock held, before snapshot and subscription.
/// Never replay control sequences, private checkpoints or alternate-screen rows.
pub(crate) fn resume_info(
    screen: &mut Screen,
    limit: Option<crate::proto::HistoryLimit>,
) -> crate::proto::ResumeInfo {
    let (rows, cols) = screen.size();
    let alternate_screen = screen.alternate_screen();
    let history = limit.map(|limit| {
        let retained = if alternate_screen {
            0
        } else {
            screen.scrollback_len()
        };
        let offset = screen.scrollback();
        let mut lines = Vec::new();
        let mut bytes = 0;
        // Even if every byte needs JSON quoting, stay below one control frame.
        let budget = (limit.max_bytes as usize).min(crate::proto::MAX_BODY / 4);
        for n in 1..=retained.min(limit.max_lines as usize).min(HISTORY_ROWS) {
            screen.set_scrollback(n);
            let mut line = screen.rows(0, cols.get()).next().unwrap_or_default();
            line.retain(|c| !c.is_control());
            if bytes + line.len() + 1 > budget {
                break;
            }
            bytes += line.len() + 1;
            lines.push(line);
        }
        screen.set_scrollback(offset);
        lines.reverse();
        crate::proto::Scrollback {
            truncated: lines.len() < retained,
            at_capacity: retained == HISTORY_ROWS,
            lines,
            bytes,
        }
    });
    crate::proto::ResumeInfo {
        rows: rows.get(),
        cols: cols.get(),
        alternate_screen,
        history,
    }
}

/// A pane joining mid-TUI missed the launch. Recreate its local checkpoint
/// before painting the current screen. Only replay rendered cells, never the
/// original PTY bytes (which can contain clipboard writes and queries).
/// Raw `server attach` clients must never receive this private prelude.
pub(crate) fn snapshot(parser: &mut Parser<AgentScreen>, pane: bool) -> Vec<u8> {
    let (screen, agent) = parser.screen_and_callbacks_mut();
    let mut bytes = Vec::new();
    if let Some(saved) = agent
        .saved
        .as_deref_mut()
        .filter(|_| pane && agent.interactive)
    {
        let (rows, cols) = screen.size();
        // Scroll the checkpoint in place. Only a resize needs a scratch grid:
        // narrowing the original would discard cells before the agent exits.
        let mut resized;
        let before = if saved.size() == (rows, cols) {
            saved
        } else {
            resized = saved.clone();
            resized.set_size(rows, cols);
            &mut resized
        };
        let original_offset = before.scrollback();
        // Match the pane's 2,000 row history capacity and bound the extra
        // traffic even for extremely wide or heavily decorated terminals.
        let mut history = std::collections::VecDeque::new();
        let mut size = 0;
        let count = before.scrollback_len().min(HISTORY_ROWS);
        for offset in 1..=count {
            before.set_scrollback(offset);
            let line = before.rows(0, cols.get()).next().unwrap_or_default();
            size += line.len() + 2;
            if size > 1024 * 1024 {
                break;
            }
            history.push_front(line);
        }
        before.set_scrollback(0);
        if !history.is_empty() {
            for line in history {
                bytes.extend_from_slice(line.as_bytes());
                bytes.extend_from_slice(b"\r\n");
            }
            // Scroll every replayed row off the viewport before painting it.
            for _ in 1..rows.get() {
                bytes.extend_from_slice(b"\r\n");
            }
        }
        bytes.extend_from_slice(before.state_formatted().as_bytes());
        before.set_scrollback(original_offset);
        bytes.extend_from_slice(if agent.marked {
            b"\x1b]777;robotou-agent-v1;marked\x07"
        } else if agent.awaiting_prompt {
            b"\x1b]777;robotou-agent-v1;returning\x07"
        } else {
            b"\x1b]777;robotou-agent-v1;plain\x07"
        });
        // RIS resets the reconstructed display, not the callback checkpoint.
        bytes.extend_from_slice(b"\x1bc");
        // state_formatted renders the visible grid but not the screen switch.
        if screen.alternate_screen() {
            bytes.extend_from_slice(b"\x1b[?1049h");
        }
    }
    bytes.extend_from_slice(screen.state_formatted().as_bytes());
    bytes
}

/// Observe actual mode changes in the VT parser, including escapes split across reads.
pub fn process<C: Callbacks + AsMut<AgentScreen>>(parser: &mut Parser<C>, bytes: &[u8]) {
    for chunk in bytes.split_inclusive(|b| matches!(b, b'h' | b'l')) {
        let paste = parser.screen().bracketed_paste();
        let hidden = parser.screen().hide_cursor();
        let alt = parser.screen().alternate_screen();
        parser.process(chunk);
        let (screen, callbacks) = parser.screen_and_callbacks_mut();
        if paste != screen.bracketed_paste()
            || hidden != screen.hide_cursor()
            || alt != screen.alternate_screen()
        {
            let agent = callbacks.as_mut();
            agent.modes(screen, paste, hidden, alt);
            if agent.awaiting_prompt
                && !screen.alternate_screen()
                && !paste
                && screen.bracketed_paste()
            {
                agent.finish(screen);
                // The checkpoint predates readline's mode change.
                parser.process(b"\x1b[?2004h");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parser() -> Parser<AgentScreen> {
        Parser::new_with_callbacks(
            5.try_into().unwrap(),
            24.try_into().unwrap(),
            5,
            AgentScreen::default(),
        )
    }

    #[test]
    fn pane_joining_an_agent_recovers_history_without_replaying_raw_output() {
        for marked in [false, true] {
            let mut server = parser();
            process(
                &mut server,
                b"past\r\nsecond\r\nthird\r\nfourth\r\n\x1b[?2004h$ ",
            );
            if marked {
                process(&mut server, b"\x1b]133;B\x07");
            }
            process(&mut server, b"pi\r\n\x1b[?2004l");
            if marked {
                process(&mut server, b"\x1b]133;C\x07");
            }
            let before = server.screen().clone();
            process(
                &mut server,
                b"\x1b[?2004h\x1b[?25l\x1b[2J\x1b[Hagent running",
            );
            let mut joined = parser();
            let wire = snapshot(&mut server, true);
            assert!(!String::from_utf8_lossy(&snapshot(&mut server, false)).contains("past"));
            for part in wire.chunks(3) {
                process(&mut joined, part);
            }
            assert_eq!(joined.screen().contents(), server.screen().contents());
            process(&mut joined, b"\x1b[?25h\x1b[?2004l");
            if marked {
                process(&mut joined, b"\x1b]133;D;0\x07");
            }
            assert_eq!(joined.screen().contents(), before.contents());
            assert_eq!(joined.screen().scrollback_len(), before.scrollback_len());
            joined.screen_mut().set_scrollback(5);
            assert!(joined.screen().contents().starts_with("past\nsecond"));
            assert!(joined.callbacks().saved.is_none());
        }
    }

    #[test]
    fn long_history_is_bounded_and_repeated_joins_leave_the_checkpoint_intact() {
        let mut server = Parser::new_with_callbacks(
            5.try_into().unwrap(),
            24.try_into().unwrap(),
            HISTORY_ROWS,
            AgentScreen::default(),
        );
        for n in 0..10_000 {
            process(&mut server, format!("line {n}\r\n").as_bytes());
        }
        process(&mut server, b"\x1b[?2004huser$ pi\r\n\x1b[?2004l");
        let before = server.screen().contents();
        process(&mut server, b"\x1b[?2004h\x1b[?25lagent");
        let wire = snapshot(&mut server, true);
        assert_eq!(wire, snapshot(&mut server, true));
        assert!(wire.starts_with(b"line 7997\r\n"));
        server.set_size(5.try_into().unwrap(), 4.try_into().unwrap());
        let _ = snapshot(&mut server, true);
        server.set_size(5.try_into().unwrap(), 24.try_into().unwrap());
        let saved = server.callbacks().saved.as_ref().unwrap();
        assert_eq!(saved.scrollback_len(), 2_000);
        assert_eq!(saved.scrollback(), 0);
        process(&mut server, b"\x1b[?25h\x1b[?2004l");
        assert_eq!(server.screen().contents(), before);
        assert_eq!(server.screen().scrollback_len(), 2_000);
        assert!(server.callbacks().saved.is_none());
    }

    #[test]
    fn marked_agent_releases_its_screen_and_history_even_after_resize() {
        let mut p = parser();
        process(&mut p, b"one\r\ntwo\r\nthree\r\nfour\r\n\x1b[?2004h$ \x1b]133;B\x07pi\r\n\x1b[?2004l\r\x1b]133;C\x07");
        let mut before = p.screen().clone();
        assert!(before.scrollback_len() > 0);
        process(&mut p, b"\x1b[?2004h\x1b[?25l");
        for _ in 0..12 {
            process(&mut p, b"agent junk\r\n");
        }
        assert!(p.screen().contents().contains("agent junk"));
        let rows = 6.try_into().unwrap();
        let cols = 30.try_into().unwrap();
        p.set_size(rows, cols);
        before.set_size(rows, cols);
        process(&mut p, b"\x1b]133;D;130\x07\x1b]133;A\x07next$ ");
        assert_eq!(p.screen().size(), (rows, cols));
        assert_eq!(p.screen().scrollback_len(), before.scrollback_len());
        assert!(
            p.screen().contents().ends_with("$ pi\nnext$ "),
            "{}",
            p.screen().contents()
        );
        assert!(!p.screen().hide_cursor());
        assert!(p.callbacks().saved.is_none());
    }

    #[test]
    fn unmarked_shell_uses_paste_and_cursor_modes_across_any_read_boundary() {
        let wire = b"old\r\n\x1b[?2004huser$ claude --resume\r\n\x1b[?2004l\r\x1b[?2004h\x1b[?25ltransient\r\n\x1b[?25h\x1b[?2004lresume id\r\n\x1b[?2004huser$ ";
        for cut in 0..=wire.len() {
            let mut p = parser();
            process(&mut p, &wire[..cut]);
            process(&mut p, &wire[cut..]);
            assert_eq!(
                p.screen().contents(),
                "old\nuser$ claude --resume\nresume id\nuser$ ",
                "cut {cut}"
            );
            assert!(p.callbacks().saved.is_none());
        }
    }

    #[test]
    fn alternate_agent_replay_is_gone_at_the_first_shell_prompt() {
        // Pi turns paste off on the alternate screen, then prints a copy of
        // the UI on the main screen. Readline turns paste back on *before*
        // drawing the prompt, not when the next command is accepted.
        let launch = b"prior\r\n\x1b[?2004huser$ pi\r\n\x1b[?2004l\r";
        let ui = b"\x1b[?1049h\x1b[?25l\x1b[?2004hagent";
        let exit = b"\x1b[?25h\x1b[?2004l\x1b[?1049lreplay\r\n\x1b[?25l\x1b[?25h\x1b[?2004l";
        let mut server = parser();
        process(&mut server, launch);
        process(&mut server, ui);
        let mut during = parser();
        process(&mut during, &snapshot(&mut server, true));
        assert!(during.screen().contents().contains("agent"));
        for byte in exit {
            process(&mut server, &[*byte]);
            process(&mut during, &[*byte]);
        }
        let mut returning = parser();
        process(&mut returning, &snapshot(&mut server, true));
        for mut p in [server, during, returning] {
            for byte in b"\x1b[?2004huser$ " {
                process(&mut p, &[*byte]);
            }
            assert_eq!(p.screen().contents(), "prior\nuser$ pi\nuser$ ");
            assert!(p.screen().bracketed_paste());
            assert!(p.callbacks().saved.is_none());
            process(&mut p, b"echo ok\r\n\x1b[?2004lok\r\n");
            assert!(p.screen().contents().contains("echo ok\nok"));
        }
    }

    #[test]
    fn a_prompt_column_before_a_shrink_is_not_used_outside_the_new_screen() {
        let mut p = parser();
        process(&mut p, b"long prompt $ \x1b]133;B\x07");
        p.set_size(5.try_into().unwrap(), 8.try_into().unwrap());
        process(&mut p, b"\r\npi\r\n\x1b]133;C\x07");
        assert!(p.callbacks().saved.is_none());
    }

    #[test]
    fn an_unmarked_command_with_an_agent_in_a_comment_keeps_its_output() {
        let mut p = parser();
        process(&mut p, b"\x1b[?2004h$ printf KEEP # pi\r\n\x1b[?2004l\x1b[?25lKEEP\x1b[?25h\r\n\x1b[?2004h$ next\r\n\x1b[?2004l");
        assert!(p.screen().contents().contains("KEEP\n$ next"));
        assert!(p.callbacks().saved.is_none());
    }

    #[test]
    fn failed_unmarked_launch_does_not_hide_errors_or_disable_the_next_cleanup() {
        let mut p = parser();
        process(
            &mut p,
            b"\x1b[?2004h$ pi\r\n\x1b[?2004lmissing\r\n\x1b[?2004h$ claude\r\n\x1b[?2004l",
        );
        process(
            &mut p,
            b"\x1b[?2004h\x1b[?25ltemporary\r\n\x1b[?25h\x1b[?2004l$ ",
        );
        assert_eq!(p.screen().contents(), "$ pi\nmissing\n$ claude\n$ ");
        assert!(p.callbacks().saved.is_none());
    }

    #[test]
    fn ordinary_commands_print_mode_and_launch_errors_keep_their_output() {
        for command in [
            "echo pi",
            "pi -p hello",
            "pi --mode=json",
            "opencode run echo",
            "gemini --prompt=hi",
            "claude --help",
            "pi | cat",
            "notpi",
            "pi",
        ] {
            let mut p = parser();
            let modes = if command == "pi" {
                ""
            } else {
                "\x1b[?25l\x1b[?25h"
            };
            process(&mut p, format!("$ \x1b]133;B\x07{command}\r\n\x1b]133;C\x07{modes}keep me\r\n\x1b]133;D;1\x07$ ").as_bytes());
            assert!(p.screen().contents().contains("keep me"), "{command}");
            assert!(p.callbacks().saved.is_none());
        }
    }
}

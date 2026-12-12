//! Raw mode, the alternate screen and keyboard enhancement, with a guard that restores the
//! terminal on drop and a panic hook that restores it before the panic message prints.

use std::io::{self, Stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
    LeaveAlternateScreen, SetTitle,
};
use ratatui::Terminal;

/// The terminal type the app draws to.
pub type Term = Terminal<CrosstermBackend<Stdout>>;

/// True while raw mode and the alternate screen are ours to restore.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// True when keyboard enhancement flags were pushed and must be popped.
static ENHANCED: AtomicBool = AtomicBool::new(false);

const FLAGS: KeyboardEnhancementFlags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
    .union(KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES);

/// Restores the terminal when dropped.
pub struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore();
    }
}

/// Puts the terminal into the app's mode and returns the terminal and its guard.
pub fn enter() -> io::Result<(Term, TerminalGuard)> {
    let result = setup().and_then(|out| Terminal::new(CrosstermBackend::new(out)));
    match result {
        Ok(terminal) => Ok((terminal, TerminalGuard)),
        Err(err) => {
            restore();
            Err(err)
        }
    }
}

/// Sets the host terminal's window title for the current workspace.
pub fn set_title(terminal: &mut Term, workspace: &str) -> io::Result<()> {
    execute!(
        terminal.backend_mut(),
        SetTitle(format!("🥕 robotou — {workspace}"))
    )
}

fn setup() -> io::Result<Stdout> {
    let mut out = io::stdout();
    enable_raw_mode()?;
    ACTIVE.store(true, Ordering::SeqCst);
    execute!(
        out,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableMouseCapture,
        EnableFocusChange
    )?;
    if matches!(supports_keyboard_enhancement(), Ok(true)) {
        execute!(out, PushKeyboardEnhancementFlags(FLAGS))?;
        ENHANCED.store(true, Ordering::SeqCst);
    }
    Ok(out)
}

/// Undoes [`enter`]. Safe to call more than once; later calls do nothing.
pub fn restore() {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = io::stdout();
    if ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        out,
        DisableFocusChange,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
    let _ = out.flush();
}

/// Restores the terminal, then runs the previous panic hook so the message is readable.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        tracing::error!("panic: {info}");
        previous(info);
    }));
}

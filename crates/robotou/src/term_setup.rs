//! Raw mode, the alternate screen and keyboard enhancement, with a guard that restores the
//! terminal on drop and a panic hook that restores it before the panic message prints.

use std::io::{self, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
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

/// Called once quitting is irrevocable, before the potentially slow shutdown work.
pub(crate) fn stop_mouse_capture() {
    if ACTIVE.load(Ordering::SeqCst) {
        let _ = execute!(io::stdout(), DisableMouseCapture);
    }
}

/// Mouse reports queued before the terminal saw DisableMouseCapture are still raw input.
/// Consume them while the UI is still visible and echo is off. Bound both the quiet wait
/// and the whole drain, even if the terminal keeps sending events.
fn drain_exit_events() {
    let deadline = Instant::now() + Duration::from_millis(80);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero()
            || !matches!(
                event::poll(remaining.min(Duration::from_millis(15))),
                Ok(true)
            )
            || event::read().is_err()
        {
            break;
        }
    }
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
        DisableBracketedPaste
    );
    if !std::thread::panicking() {
        drain_exit_events();
    }
    // A report can straddle crossterm's last read. Its tail (or further queued
    // bytes) may not produce another poll event, but the shell would read it.
    #[cfg(unix)]
    let _ = rustix::termios::tcflush(io::stdin(), rustix::termios::QueueSelector::IFlush);
    // A resident client relays cursor changes made by the owner, not its own backend.
    let _ = execute!(out, ratatui::crossterm::cursor::Show, LeaveAlternateScreen);
    let _ = disable_raw_mode();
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

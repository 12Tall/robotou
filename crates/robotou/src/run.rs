//! Both a direct terminal and a resident display advance the very same workspace loop.
use std::time::Duration;

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, MouseEventKind};

use crate::app::App;
use crate::desk::Desk;
use crate::term_setup::Term;
use crate::ui;

pub(crate) enum Step {
    Exit,
    Switch,
    Tick(bool),
}

/// Process at most one input before settling a pending switch. Never send queued
/// input to a second workspace in the same iteration.
pub(crate) fn advance(app: &mut App, desk: &mut Desk, input: Option<Event>) -> Step {
    // Window systems may deliver another tick or focus event after requesting
    // exit. Never treat whole-desk shutdown as closing just the active tab.
    if desk.exit_action.is_some() {
        return Step::Exit;
    }
    #[cfg(any(target_os = "linux", windows))]
    let mut dirty = if app.desk.away() {
        crate::resident::popout::primary_input(app, input)
    } else {
        apply_input(app, input)
    };
    #[cfg(not(any(target_os = "linux", windows)))]
    let mut dirty = apply_input(app, input);
    // Detach must win over a simultaneous IPC switch. The next tick will run
    // with the display marked detached and reject the incoming open request.
    #[cfg(any(target_os = "linux", windows))]
    if app.desk.display == crate::resident::Attachment::Detaching {
        return Step::Tick(false);
    }
    if !app.quit && desk.finish_exit(app) {
        return Step::Exit;
    }
    if !app.quit {
        if let Some(hub) = &mut desk.sync {
            dirty |= hub.poll(app);
        }
        dirty |= app.tick_slot();
        #[cfg(any(target_os = "linux", windows))]
        {
            dirty |= desk.poll_windows(app, dirty);
        }
    }
    let previous = app.desk.id;
    let closing = app.quit;
    if closing {
        #[cfg(any(target_os = "linux", windows))]
        app.clear_owned_drafts();
        app.plugins.stop_all();
        if let Some(to) = app.switch_to.take() {
            desk.open(app, to);
        } else if !desk.resume(app) {
            if let Err(err) = desk.remember_open(app) {
                tracing::warn!("saving session list: {err}");
            }
            return Step::Exit;
        }
    } else {
        dirty |= desk.poll(app);
    }
    if closing || previous != app.desk.id {
        Step::Switch
    } else {
        Step::Tick(dirty)
    }
}

pub(crate) fn apply_input(app: &mut App, input: Option<Event>) -> bool {
    match input {
        Some(Event::Key(key)) => app.handle_key(key),
        Some(Event::Paste(text)) => app.handle_paste(&text),
        Some(Event::Mouse(ev)) => {
            app.handle_mouse(ev);
            return ev.kind != MouseEventKind::Moved || std::mem::take(&mut app.redraw);
        }
        Some(Event::Resize(..)) => {}
        Some(Event::FocusLost) => app.set_application_focused(false),
        Some(Event::FocusGained) => app.set_application_focused(true),
        None => return false,
    }
    true
}

pub(crate) fn input() -> std::io::Result<Option<Event>> {
    event::poll(Duration::from_millis(50))?
        .then(event::read)
        .transpose()
}

pub fn run(terminal: &mut Term, app: &mut App, desk: &mut Desk) -> Result<()> {
    let mut dirty = true;
    let mut terminal_title = String::new();
    let mut layer = crate::preview::inline::graphics::Layer::default();
    desk.sync(app);
    loop {
        let workspace = crate::workspace_title(&app.workspace_place());
        if workspace != terminal_title {
            crate::term_setup::set_title(terminal, &workspace)?;
            terminal_title = workspace;
        }
        if dirty {
            if app.inline_image.is_some() || app.modal.is_some() {
                app.image_display = crate::preview::inline::graphics::Display::detect();
            }
            // The TUI diff must be written after the previous placement is erased.
            let size = terminal.size()?;
            let paint = app.image_paint(size.width, size.height);
            layer.clear_before(&mut std::io::stdout(), paint.as_ref().map(|p| p.placement))?;
            terminal.draw(|frame| ui::render(frame, app))?;
            if let Some(image) = paint {
                layer.draw(&mut std::io::stdout(), &image)?;
            }
        }
        dirty = match advance(app, desk, input()?) {
            Step::Exit => return Ok(()),
            Step::Switch => {
                terminal.clear()?;
                true
            }
            Step::Tick(changed) => changed,
        };
    }
}

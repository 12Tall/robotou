//! The main loop: draw when something changed, read input, tick panes, stop on quit.

use std::time::Duration;

use anyhow::Result;
use ratatui::crossterm::event::{self, Event, MouseEventKind};

use crate::app::App;
use crate::term_setup::Term;
use crate::ui;

/// Runs until the app asks to quit.
pub fn run(terminal: &mut Term, app: &mut App) -> Result<()> {
    let mut dirty = true;
    let mut terminal_title = String::new();
    #[cfg(target_os = "linux")]
    let mut live = crate::live::Owner::default();
    loop {
        let workspace = crate::workspace_title(&app.workspace_place());
        if workspace != terminal_title {
            crate::term_setup::set_title(terminal, &workspace)?;
            terminal_title = workspace;
        }
        if dirty {
            terminal.draw(|frame| ui::render(frame, app))?;
            dirty = false;
        }
        if event::poll(Duration::from_millis(50))? {
            match event::read()? {
                Event::Key(key) => {
                    app.handle_key(key);
                    dirty = true;
                }
                Event::Paste(text) => {
                    app.handle_paste(&text);
                    dirty = true;
                }
                Event::Mouse(ev) => {
                    app.handle_mouse(ev);
                    // Pointer movement without a button changes nothing on screen.
                    dirty |= ev.kind != MouseEventKind::Moved || std::mem::take(&mut app.redraw);
                }
                Event::Resize(..) => dirty = true,
                Event::FocusLost => app.set_application_focused(false),
                Event::FocusGained => app.set_application_focused(true),
            }
        }
        #[cfg(target_os = "linux")]
        if !app.quit {
            dirty |= live.tick(app);
        }
        if app.tick() {
            dirty = true;
        }
        if app.quit {
            app.plugins.stop_all();
            break;
        }
    }
    Ok(())
}

//! Keys of the SQL pane. A popup or a confirmation takes every key first; then the pane's own
//! keys (run, commit, focus, interrupt); then the editor, the grid or the tree, by focus.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::{Ctx, Handled};

use super::{Focus, Popup, SqlPane};
use crate::value::Value;

fn ctrl(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
}

fn alt(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::ALT)
}

fn shift(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::SHIFT)
}

/// Handles one key press.
pub fn handle(p: &mut SqlPane, key: KeyEvent, ctx: &mut Ctx) -> Handled {
    if p.popup.is_some() {
        popup_key(p, key);
        return Handled::Yes;
    }
    if p.consoles[p.active].prompt.is_some() {
        prompt_key(p, key, ctx);
        return Handled::Yes;
    }
    if let Some(handled) = pane_key(p, key, ctx) {
        return handled;
    }
    let handled = match p.focus {
        Focus::Editor => editor_key(p, key),
        Focus::Grid => grid_key(p, key, ctx),
        Focus::Tree => tree_key(p, key, ctx),
    };
    if handled {
        Handled::Yes
    } else {
        Handled::No
    }
}

/// Keys that work wherever the focus is. `None` when the key belongs to the focused part.
fn pane_key(p: &mut SqlPane, key: KeyEvent, ctx: &mut Ctx) -> Option<Handled> {
    let busy = p.consoles[p.active].busy.is_some();
    let done = |handled: bool| Some(if handled { Handled::Yes } else { Handled::No });
    match key.code {
        KeyCode::Esc if busy => {
            p.interrupt(ctx);
            done(true)
        }
        KeyCode::Esc if p.focus == Focus::Grid => {
            p.focus = Focus::Editor;
            done(true)
        }
        KeyCode::Char('c') if ctrl(&key) && busy => {
            p.interrupt(ctx);
            done(true)
        }
        KeyCode::Enter if ctrl(&key) && alt(&key) => {
            p.transaction(true, ctx);
            done(true)
        }
        KeyCode::Enter if ctrl(&key) && shift(&key) => {
            p.run_all(ctx);
            done(true)
        }
        KeyCode::Enter if ctrl(&key) => {
            p.run_current(ctx);
            done(true)
        }
        KeyCode::F(9) if shift(&key) => {
            p.run_current(ctx);
            done(true)
        }
        KeyCode::F(9) => {
            p.run_all(ctx);
            done(true)
        }
        KeyCode::F(5) => {
            p.command("sql.refresh", &[], ctx);
            done(true)
        }
        KeyCode::F(6) => {
            p.focus = match p.focus {
                Focus::Editor => Focus::Grid,
                _ => Focus::Editor,
            };
            done(true)
        }
        KeyCode::F(7) => {
            p.focus = Focus::Tree;
            done(true)
        }
        KeyCode::Char('l') if alt(&key) => {
            p.log_open = !p.log_open;
            done(true)
        }
        _ => None,
    }
}

fn prompt_key(p: &mut SqlPane, key: KeyEvent, ctx: &mut Ctx) {
    let console = &mut p.consoles[p.active];
    let Some(prompt) = console.prompt.as_mut() else {
        return;
    };
    match key.code {
        KeyCode::Char(c) if !ctrl(&key) => prompt.typed.push(c),
        KeyCode::Backspace => {
            prompt.typed.pop();
        }
        KeyCode::Enter => {
            let prompt = console.prompt.take().expect("checked above");
            if prompt.typed == "yes" {
                p.start_work(prompt.work, true, ctx);
            } else {
                p.consoles[p.active].note = Some(super::console::Line {
                    text: "cancelled".into(),
                    error: false,
                });
            }
        }
        KeyCode::Esc => {
            console.prompt = None;
            console.note = Some(super::console::Line {
                text: "cancelled".into(),
                error: false,
            });
        }
        _ => {}
    }
}

fn popup_key(p: &mut SqlPane, key: KeyEvent) {
    let Some(mut popup) = p.popup.take() else {
        return;
    };
    let mut keep = true;
    match (&mut popup, key.code) {
        (_, KeyCode::Esc) => keep = false,
        (Popup::Cell { .. }, KeyCode::Enter) => keep = false,
        (Popup::History { query, selected }, KeyCode::Char(c)) if !ctrl(&key) => {
            query.push(c);
            *selected = 0;
        }
        (Popup::History { query, selected }, KeyCode::Backspace) => {
            query.pop();
            *selected = 0;
        }
        (Popup::History { selected, .. }, KeyCode::Up) => *selected = selected.saturating_sub(1),
        (Popup::History { selected, .. }, KeyCode::Down) => *selected += 1,
        (Popup::History { query, selected }, KeyCode::Enter) => {
            let matches = p.history_matches(query);
            let index = (*selected).min(matches.len().saturating_sub(1));
            if let Some(sql) = matches.get(index) {
                let editor = &mut p.consoles[p.active].editor;
                editor.insert_text(sql);
                p.focus = Focus::Editor;
            }
            keep = false;
        }
        _ => {}
    }
    if keep {
        p.popup = Some(popup);
    }
}

/// Editing keys. Returns false for keys the editor does not use.
fn editor_key(p: &mut SqlPane, key: KeyEvent) -> bool {
    let page = usize::from(p.regions.editor.height.max(2)) - 1;
    let ed = &mut p.consoles[p.active].editor;
    let extend = shift(&key);
    match key.code {
        KeyCode::Char('z') if ctrl(&key) => {
            if extend {
                ed.redo();
            } else {
                ed.undo();
            }
        }
        KeyCode::Char('y') if ctrl(&key) => {
            ed.redo();
        }
        KeyCode::Char('a') if ctrl(&key) => ed.select_all(),
        KeyCode::Char('c') if ctrl(&key) => {
            let Some(text) = ed.selected_text() else {
                return false;
            };
            let _ = robotou_core::clipboard::set_text(&text);
        }
        KeyCode::Char('x') if ctrl(&key) => {
            let text = ed.cut_text();
            let _ = robotou_core::clipboard::set_text(&text);
        }
        KeyCode::Char('v') if ctrl(&key) => {
            if let Some(text) = robotou_core::clipboard::get_text() {
                ed.insert_text(&text);
            }
        }
        KeyCode::Char(c) if !ctrl(&key) && !alt(&key) => ed.insert_char(c),
        KeyCode::Enter => ed.newline(),
        KeyCode::Tab => ed.tab(),
        KeyCode::Backspace => ed.backspace(),
        KeyCode::Delete => ed.delete(),
        KeyCode::Left if ctrl(&key) => ed.word_left(extend),
        KeyCode::Right if ctrl(&key) => ed.word_right(extend),
        KeyCode::Left => ed.move_left(extend),
        KeyCode::Right => ed.move_right(extend),
        KeyCode::Up => ed.move_vertical(-1, extend),
        KeyCode::Down => ed.move_vertical(1, extend),
        KeyCode::PageUp => ed.move_vertical(-(page as isize), extend),
        KeyCode::PageDown => ed.move_vertical(page as isize, extend),
        KeyCode::Home if ctrl(&key) => {
            let start = (0, 0);
            ed.move_to(start, extend);
        }
        KeyCode::End if ctrl(&key) => {
            let end = ed.end_of_text();
            ed.move_to(end, extend);
        }
        KeyCode::Home => ed.home(extend),
        KeyCode::End => ed.end(extend),
        _ => return false,
    }
    true
}

/// Grid keys: cell cursor, paging, the cell popup and copy.
fn grid_key(p: &mut SqlPane, key: KeyEvent, ctx: &mut Ctx) -> bool {
    let width = usize::from(p.regions.grid.width);
    let console = &mut p.consoles[p.active];
    let Some(grid) = console.active_grid_mut() else {
        return false;
    };
    let page = grid.view_rows.max(1) as isize;
    let last_row = grid.rows.len().saturating_sub(1);
    let last_col = grid.columns.len().saturating_sub(1);
    match key.code {
        KeyCode::Up => grid.step(-1, 0),
        KeyCode::Down => grid.step(1, 0),
        KeyCode::Left => grid.step(0, -1),
        KeyCode::Right => grid.step(0, 1),
        KeyCode::PageUp => grid.step(-page, 0),
        KeyCode::PageDown => grid.step(page, 0),
        KeyCode::Home if ctrl(&key) => grid.move_to(0, 0),
        KeyCode::Home => grid.move_to(grid.row, 0),
        KeyCode::End if ctrl(&key) => grid.move_to(last_row, last_col),
        KeyCode::End => grid.move_to(grid.row, last_col),
        KeyCode::Enter => {
            let title = format!(
                "{} · row {}",
                grid.columns
                    .get(grid.col)
                    .map_or(String::new(), |c| c.name.clone()),
                grid.row + 1
            );
            let text = match grid.cell(grid.row, grid.col) {
                Some(Value::Null) => "NULL".to_string(),
                Some(value) => value.display(),
                None => String::new(),
            };
            p.popup = Some(Popup::Cell { title, text });
            return true;
        }
        KeyCode::Char('y') if !ctrl(&key) => {
            let text = grid.cell_text(grid.row, grid.col);
            p.copy_text(text, "cell", ctx);
            return true;
        }
        KeyCode::Char('Y') => {
            let row = (0..grid.columns.len())
                .map(|c| grid.cell_text(grid.row, c))
                .collect::<Vec<_>>()
                .join("\t");
            p.copy_text(row, "row", ctx);
            return true;
        }
        _ => return false,
    }
    grid.follow(width);
    p.maybe_fetch();
    true
}

/// Tree keys: move, expand, collapse, act.
fn tree_key(p: &mut SqlPane, key: KeyEvent, ctx: &mut Ctx) -> bool {
    let count = p.tree_nodes().len();
    match key.code {
        KeyCode::Up => p.tree_cursor = p.tree_cursor.saturating_sub(1),
        KeyCode::Down => p.tree_cursor = (p.tree_cursor + 1).min(count.saturating_sub(1)),
        KeyCode::Enter | KeyCode::Char(' ') => {
            let index = p.tree_cursor;
            p.tree_activate(index, ctx);
        }
        KeyCode::Char('r') if key.modifiers.is_empty() => {
            p.command("sql.refresh", &[], ctx);
        }
        KeyCode::Right => {
            let index = p.tree_cursor;
            if let Some(super::tree::Node::Conn(ci)) = p.tree_nodes().get(index).cloned() {
                let name = p.conns[ci].entry.name.clone();
                if p.expanded.insert(name) {
                    p.start(ci);
                }
            }
        }
        KeyCode::Left => {
            let index = p.tree_cursor;
            if let Some(super::tree::Node::Conn(ci)) = p.tree_nodes().get(index).cloned() {
                p.expanded.remove(&p.conns[ci].entry.name.clone());
            }
        }
        _ => return false,
    }
    true
}

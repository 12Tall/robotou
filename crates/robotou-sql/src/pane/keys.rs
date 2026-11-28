//! Keys of the SQL pane. A popup or a confirmation takes every key first; then the pane's own
//! keys (run, save, commit, focus, interrupt); then the editor, the grid, the filter bar or the
//! tree, by focus.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::{Ctx, Handled};

use super::cells::READ_ONLY;
use super::complete::is_word;
use super::console::{Body, Line};
use super::grid::Grid;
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
        popup_key(p, key, ctx);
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
        Focus::Filter => filter_key(p, key, ctx),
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
    let editing = p.editing();
    let completing = p.consoles[p.active].complete.is_some();
    let done = |handled: bool| Some(if handled { Handled::Yes } else { Handled::No });
    match key.code {
        KeyCode::Esc if busy => {
            p.interrupt(ctx);
            done(true)
        }
        KeyCode::Esc if editing => {
            if let Some(grid) = p.consoles[p.active].active_grid_mut() {
                grid.cancel_edit();
            }
            done(true)
        }
        KeyCode::Esc if completing => {
            p.consoles[p.active].complete = None;
            done(true)
        }
        KeyCode::Esc if p.focus == Focus::Filter => {
            let ai = p.active;
            if let Some(view) = p.consoles[ai].data.as_mut() {
                view.revert_draft();
            }
            p.focus = Focus::Grid;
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
        KeyCode::Char('s') if ctrl(&key) => {
            p.command("sql.save", &[], ctx);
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
                p.consoles[p.active].note = Some(Line {
                    text: "cancelled".into(),
                    error: false,
                });
            }
        }
        KeyCode::Esc => {
            console.prompt = None;
            console.note = Some(Line {
                text: "cancelled".into(),
                error: false,
            });
        }
        _ => {}
    }
}

fn popup_key(p: &mut SqlPane, key: KeyEvent, ctx: &mut Ctx) {
    let Some(mut popup) = p.popup.take() else {
        return;
    };
    if matches!(popup, Popup::Save { .. }) && key.code == KeyCode::Enter {
        if let Popup::Save {
            console,
            tab,
            table,
            statements,
            ..
        } = popup
        {
            p.start_save(console, tab, table, statements, ctx);
        }
        return;
    }
    let mut keep = true;
    match (&mut popup, key.code) {
        (_, KeyCode::Esc) => keep = false,
        (Popup::Cell { .. }, KeyCode::Enter) => keep = false,
        (Popup::Save { scroll, .. }, KeyCode::Up) => *scroll = scroll.saturating_sub(1),
        (Popup::Save { scroll, .. }, KeyCode::Down) => *scroll += 1,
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

impl SqlPane {
    /// Whether the active grid has a cell being typed in.
    pub(super) fn editing(&self) -> bool {
        self.consoles[self.active]
            .results
            .get(self.consoles[self.active].active)
            .is_some_and(|t| matches!(&t.body, Body::Grid(g) if g.cell_edit.is_some()))
    }

    /// Runs `f` on the active grid. Returns whether it succeeded; a failure is shown in the
    /// status line. Edits are refused while the console runs.
    fn grid_act(&mut self, f: impl FnOnce(&mut Grid) -> Result<(), String>) -> bool {
        let ai = self.active;
        if self.consoles[ai].busy.is_some() {
            self.note_at(ai, "still running; Esc interrupts", true);
            return false;
        }
        let result = match self.consoles[ai].active_grid_mut() {
            Some(grid) => f(grid),
            None => return false,
        };
        match result {
            Ok(()) => true,
            Err(message) => {
                self.note_at(ai, message, true);
                false
            }
        }
    }

    /// Moves the grid cursor by `dr` and `dc`, keeps it in view and asks for rows near the end.
    fn grid_move(&mut self, dr: isize, dc: isize) {
        let width = usize::from(self.regions.grid.width);
        if let Some(grid) = self.consoles[self.active].active_grid_mut() {
            grid.step(dr, dc);
            grid.follow(width);
        }
        self.maybe_fetch();
    }

    /// Shows that the active grid cannot be edited.
    fn hint_read_only(&mut self) {
        let ai = self.active;
        self.note_at(ai, READ_ONLY, true);
    }
}

/// Editor keys. Returns false for keys the editor does not use.
fn editor_key(p: &mut SqlPane, key: KeyEvent) -> bool {
    let popup_open = p.consoles[p.active].complete.is_some();
    if popup_open {
        match key.code {
            KeyCode::Up => {
                p.complete_move(-1);
                return true;
            }
            KeyCode::Down => {
                p.complete_move(1);
                return true;
            }
            KeyCode::Enter | KeyCode::Tab if !ctrl(&key) && !alt(&key) => {
                p.complete_accept();
                return true;
            }
            _ => {}
        }
    }
    let typed_word =
        matches!(key.code, KeyCode::Char(c) if !ctrl(&key) && !alt(&key) && is_word(c));
    let typed_dot = key.code == KeyCode::Char('.') && !ctrl(&key) && !alt(&key);
    let backspace = key.code == KeyCode::Backspace;
    let ctrl_space = key.code == KeyCode::Char(' ') && ctrl(&key);
    if popup_open && !typed_word && !typed_dot && !backspace && !ctrl_space {
        p.consoles[p.active].complete = None;
    }
    let page = usize::from(p.regions.editor.height.max(2)) - 1;
    let ed = &mut p.consoles[p.active].editor;
    let extend = shift(&key);
    match key.code {
        KeyCode::Char(' ') if ctrl(&key) => {}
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
    // Completion follows the text: a word char or a dot opens it, Backspace refilters it.
    if ctrl_space || typed_dot {
        p.complete_open();
    } else if typed_word {
        if popup_open {
            p.complete_refilter();
        } else {
            p.complete_open();
        }
    } else if backspace && popup_open {
        p.complete_refilter();
    }
    true
}

/// Grid keys: cell cursor, editing, rows, paging, the cell popup and copy.
fn grid_key(p: &mut SqlPane, key: KeyEvent, ctx: &mut Ctx) -> bool {
    let ai = p.active;
    if let Some(doc) = p.consoles[ai].active_doc_mut() {
        return doc_key(doc, &key);
    }
    let Some(grid) = p.consoles[ai].active_grid_mut() else {
        return false;
    };
    if grid.on_header {
        return header_key(p, key, ctx);
    }
    if grid.cell_edit.is_some() {
        return edit_key(p, key);
    }
    let editable = grid.editable();
    let last_row = grid.row_count().saturating_sub(1);
    let page = grid.view_rows.max(1) as isize;
    let is_data = p.consoles[ai].data.is_some();
    let grid = p.consoles[ai].active_grid_mut().expect("checked above");
    match key.code {
        KeyCode::Up if grid.row == 0 && is_data => {
            grid.on_header = true;
            return true;
        }
        KeyCode::Up => grid.step(-1, 0),
        KeyCode::Down => grid.step(1, 0),
        KeyCode::Left => grid.step(0, -1),
        KeyCode::Right => grid.step(0, 1),
        KeyCode::PageUp if grid.row == 0 && is_data => {
            p.data_page(ai, false, ctx);
            return true;
        }
        KeyCode::PageUp => grid.step(-page, 0),
        KeyCode::PageDown if grid.row >= last_row && is_data => {
            p.data_page(ai, true, ctx);
            return true;
        }
        KeyCode::PageDown => grid.step(page, 0),
        KeyCode::Home if ctrl(&key) => grid.move_to(0, 0),
        KeyCode::Home => {
            let row = grid.row;
            grid.move_to(row, 0);
        }
        KeyCode::End if ctrl(&key) => {
            let col = grid.columns.len().saturating_sub(1);
            grid.move_to(last_row, col);
        }
        KeyCode::End => {
            let row = grid.row;
            let col = grid.columns.len().saturating_sub(1);
            grid.move_to(row, col);
        }
        KeyCode::Enter if editable => {
            p.grid_act(|g| g.start_edit(None));
            return true;
        }
        KeyCode::F(2) => {
            if editable {
                p.grid_act(|g| g.start_edit(None));
            } else {
                p.hint_read_only();
            }
            return true;
        }
        KeyCode::Insert | KeyCode::Char('+') if !ctrl(&key) => {
            if editable {
                p.grid_act(|g| {
                    g.add_row();
                    Ok(())
                });
                p.grid_move(0, 0);
            } else {
                p.hint_read_only();
            }
            return true;
        }
        KeyCode::Delete => {
            if editable {
                let ai = p.active;
                if let Some(message) = p.grid_toggle_delete() {
                    p.note_at(ai, message, false);
                }
            } else {
                p.hint_read_only();
            }
            return true;
        }
        KeyCode::Char('n' | 'N') if ctrl(&key) && shift(&key) => {
            if editable {
                p.grid_act(|g| g.null_and_commit());
            } else {
                p.hint_read_only();
            }
            return true;
        }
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
        KeyCode::Char('y') if !ctrl(&key) && !editable => {
            let text = grid.cell_text(grid.row, grid.col);
            p.copy_text(text, "cell", ctx);
            return true;
        }
        KeyCode::Char('Y') if !editable => {
            let row = (0..grid.columns.len())
                .map(|c| grid.cell_text(grid.row, c))
                .collect::<Vec<_>>()
                .join("\t");
            p.copy_text(row, "row", ctx);
            return true;
        }
        KeyCode::Char(c) if !ctrl(&key) && !alt(&key) => {
            if editable {
                p.grid_act(|g| g.start_edit(Some(c)));
            } else {
                p.hint_read_only();
            }
            return true;
        }
        _ => return false,
    }
    let width = usize::from(p.regions.grid.width);
    if let Some(grid) = p.consoles[ai].active_grid_mut() {
        grid.follow(width);
    }
    p.maybe_fetch();
    true
}

/// Keys while a cell is typed in: text, cursor, commit and move, NULL.
fn edit_key(p: &mut SqlPane, key: KeyEvent) -> bool {
    match key.code {
        KeyCode::Char(c) if !ctrl(&key) && !alt(&key) => {
            p.grid_act(|g| {
                g.edit_insert(c);
                Ok(())
            });
        }
        KeyCode::Backspace | KeyCode::Delete => {
            let forward = key.code == KeyCode::Delete;
            p.grid_act(|g| {
                g.edit_delete(forward);
                Ok(())
            });
        }
        KeyCode::Left | KeyCode::Right => {
            let delta: isize = if key.code == KeyCode::Left { -1 } else { 1 };
            p.grid_act(|g| {
                let at = g.cell_edit.as_ref().map_or(0, |e| e.cursor) as isize + delta;
                g.edit_move(Some(at));
                Ok(())
            });
        }
        KeyCode::Home => {
            p.grid_act(|g| {
                g.edit_move(Some(0));
                Ok(())
            });
        }
        KeyCode::End => {
            p.grid_act(|g| {
                g.edit_move(None);
                Ok(())
            });
        }
        KeyCode::Enter if !alt(&key) => {
            if p.grid_act(Grid::commit_edit) {
                p.grid_move(1, 0);
            }
        }
        KeyCode::Tab => {
            if p.grid_act(Grid::commit_edit) {
                p.grid_move(0, 1);
            }
        }
        KeyCode::Char('n' | 'N') if ctrl(&key) && shift(&key) => {
            if p.grid_act(Grid::null_and_commit) {
                p.grid_move(1, 0);
            }
        }
        _ => return false,
    }
    true
}

impl SqlPane {
    /// Toggles the deletion of the row under the cursor; returns the message to show.
    fn grid_toggle_delete(&mut self) -> Option<String> {
        let ai = self.active;
        if self.consoles[ai].busy.is_some() {
            self.note_at(ai, "still running; Esc interrupts", true);
            return None;
        }
        let mut message = None;
        let ok = self.grid_act(|g| {
            message = Some(g.toggle_delete()?.to_string());
            Ok(())
        });
        if ok {
            self.grid_move(0, 0);
        }
        message
    }
}

/// Keys on the header row of a data view: sort the column under the cursor.
fn header_key(p: &mut SqlPane, key: KeyEvent, ctx: &mut Ctx) -> bool {
    let ai = p.active;
    let is_data = p.consoles[ai].data.is_some();
    match key.code {
        KeyCode::Down | KeyCode::Esc => {
            if let Some(grid) = p.consoles[ai].active_grid_mut() {
                grid.on_header = false;
            }
        }
        KeyCode::Left | KeyCode::Right => {
            let delta = if key.code == KeyCode::Left { -1 } else { 1 };
            if let Some(grid) = p.consoles[ai].active_grid_mut() {
                grid.step(0, delta);
            }
        }
        KeyCode::Char('s') | KeyCode::Enter if is_data => {
            let col = p.consoles[ai].active_grid_mut().map_or(0, |g| g.col);
            p.data_sort(ai, col, ctx);
        }
        _ => return false,
    }
    true
}

/// Keys of the filter bar: type the WHERE text, Enter applies it.
fn filter_key(p: &mut SqlPane, key: KeyEvent, ctx: &mut Ctx) -> bool {
    let ai = p.active;
    // A hand-written query switches the filter off: its keys go to the grid instead.
    if p.data_is_custom(ai) {
        p.focus = Focus::Grid;
        return grid_key(p, key, ctx);
    }
    match key.code {
        KeyCode::Char(c) if !ctrl(&key) && !alt(&key) => {
            if let Some(view) = p.consoles[ai].data.as_mut() {
                view.draft.push(c);
            }
        }
        KeyCode::Backspace => {
            if let Some(view) = p.consoles[ai].data.as_mut() {
                view.draft.pop();
            }
        }
        KeyCode::Enter => {
            p.focus = Focus::Grid;
            p.data_apply_filter(ai, ctx);
        }
        _ => return false,
    }
    true
}

/// Keys of a structure document: scrolling.
fn doc_key(doc: &mut super::console::Doc, key: &KeyEvent) -> bool {
    let last = doc.lines.len().saturating_sub(1);
    match key.code {
        KeyCode::Up => doc.top = doc.top.saturating_sub(1),
        KeyCode::Down => doc.top = (doc.top + 1).min(last),
        KeyCode::PageUp => doc.top = doc.top.saturating_sub(10),
        KeyCode::PageDown => doc.top = (doc.top + 10).min(last),
        KeyCode::Home => doc.top = 0,
        KeyCode::End => doc.top = last,
        _ => return false,
    }
    true
}

/// Tree keys: move, expand, collapse, act. Enter on a table opens its data view; `s` opens its
/// structure.
fn tree_key(p: &mut SqlPane, key: KeyEvent, ctx: &mut Ctx) -> bool {
    let count = p.tree_nodes().len();
    match key.code {
        KeyCode::Up => p.tree_cursor = p.tree_cursor.saturating_sub(1),
        KeyCode::Down => p.tree_cursor = (p.tree_cursor + 1).min(count.saturating_sub(1)),
        KeyCode::Enter => {
            let index = p.tree_cursor;
            if !p.tree_open_table(index, false, ctx) {
                p.tree_activate(index, ctx);
            }
        }
        KeyCode::Char(' ') => {
            let index = p.tree_cursor;
            p.tree_activate(index, ctx);
        }
        KeyCode::Char('s') if key.modifiers.is_empty() => {
            let index = p.tree_cursor;
            p.tree_open_table(index, true, ctx);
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

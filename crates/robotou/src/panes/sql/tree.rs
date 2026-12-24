//! The tree on the left of the SQL pane: the open databases, their tables and views, and each
//! table's columns with their keys. Ported from draft PR #8 (`pane/tree.rs`). The rows are
//! built from the connections on every use, so the selection is an index into them.

use robotou_core::t;
use std::path::PathBuf;

use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent},
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Paragraph, Widget},
};
use robotou_core::i18n::tr;
use robotou_core::{Ctx, Pane};
use robotou_sql::connections::Connections;

use super::{wizard, Conn, SqlPane};

/// One row of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Node {
    /// A database, by its place in the list.
    Conn(usize),
    /// A table or view: database, table.
    Table(usize, usize),
    /// A column: database, table, column.
    Column(usize, usize, usize),
    /// A line under a database that is not open.
    Note(usize, &'static str),
    /// A database saved in `connections.toml` and not in the list: its entry.
    Saved(usize),
    /// `+ new connection`.
    Add,
}

impl Node {
    fn depth(&self) -> usize {
        match self {
            Self::Conn(_) | Self::Saved(_) | Self::Add => 0,
            Self::Table(..) | Self::Note(..) => 1,
            Self::Column(..) => 2,
        }
    }
}

/// What is unfolded: databases by path, tables by database path and name.
#[derive(Debug, Default)]
pub(super) struct Tree {
    pub(super) open: bool,
    pub(super) focus: bool,
    pub(super) selected: usize,
    top: usize,
    pub(super) sticky: robotou_core::StickyRows,
    expanded: Vec<PathBuf>,
    tables: Vec<(PathBuf, String)>,
    /// Where it was drawn, relative to the pane, for clicks.
    pub(super) area: Rect,
}

impl Tree {
    pub(super) fn set_first_row(&mut self, first: usize, nodes: &[Node]) {
        self.top = robotou_core::StickyRows::scroll(
            first,
            self.area.height.into(),
            nodes.len(),
            &mut self.selected,
            |i| nodes[i].depth(),
        );
    }

    pub(super) fn new() -> Self {
        Self {
            open: true,
            ..Self::default()
        }
    }

    fn conn_open(&self, conn: &Conn) -> bool {
        conn.path
            .as_ref()
            .is_some_and(|p| self.expanded.contains(p))
    }

    fn table_open(&self, conn: &Conn, table: &str) -> bool {
        conn.path
            .as_ref()
            .is_some_and(|p| self.tables.iter().any(|(tp, t)| tp == p && t == table))
    }

    /// Unfolds a database (`open`) or folds it.
    pub(super) fn set_conn(&mut self, conn: &Conn, open: bool) {
        let Some(path) = &conn.path else {
            return;
        };
        self.expanded.retain(|p| p != path);
        if open {
            self.expanded.push(path.clone());
        }
    }

    fn set_table(&mut self, conn: &Conn, table: &str, open: bool) {
        let Some(path) = &conn.path else {
            return;
        };
        self.tables.retain(|(p, t)| !(p == path && t == table));
        if open {
            self.tables.push((path.clone(), table.to_string()));
        }
    }

    /// The rows shown, in order.
    pub(super) fn nodes(&self, conns: &[Conn], saved: &Connections) -> Vec<Node> {
        let mut out = Vec::new();
        for (ci, conn) in conns.iter().enumerate() {
            if conn.path.is_none() {
                continue;
            }
            out.push(Node::Conn(ci));
            if !self.conn_open(conn) {
                continue;
            }
            if conn.opening {
                out.push(Node::Note(ci, tr("opening…")));
            } else if !conn.connected && !conn.mirrored {
                out.push(Node::Note(ci, tr("closed: Enter opens it")));
            } else if conn.schema.tables.is_empty() {
                out.push(Node::Note(
                    ci,
                    if conn.schema_read {
                        tr("no tables")
                    } else {
                        tr("reading schema…")
                    },
                ));
            }
            for (ti, table) in conn.schema.tables.iter().enumerate() {
                if !conn.connected && !conn.mirrored {
                    break;
                }
                out.push(Node::Table(ci, ti));
                if self.table_open(conn, &table.name) {
                    out.extend((0..table.columns.len()).map(|k| Node::Column(ci, ti, k)));
                }
            }
        }
        for (i, entry) in saved.databases.iter().enumerate() {
            if !conns.iter().any(|c| c.path.as_ref() == Some(&entry.path)) {
                out.push(Node::Saved(i));
            }
        }
        out.push(Node::Add);
        out
    }
}

/// The text of a row, and whether it stands out (the active database).
fn row_text(
    conns: &[Conn],
    saved: &Connections,
    tree: &Tree,
    node: &Node,
    active: usize,
) -> (String, Style) {
    let plain = Style::default();
    match node {
        Node::Conn(i) => {
            let conn = &conns[*i];
            let state = if conn.opening {
                "…"
            } else if conn.connected || conn.mirrored {
                "●"
            } else {
                "○"
            };
            let mut text = format!(
                "{} {state} {}",
                if tree.conn_open(conn) { "▾" } else { "▸" },
                conn.name()
            );
            if conn.mode == robotou_sql::OpenMode::ReadWrite {
                text.push_str(" [W]");
            }
            if conn.tx_open {
                text.push_str(" tx");
            }
            let mut style = match wizard::color(conn.color.as_deref()) {
                Some(color) => plain.fg(color),
                None if *i == active => plain.fg(Color::Cyan),
                None => plain,
            };
            if *i == active {
                style = style.add_modifier(Modifier::BOLD);
            }
            (text, style)
        }
        Node::Table(c, t) => {
            let table = &conns[*c].schema.tables[*t];
            let mark = if table.columns.is_empty() {
                " "
            } else if tree.table_open(&conns[*c], &table.name) {
                "▾"
            } else {
                "▸"
            };
            let kind = if table.view {
                format!(" ({})", tr("view"))
            } else {
                String::new()
            };
            (format!("  {mark} {}{kind}", table.name), plain)
        }
        Node::Column(c, t, k) => {
            let column = &conns[*c].schema.tables[*t].columns[*k];
            let mut text = format!("      {}", column.name);
            if !column.decl.is_empty() {
                text.push_str(&format!(" {}", column.decl));
            }
            if column.pk > 0 {
                text.push_str(" 🔑");
            }
            if column.indexed {
                text.push_str(" ⚡");
            }
            if let Some(target) = &column.references {
                text.push_str(&format!(" → {target}"));
            }
            (text, plain.fg(Color::Gray))
        }
        Node::Note(_, note) => (format!("    {note}"), plain.fg(Color::DarkGray)),
        Node::Saved(i) => {
            let entry = &saved.databases[*i];
            let style = wizard::color(entry.color.as_deref()).map_or(plain, |c| plain.fg(c));
            (format!("▸ ○ {}", entry.name), style)
        }
        Node::Add => (
            format!("+ {}", tr("new connection")),
            plain.fg(Color::DarkGray),
        ),
    }
}

impl SqlPane {
    pub(super) fn draw_tree(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        let nodes = self.tree.nodes(&self.conns, &self.saved);
        let height = usize::from(area.height);
        let scroll_area = Rect {
            width: area.width.saturating_sub(u16::from(!self.panel)),
            ..area
        };
        let position = robotou_core::ScrollPosition::new(nodes.len(), height, self.tree.top);
        let content =
            robotou_core::scrollbar::content_area(scroll_area, position.total > position.shown);
        self.tree.selected = self.tree.selected.min(nodes.len().saturating_sub(1));
        self.tree.sticky = robotou_core::StickyRows::follow(
            &mut self.tree.top,
            height,
            nodes.len(),
            self.tree.selected,
            |i| nodes[i].depth(),
        );
        // The panel has no draft beside its tree, so no line between them.
        let text_width = content.width;
        for slot in 0..height.min(nodes.len().saturating_sub(self.tree.top)) {
            let row = self.tree.sticky.source(self.tree.top, slot);
            let node = &nodes[row];
            let (mut text, mut style) =
                row_text(&self.conns, &self.saved, &self.tree, node, self.active);
            let y = area.y + slot as u16;
            style = self.tree.sticky.style(slot, style);
            let desktop = robotou_core::graphics::cell_size().is_some();
            if row == self.tree.selected && self.tree.focus && focused {
                style = style.bg(if desktop {
                    Color::Rgb(34, 60, 83)
                } else {
                    Color::DarkGray
                });
            }
            if desktop && text_width >= 10 {
                let icon = match node {
                    Node::Conn(_) => Some(("⛁", Color::Cyan)),
                    Node::Table(_, _) => Some(("▦", Color::Blue)),
                    _ => None,
                };
                if let Some((symbol, color)) = icon {
                    // Keep the disclosure triangle and connection status in their original cells.
                    if let Some((at, _)) = text.char_indices().nth(4) {
                        text.insert_str(at, "  ");
                        text.insert_str(at, symbol);
                        robotou_core::graphics::icon(content.x + 4, y, symbol, color);
                    }
                }
            }
            Paragraph::new(text)
                .style(style)
                .render(Rect::new(content.x, y, text_width, 1), buf);
        }
        // A line between the tree and the draft.
        for y in (area.y..area.bottom()).filter(|_| !self.panel) {
            buf[(area.right().saturating_sub(1), y)]
                .set_symbol("│")
                .set_style(Style::default().fg(Color::DarkGray));
        }
        if let Some(region) = robotou_core::scrollbar::draw(
            scroll_area,
            robotou_core::ScrollPosition::new(nodes.len(), height, self.tree.top),
            robotou_core::ScrollbarPart::SqlTree,
            self.tree_content.get(),
            focused && self.tree.focus,
            buf,
        ) {
            scrollbars.push(region);
        }
    }

    /// A key while the tree has the focus. Returns false for keys it leaves alone.
    pub(super) fn tree_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> bool {
        if key.code != KeyCode::Delete {
            self.forget_armed = None;
        }
        let nodes = self.tree.nodes(&self.conns, &self.saved);
        let last = nodes.len().saturating_sub(1);
        let node = nodes.get(self.tree.selected).cloned();
        let page = usize::from(self.tree.area.height.max(1));
        match key.code {
            KeyCode::Up => self.tree.selected = self.tree.selected.saturating_sub(1),
            KeyCode::Down => self.tree.selected = (self.tree.selected + 1).min(last),
            KeyCode::PageUp => self.tree.selected = self.tree.selected.saturating_sub(page),
            KeyCode::PageDown => self.tree.selected = (self.tree.selected + page).min(last),
            KeyCode::Home => self.tree.selected = 0,
            KeyCode::End => self.tree.selected = last,
            KeyCode::Right => {
                if let Some(node) = node {
                    self.unfold(&node, true, ctx);
                }
            }
            KeyCode::Left => match node {
                Some(Node::Conn(c)) => self.tree.set_conn(&self.conns[c], false),
                Some(Node::Table(c, t)) if self.table_unfolded(c, t) => {
                    let name = self.conns[c].schema.tables[t].name.clone();
                    self.tree.set_table(&self.conns[c], &name, false);
                }
                // Up to the parent row.
                Some(node) => {
                    if let Some(parent) = nodes[..self.tree.selected]
                        .iter()
                        .rposition(|n| is_parent(n, &node))
                    {
                        self.tree.selected = parent;
                    }
                }
                None => {}
            },
            KeyCode::Enter => {
                if let Some(node) = node {
                    let result = self.activate(&node, ctx);
                    self.report(result, ctx);
                }
            }
            // The db panel: n a new connection (in a console), r the tables again, Delete
            // forgets a saved connection after asking once.
            KeyCode::Char('n') if self.panel => {
                ctx.run("sql.open_console", vec!["--new".to_string()]);
            }
            KeyCode::F(5) if self.panel => {
                let c = match node {
                    Some(Node::Conn(c) | Node::Table(c, _) | Node::Column(c, _, _)) => Some(c),
                    _ => None,
                };
                let result = match c {
                    Some(c) if self.conns[c].worker.is_none() => {
                        self.use_command(&(c + 1).to_string())
                    }
                    Some(c) => self.switch(c).and_then(|()| self.tables()),
                    None => Err(anyhow::anyhow!(t!("choose an open database first"))),
                };
                self.report(result, ctx);
            }
            KeyCode::Delete if self.panel => {
                let name = match node {
                    Some(Node::Saved(i)) => self.saved.databases.get(i).map(|e| e.name.clone()),
                    Some(Node::Conn(c)) => self.conns[c]
                        .path
                        .as_ref()
                        .and_then(|p| self.saved.for_path(p))
                        .map(|e| e.name.clone()),
                    _ => None,
                };
                let result = match name {
                    None => Err(anyhow::anyhow!(t!(
                        "only a saved connection can be removed here"
                    ))),
                    Some(name) if self.forget_armed.as_deref() == Some(name.as_str()) => {
                        self.forget_armed = None;
                        self.forget_connection(&name)
                    }
                    Some(name) => {
                        self.message = t!(
                            "Delete again removes {name} from connections.toml; the file is untouched.",
                            name
                        );
                        ctx.notify(self.message.clone());
                        self.forget_armed = Some(name);
                        Ok(())
                    }
                };
                self.report(result, ctx);
            }
            // In the db panel the rows open in a console, as with Enter.
            KeyCode::Char('v') if self.panel => {
                if let Some(node) = node {
                    let result = self.activate(&node, ctx);
                    self.report(result, ctx);
                }
            }
            KeyCode::Char('v') => {
                if let Some(Node::Table(c, t)) = node {
                    let name = self.conns[c].schema.tables[t].name.clone();
                    let result = self.switch(c).and_then(|()| self.open_data(&name));
                    self.report(result, ctx);
                }
            }
            _ => return false,
        }
        true
    }

    fn table_unfolded(&self, c: usize, t: usize) -> bool {
        let conn = &self.conns[c];
        self.tree.table_open(conn, &conn.schema.tables[t].name)
    }

    /// Right on a row, or a click on its marker: unfolds (`open`) or folds it. A closed
    /// database is opened.
    fn unfold(&mut self, node: &Node, open: bool, ctx: &mut Ctx) {
        match *node {
            Node::Conn(c) => {
                self.tree.set_conn(&self.conns[c], open);
                if open && !self.conns[c].mirrored && self.conns[c].worker.is_none() {
                    let result = self.use_command(&(c + 1).to_string());
                    self.report(result, ctx);
                }
            }
            Node::Table(c, t) => {
                let name = self.conns[c].schema.tables[t].name.clone();
                self.tree.set_table(&self.conns[c], &name, open);
            }
            Node::Saved(i) if open => {
                let result = self.open_saved(i);
                self.report(result, ctx);
            }
            _ => {}
        }
    }

    /// Opens saved entry `i` beside the open databases.
    fn open_saved(&mut self, i: usize) -> anyhow::Result<()> {
        let path = self.saved.databases[i].path.clone();
        self.open_database(path, false)
    }

    /// Enter on a row: a database becomes the active one (opened if closed); a table shows its
    /// structure; a column goes into the draft; `+` asks for a path.
    fn activate(&mut self, node: &Node, ctx: &mut Ctx) -> anyhow::Result<()> {
        // In the db panel, tables and databases open as consoles in the main area.
        if self.panel {
            let path = |c: usize| {
                self.conns[c]
                    .path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            };
            match *node {
                Node::Table(c, t) | Node::Column(c, t, _) => {
                    if let Some(path) = path(c) {
                        let table = self.conns[c].schema.tables[t].name.clone();
                        ctx.run("sql.open_console", vec![path, table]);
                    }
                    return Ok(());
                }
                Node::Conn(c) | Node::Note(c, _) => {
                    if let Some(path) = path(c) {
                        ctx.run("sql.open_console", vec![path]);
                    }
                    return Ok(());
                }
                Node::Add => {
                    ctx.run("sql.open_console", vec!["--new".into()]);
                    return Ok(());
                }
                Node::Saved(_) => {}
            }
        }
        match *node {
            Node::Conn(c) => {
                self.tree.set_conn(&self.conns[c], true);
                self.use_command(&(c + 1).to_string())
            }
            Node::Table(c, t) => {
                let name = self.conns[c].schema.tables[t].name.clone();
                self.switch(c)?;
                self.structure(&name)
            }
            Node::Column(c, t, k) => {
                let name = self.conns[c].schema.tables[t].columns[k].name.clone();
                self.editor.run_command(
                    "editor.insert_text",
                    &[robotou_sql::complete::ident(&name)],
                    ctx,
                );
                self.tree.focus = false;
                self.results_focus = false;
                Ok(())
            }
            Node::Note(c, _) => self.use_command(&(c + 1).to_string()),
            Node::Saved(i) => self.open_saved(i),
            Node::Add => self.new_connection(),
        }
    }

    pub(super) fn tree_select_for_menu(&mut self, row: usize) {
        let index = self.tree.sticky.source(self.tree.top, row);
        self.tree.focus = true;
        self.results_focus = false;
        if index < self.tree.nodes(&self.conns, &self.saved).len() {
            self.tree.selected = index;
        }
    }

    /// A click in the tree (`row` from its top): selects the row; a second click on the
    /// selected database or table folds or unfolds it.
    pub(super) fn tree_click(&mut self, row: usize, ctx: &mut Ctx) {
        let nodes = self.tree.nodes(&self.conns, &self.saved);
        let index = self.tree.sticky.source(self.tree.top, row);
        let Some(node) = nodes.get(index).cloned() else {
            return;
        };
        let again = index == self.tree.selected && self.tree.focus;
        self.tree.focus = true;
        self.tree.selected = index;
        if !again || self.tree.sticky.pinned(row) {
            return;
        }
        let open = match node {
            Node::Conn(c) => !self.tree.conn_open(&self.conns[c]),
            Node::Table(c, t) => !self.table_unfolded(c, t),
            _ => {
                let result = self.activate(&node, ctx);
                self.report(result, ctx);
                return;
            }
        };
        self.unfold(&node, open, ctx);
    }
}

/// Whether `parent` is the row a child `node` hangs from.
fn is_parent(parent: &Node, node: &Node) -> bool {
    match (parent, node) {
        (Node::Conn(c), Node::Table(nc, _) | Node::Note(nc, _)) => c == nc,
        (Node::Table(c, t), Node::Column(nc, nt, _)) => c == nc && t == nt,
        _ => false,
    }
}

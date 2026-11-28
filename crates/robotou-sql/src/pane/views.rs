//! Opening a table as a data view or a structure view, and the actions of a data view: the
//! filter, the sort, the paging and the return from a custom query.

use robotou_core::Ctx;

use super::console::{Body, Console, Doc, ResultTab, Work};
use super::dataview::DataView;
use super::structure;
use super::tree::Node;
use super::{Focus, SqlPane};

impl SqlPane {
    /// Opens the data view of `table` on the connection of the active console.
    pub(super) fn open_data_for_active(&mut self, table: &str, ctx: &mut Ctx) {
        let conn = self.consoles[self.active].conn.clone();
        self.open_data(&conn, table, ctx);
    }

    /// Opens the structure view of `table` on the connection of the active console.
    pub(super) fn open_structure_for_active(&mut self, table: &str, ctx: &mut Ctx) {
        let conn = self.consoles[self.active].conn.clone();
        self.open_structure(&conn, table, ctx);
    }

    /// Opens a console on `conn` that shows `table` a page at a time, and runs its first page.
    /// The table name is taken from the schema when it is there, so the case matches.
    pub(super) fn open_data(&mut self, conn: &str, table: &str, ctx: &mut Ctx) {
        let Some(ci) = self.conn_index(conn) else {
            ctx.notify("no connection: /connect <url or path>, or /demo");
            return;
        };
        let name = match self.conns[ci].schema.as_ref() {
            Some(schema) => match schema.table(table) {
                Some(t) => t.name.clone(),
                None => {
                    ctx.notify(format!("no table named {table}"));
                    return;
                }
            },
            None => table.to_string(),
        };
        let view = DataView::new(&name);
        let sql = view.generated.clone();
        let id = self.new_id();
        let mut console = Console::new(id, conn, &sql, (0, 0));
        console.title = Some(name);
        console.data = Some(view);
        self.consoles.push(console);
        self.active = self.consoles.len() - 1;
        self.focus = Focus::Grid;
        let ai = self.active;
        self.start_work_at(ai, Work::Statement(sql), false, ctx);
    }

    /// Opens a console on `conn` with the structure of `table` as a scrollable document.
    pub(super) fn open_structure(&mut self, conn: &str, table: &str, ctx: &mut Ctx) {
        let Some(ci) = self.conn_index(conn) else {
            ctx.notify("no connection: /connect <url or path>, or /demo");
            return;
        };
        let lines = match self.conns[ci].schema.as_ref() {
            Some(schema) => match schema.table(table) {
                Some(t) => structure::lines(schema, t),
                None => {
                    ctx.notify(format!("no table named {table}"));
                    return;
                }
            },
            None => {
                ctx.notify("the schema is still loading; try again");
                return;
            }
        };
        let name = self.conns[ci]
            .schema
            .as_ref()
            .and_then(|s| s.table(table))
            .map_or(table.to_string(), |t| t.name.clone());
        let id = self.new_id();
        let mut console = Console::new(id, conn, "", (0, 0));
        console.title = Some(format!("structure · {name}"));
        let tab = self.new_id();
        console.results.push(ResultTab {
            id: tab,
            title: "structure".into(),
            body: Body::Doc(Doc { lines, top: 0 }),
        });
        self.consoles.push(console);
        self.active = self.consoles.len() - 1;
        self.focus = Focus::Grid;
    }

    /// Tree row `index` is a table: opens its data view, or its structure when `structure`.
    /// Returns false when the row is not a table.
    pub(super) fn tree_open_table(&mut self, index: usize, structure: bool, ctx: &mut Ctx) -> bool {
        let nodes = self.tree_nodes();
        let Some(Node::Table(ci, ti)) = nodes.get(index).cloned() else {
            return false;
        };
        let conn = self.conns[ci].entry.name.clone();
        let table = self.table_name(ci, ti);
        if structure {
            self.open_structure(&conn, &table, ctx);
        } else {
            self.open_data(&conn, &table, ctx);
        }
        true
    }

    /// Writes the data view's SQL into the editor of console `ai` and runs it.
    pub(super) fn data_run(&mut self, ai: usize, ctx: &mut Ctx) {
        let Some(view) = self.consoles[ai].data.as_mut() else {
            return;
        };
        view.refresh();
        let sql = view.generated.clone();
        self.consoles[ai].set_text(&sql);
        self.start_work_at(ai, Work::Statement(sql), false, ctx);
    }

    /// Applies the typed filter of the data view of console `ai`.
    pub(super) fn data_apply_filter(&mut self, ai: usize, ctx: &mut Ctx) {
        if let Some(view) = self.consoles[ai].data.as_mut() {
            view.apply_filter();
        }
        self.data_run(ai, ctx);
    }

    /// Sorts the data view of console `ai` by grid column `col` (cycling asc, desc, none).
    pub(super) fn data_sort(&mut self, ai: usize, col: usize, ctx: &mut Ctx) {
        let column = self.consoles[ai]
            .last_grid()
            .and_then(|g| g.columns.get(col))
            .map(|c| c.name.clone());
        let Some(column) = column else {
            return;
        };
        if let Some(view) = self.consoles[ai].data.as_mut() {
            view.cycle_sort(&column);
        }
        self.data_run(ai, ctx);
    }

    /// Moves the data view of console `ai` one page back (`forward` false) or forward. Forward
    /// moves only when the current page was full.
    pub(super) fn data_page(&mut self, ai: usize, forward: bool, ctx: &mut Ctx) {
        let full = self.consoles[ai]
            .last_grid()
            .is_some_and(|g| !g.done || g.rows.len() >= self.data_size(ai));
        let Some(view) = self.consoles[ai].data.as_mut() else {
            return;
        };
        if forward {
            if !full {
                return;
            }
            view.next_page(true);
        } else {
            view.prev_page();
        }
        self.data_run(ai, ctx);
    }

    /// Changes the page size of the data view of console `ai`.
    pub(super) fn data_cycle_size(&mut self, ai: usize, ctx: &mut Ctx) {
        if let Some(view) = self.consoles[ai].data.as_mut() {
            view.cycle_size();
        }
        self.data_run(ai, ctx);
    }

    /// Rows per page of the data view of console `ai` (0 when it is not a data view).
    fn data_size(&self, ai: usize) -> usize {
        self.consoles[ai].data.as_ref().map_or(0, |v| v.size)
    }

    /// Whether console `ai` is a data view whose editor holds something else than the SELECT it
    /// generates.
    pub(super) fn data_is_custom(&self, ai: usize) -> bool {
        let console = &self.consoles[ai];
        match &console.data {
            Some(view) => view.is_custom(&console.editor.rope.to_string()),
            None => false,
        }
    }
}

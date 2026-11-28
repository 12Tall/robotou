//! Saving grid edits. Ctrl+S builds the statements from the pending changes and asks for a
//! confirmation. A save runs as one batch inside a savepoint in the current transaction (the
//! transaction is begun first when none is open). A failed save rolls back to the savepoint, so
//! the transaction keeps what it had and the edits stay pending. After a successful save the
//! console that showed the table and every other console on the connection that read it run
//! their query again, one at a time.

use std::time::Instant;

use robotou_core::Ctx;

use super::conn::Pending;
use super::console::{Body, Work};
use super::dataview::references_table;
use super::{Popup, SqlPane};
use crate::worker::{DbReply, JobKind};

/// Name of the savepoint a save runs in.
pub const SAVEPOINT: &str = "robotou_save";

impl SqlPane {
    /// Ctrl+S: the statements that save the active grid's pending changes, shown for
    /// confirmation.
    pub(super) fn request_save(&mut self, ctx: &mut Ctx) {
        let ai = self.active;
        if self.consoles[ai].busy.is_some() {
            ctx.notify("still running; Esc interrupts");
            return;
        }
        match self.prepare_save(ai) {
            Err(message) => self.note_at(ai, message, true),
            Ok(None) => ctx.notify("nothing to save: edit a cell, Del a row or + a row first"),
            Ok(Some((tab, table, statements))) => {
                self.popup = Some(Popup::Save {
                    console: self.consoles[ai].id,
                    tab,
                    table,
                    statements,
                    scroll: 0,
                });
            }
        }
    }

    /// Commits the cell being typed in and collects the statements of the active grid:
    /// `(tab id, table, statements)`. `None` when nothing is pending.
    fn prepare_save(&mut self, ai: usize) -> Result<Option<(u64, String, Vec<String>)>, String> {
        let console = &mut self.consoles[ai];
        let index = console.active;
        let Some(tab) = console.results.get_mut(index) else {
            return Ok(None);
        };
        let tab_id = tab.id;
        let Body::Grid(grid) = &mut tab.body else {
            return Ok(None);
        };
        grid.commit_edit()?;
        if !grid.has_pending() {
            return Ok(None);
        }
        let Some(target) = grid.target.clone() else {
            return Err("read-only result: nothing to save".to_string());
        };
        let statements = grid.statements(&target.table);
        Ok(Some((tab_id, target.table, statements)))
    }

    /// Runs the confirmed save: one batch in a savepoint on the connection of console `console`.
    pub(super) fn start_save(
        &mut self,
        console: u64,
        tab: u64,
        table: String,
        statements: Vec<String>,
        ctx: &mut Ctx,
    ) {
        let Some(ai) = self.console_index(console) else {
            return;
        };
        if self.consoles[ai].busy.is_some() {
            ctx.notify("still running; Esc interrupts");
            return;
        }
        let name = self.consoles[ai].conn.clone();
        let Some(ci) = self.conn_index(&name) else {
            self.note_at(ai, "no connection for this result", true);
            return;
        };
        if self.conns[ci].read_only() {
            self.note_at(ai, "read-only connection: writes are refused", true);
            return;
        }
        let busy = self.conns[ci].pending.values().any(|p| {
            matches!(
                p,
                Pending::Run { .. }
                    | Pending::Batch { .. }
                    | Pending::Save { .. }
                    | Pending::Agent { .. }
            )
        });
        if busy {
            ctx.notify("another console on this connection is still running");
            return;
        }
        self.close_cursor(ci);
        if !self.conns[ci].tx.in_transaction {
            self.send(ci, JobKind::Begin, Pending::Silent);
        }
        let mut batch = vec![format!("SAVEPOINT {SAVEPOINT}")];
        batch.extend(statements);
        batch.push(format!("RELEASE {SAVEPOINT}"));
        let started = Instant::now();
        let pending = Pending::Save {
            console,
            tab,
            table,
            started,
        };
        let Some(job) = self.send(ci, JobKind::RunBatch { statements: batch }, pending) else {
            self.note_at(ai, "the database worker stopped", true);
            return;
        };
        let console = &mut self.consoles[ai];
        console.busy = Some(job);
        console.started = Some(started);
        console.note = None;
    }

    /// The answer of a save batch: success clears the grid's pending changes and queues the
    /// re-runs; a failure rolls back to the savepoint and keeps the edits.
    pub(super) fn on_save(
        &mut self,
        ci: usize,
        console: u64,
        tab: u64,
        table: &str,
        started: Instant,
        result: Result<DbReply, String>,
    ) {
        let ms = self.elapsed_ms(started);
        let index = self.console_index(console);
        if let Some(ai) = index {
            self.consoles[ai].busy = None;
            self.consoles[ai].started = None;
        }
        match result {
            Ok(DbReply::Batch(summary)) => {
                self.conns[ci].tx = summary.tx;
                match summary.error {
                    None => {
                        let Some(ai) = index else {
                            return;
                        };
                        if let Some(result) = self.consoles[ai].tab_mut(tab) {
                            if let Body::Grid(grid) = &mut result.body {
                                grid.clear_pending();
                            }
                        }
                        self.log_entry(
                            &format!("save {table}"),
                            ms,
                            format!("{} rows affected", summary.rows_affected),
                            false,
                        );
                        self.note_at(
                            ai,
                            format!(
                                "saved · {} rows affected · in the transaction until Ctrl+Alt+Enter",
                                summary.rows_affected
                            ),
                            false,
                        );
                        self.queue_reruns(ci, console, table);
                    }
                    Some(error) => {
                        self.log_entry(&error.sql, ms, format!("error: {}", error.message), true);
                        let text = if error.index == 0 {
                            format!("save did not start: {}", error.message)
                        } else {
                            format!(
                                "save failed at change {}: {} · edits kept",
                                error.index, error.message
                            )
                        };
                        if let Some(ai) = index {
                            self.note_at(ai, text, true);
                        }
                        self.send(
                            ci,
                            JobKind::RunBatch {
                                statements: vec![
                                    format!("ROLLBACK TO {SAVEPOINT}"),
                                    format!("RELEASE {SAVEPOINT}"),
                                ],
                            },
                            Pending::Silent,
                        );
                    }
                }
            }
            Ok(_) => {}
            Err(message) => {
                self.log_entry("save", ms, format!("error: {message}"), true);
                if let Some(ai) = index {
                    self.note_at(ai, message, true);
                }
            }
        }
    }

    /// Queues the query of the saved console and of every other console on the connection that
    /// reads `table`.
    fn queue_reruns(&mut self, ci: usize, saved: u64, table: &str) {
        let name = self.conns[ci].entry.name.clone();
        let mut queue = Vec::new();
        for console in self.consoles.iter().filter(|c| c.conn == name) {
            let sql = if console.id == saved {
                console
                    .last_grid()
                    .map(|g| g.sql.clone())
                    .filter(|s| !s.is_empty())
                    .or_else(|| console.last_sql.clone())
            } else {
                console
                    .last_sql
                    .clone()
                    .filter(|s| references_table(s, table))
            };
            if let Some(sql) = sql {
                queue.push((console.id, sql));
            }
        }
        self.reruns.extend(queue);
    }

    /// Starts the queued re-runs that can start now: one at a time per connection.
    pub(super) fn pump_reruns(&mut self) {
        while let Some((console, sql)) = self.reruns.front().cloned() {
            let Some(ai) = self.console_index(console) else {
                self.reruns.pop_front();
                continue;
            };
            let name = self.consoles[ai].conn.clone();
            if self
                .consoles
                .iter()
                .any(|c| c.conn == name && c.busy.is_some())
            {
                break;
            }
            self.reruns.pop_front();
            let mut ctx = Ctx::new();
            self.start_work_at(ai, Work::Statement(sql), true, &mut ctx);
        }
    }
}

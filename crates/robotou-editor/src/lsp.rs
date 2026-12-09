//! The editor's side of language support: sending document changes, asking for hover,
//! definitions and usages, moving between diagnostics, and the hover popup state. The answers
//! arrive as `PaneEvent::Lsp` and are stored on the buffers they concern.

use std::path::Path;

use ratatui::crossterm::event::{KeyCode, KeyEvent};
use robotou_core::t;
use robotou_core::{Ctx, DocSync, LspCall, LspCallKind, LspPos, LspReply, Severity};

use crate::buffer::{Buffer, LspNext};
use crate::EditorPane;

/// The hover popup: documentation text and the first visible line of its wrapped form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hover {
    /// Plain text, as the server sent it.
    pub text: String,
    /// First visible wrapped line.
    pub scroll: usize,
    /// Where the pointer rested to ask for it; `None` when asked from the keyboard (Ctrl+Q),
    /// at the cursor.
    pub at: Option<crate::buffer::Pos>,
}

/// Word for a severity in the status line.
pub fn severity_word(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Information => "info",
        Severity::Hint => "hint",
    }
}

/// The status-line text for a diagnostic under the cursor: `error: message`, cut to 80 chars.
pub fn status_for_cursor(buf: &Buffer) -> Option<String> {
    let here = cursor_lsp_pos(buf);
    let diag = buf
        .diagnostics
        .iter()
        .filter(|d| d.range.start <= here && (here < d.range.end || here == d.range.start))
        .max_by_key(|d| severity_rank(d.severity))?;
    let message: String = diag
        .message
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(80)
        .collect();
    Some(format!("{}: {message}", severity_word(diag.severity)))
}

/// Higher is more serious.
pub fn severity_rank(severity: Severity) -> u8 {
    match severity {
        Severity::Error => 3,
        Severity::Warning => 2,
        Severity::Information => 1,
        Severity::Hint => 0,
    }
}

/// The cursor of a buffer as a language-server position.
pub fn cursor_lsp_pos(buf: &Buffer) -> LspPos {
    LspPos::new(buf.cursor.0 as u32, buf.cursor.1 as u32)
}

impl EditorPane {
    /// Sends what changed in every file buffer to the language servers. Read-only and untitled
    /// buffers send nothing.
    pub(crate) fn flush_lsp(&mut self, ctx: &mut Ctx) {
        for buf in &mut self.buffers {
            let Some(path) = buf.path.clone() else {
                continue;
            };
            let language = buf.language.map_or("plain", |l| l.name()).to_string();
            match buf.lsp_next() {
                Some(LspNext::Open { version, text }) => ctx.lsp_sync(DocSync::Open {
                    path,
                    version,
                    text,
                    language,
                }),
                Some(LspNext::Change { version, changes }) => {
                    ctx.lsp_sync(DocSync::Change {
                        path,
                        version,
                        changes,
                    });
                }
                None => {}
            }
        }
    }

    /// Asks the servers something about the cursor of the active buffer. Pending changes go
    /// first, so the answer is for the text on screen. Returns false when there is no file.
    pub(crate) fn lsp_at_cursor(
        &mut self,
        ctx: &mut Ctx,
        kind: impl FnOnce(LspPos) -> LspCallKind,
    ) -> bool {
        self.lsp_at(ctx, None, kind)
    }

    /// Asks the servers about `at` in the active file (the cursor when `None`). False without
    /// a file.
    pub(crate) fn lsp_at(
        &mut self,
        ctx: &mut Ctx,
        at: Option<crate::buffer::Pos>,
        kind: impl FnOnce(LspPos) -> LspCallKind,
    ) -> bool {
        self.flush_lsp(ctx);
        let Some(buf) = self.buffers.get(self.active) else {
            return false;
        };
        let Some(path) = buf.path.clone() else {
            return false;
        };
        let pos = at.map_or_else(
            || cursor_lsp_pos(buf),
            |(l, c)| LspPos::new(l as u32, c as u32),
        );
        ctx.lsp(LspCall {
            path,
            version: buf.lsp_version(),
            kind: kind(pos),
        });
        true
    }

    /// The pointer rested on `pos`, a word of the active file: its documentation, shown there
    /// and quietly nothing when there is none.
    pub(crate) fn request_hover_at(&mut self, pos: crate::buffer::Pos, ctx: &mut Ctx) {
        if self.hover.as_ref().is_some_and(|h| h.at.is_none()) {
            // Ctrl+Q's popup stays.
            return;
        }
        self.hover = None;
        self.pointer_hover = Some(pos);
        if !self.lsp_at(ctx, Some(pos), |pos| LspCallKind::Hover { pos }) {
            self.pointer_hover = None;
        }
    }

    /// The pointer left: a popup it asked for goes. True when one went.
    pub(crate) fn leave_pointer_hover(&mut self) -> bool {
        self.pointer_hover = None;
        if self.hover.as_ref().is_some_and(|h| h.at.is_some()) {
            self.hover = None;
            return true;
        }
        false
    }

    /// Ctrl+Q: documentation of the symbol under the cursor.
    pub(crate) fn request_hover(&mut self, ctx: &mut Ctx) {
        self.pointer_hover = None;
        self.hover = None;
        if !self.lsp_at_cursor(ctx, |pos| LspCallKind::Hover { pos }) {
            ctx.notify(t!("no documentation"));
        }
    }

    /// Ctrl+B: where the symbol under the cursor is defined.
    pub(crate) fn request_definition(&mut self, ctx: &mut Ctx) {
        if !self.lsp_at_cursor(ctx, |pos| LspCallKind::Definition { pos }) {
            ctx.notify(t!("no definition found"));
        }
    }

    /// Alt+F7: every use of the symbol under the cursor.
    pub(crate) fn request_references(&mut self, ctx: &mut Ctx) {
        if !self.lsp_at_cursor(ctx, |pos| LspCallKind::References { pos }) {
            ctx.notify(t!("no usages found"));
        }
    }

    /// Stores what the servers published for a file, or shows a hover answer.
    pub(crate) fn lsp_reply(&mut self, reply: &LspReply, ctx: &mut Ctx) {
        match reply {
            LspReply::Diagnostics { path, items, .. } => {
                for buf in self.buffers.iter_mut().filter(|b| {
                    b.path
                        .as_deref()
                        .is_some_and(|p| robotou_core::same_file(p, path.as_path()))
                }) {
                    buf.diagnostics = items.clone();
                }
            }
            LspReply::Hover { path, text, .. } => {
                let at = self.pointer_hover.take();
                if text.trim().is_empty() {
                    if at.is_none() {
                        ctx.notify(t!("no documentation"));
                    }
                } else if self.active_path() == Some(path.as_path()) {
                    self.hover_content.changed();
                    self.hover = Some(Hover {
                        text: text.clone(),
                        scroll: 0,
                        at,
                    });
                }
            }
            LspReply::Completion {
                path,
                version,
                items,
            } => self.lsp_completion(path, *version, items, ctx),
            LspReply::SignatureHelp {
                path,
                version,
                signatures,
                active_signature,
                active_param,
            } => self.lsp_signature(path, *version, signatures, *active_signature, *active_param),
            LspReply::FormatEdits {
                path,
                version,
                edits,
            } => self.lsp_format(path, *version, edits, ctx),
            LspReply::WorkspaceEdit { edits } => self.apply_files(edits),
            LspReply::CodeActions { items } => self.lsp_actions(items, ctx),
            LspReply::Triggers {
                language,
                completion,
                signature,
                signature_retrigger,
            } => {
                self.triggers.insert(
                    language.clone(),
                    crate::complete::Triggers {
                        completion: completion.clone(),
                        signature: signature.clone(),
                        signature_retrigger: signature_retrigger.clone(),
                    },
                );
            }
            _ => {}
        }
    }

    /// Hover popup keys: PgUp and PgDn scroll it, Esc closes it, and any other key closes it and
    /// is handled as usual. Returns true when the key was used up.
    pub(crate) fn hover_key(&mut self, key: KeyEvent) -> bool {
        let page = self.page_height.max(1);
        let Some(hover) = self.hover.as_mut() else {
            return false;
        };
        match key.code {
            KeyCode::PageDown => {
                hover.scroll += page;
                true
            }
            KeyCode::PageUp => {
                hover.scroll = hover.scroll.saturating_sub(page);
                true
            }
            KeyCode::Esc => {
                self.hover = None;
                true
            }
            _ => {
                self.hover = None;
                false
            }
        }
    }

    /// The file of the active buffer.
    pub(crate) fn active_path(&self) -> Option<&Path> {
        self.buffers
            .get(self.active)
            .and_then(|b| b.path.as_deref())
    }

    /// F2 (`forward`) and Shift+F2: moves the cursor to the next or previous diagnostic of the
    /// active file, wrapping around.
    pub(crate) fn step_problem(&mut self, forward: bool, ctx: &mut Ctx) {
        let Some(buf) = self.buffers.get_mut(self.active) else {
            return;
        };
        let mut starts: Vec<LspPos> = buf.diagnostics.iter().map(|d| d.range.start).collect();
        if starts.is_empty() {
            ctx.notify(t!("no problems in this file"));
            return;
        }
        starts.sort();
        starts.dedup();
        let here = cursor_lsp_pos(buf);
        let target = if forward {
            starts.iter().find(|p| **p > here).or(starts.first())
        } else {
            starts.iter().rev().find(|p| **p < here).or(starts.last())
        };
        if let Some(target) = target {
            buf.move_to((target.line as usize, target.col as usize), false);
        }
    }

    /// Opens a file and puts the cursor at `pos`, with the line in the middle of the view.
    pub(crate) fn open_at(&mut self, path: &Path, pos: LspPos, ctx: &mut Ctx) {
        if let Err(message) = self.open(path) {
            ctx.notify(message);
            return;
        }
        let page = self.page_height.max(1);
        if let Some(buf) = self.buffers.get_mut(self.active) {
            buf.move_to((pos.line as usize, pos.col as usize), false);
            buf.scroll.0 = buf.cursor.0.saturating_sub(page / 2);
        }
    }
}

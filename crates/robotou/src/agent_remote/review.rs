//! Read-only SSH previews and a second, checked read on explicit approval.
//! No cache file, journal entry or editor is created by the preview pass.
use super::{App, Purpose};
use crate::agent_tools::{file_diff_preview, str_arg};
use crate::remote_file_ops::FetchResult;
use crate::remote_files::{CopyState, FETCH_LIMIT};
use robotou_core::{pane::AgentFileReview as Review, t, PaneEvent};
use robotou_remote::Fetched;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReviewRead {
    chat_id: u64,
    call_id: String,
    name: String,
    input: Value,
    expected: Option<Review>,
    workspace: u64,
    link: Option<(u64, u64)>,
}

fn changed() -> String {
    t!("File changed or unavailable. Request a fresh review.")
}

impl App {
    pub(crate) fn start_remote_review(
        &mut self,
        chat_id: u64,
        call_id: String,
        name: String,
        input: Value,
        expected: Option<Review>,
    ) {
        let read = ReviewRead {
            chat_id,
            call_id,
            name,
            input,
            expected,
            workspace: self.workspace_generation,
            link: self
                .remote
                .workspace
                .as_ref()
                .and_then(|ws| ws.host_link())
                .map(|link| (link.instance_id(), link.generation())),
        };
        let result = (|| {
            let (rel, file) = self.remote_target(str_arg(&read.input, "path")?, true)?;
            if let Some(Review::Remote {
                file: target,
                workspace_generation,
                ..
            }) = &read.expected
            {
                if *workspace_generation != read.workspace || target != &file {
                    return Err(changed());
                }
            }
            let ws = self.remote.workspace.as_mut().ok_or_else(changed)?;
            ws.file_ops
                .start_fetch(rel, Purpose::Review(Box::new(read.clone())))
                .map_err(|_| t!("wait for the operation to finish first"))
        })();
        if let Err(error) = result {
            self.remote_review_error(read, error);
        } else if read.expected.is_none() {
            self.broadcast(&PaneEvent::AgentPreview {
                chat_id,
                call_id: read.call_id,
                review: Some(Review::Fetching),
                lines: vec![t!("Reading the SSH file for review…")],
            });
        }
    }

    fn remote_review_error(&mut self, read: ReviewRead, error: String) {
        if read.expected.is_some() {
            self.answer_agent(read.chat_id, read.call_id, false, error);
        } else {
            self.broadcast(&PaneEvent::AgentPreview {
                chat_id: read.chat_id,
                call_id: read.call_id,
                lines: vec![t!("SSH review unavailable"), error.clone()],
                review: Some(Review::Unavailable(error)),
            });
        }
    }

    pub(crate) fn finish_remote_review(
        &mut self,
        path: &Path,
        read: ReviewRead,
        result: FetchResult,
        saved_after_start: bool,
    ) {
        let checked = (|| {
            if self.denied_remote_tool(read.chat_id, &read.call_id, &read.name) {
                return Err(t!("Remote access revoked. Request the task again."));
            }
            if saved_after_start || self.workspace_generation != read.workspace {
                return Err(changed());
            }
            let fetched = match result {
                Ok(data) => Some(data),
                Err(e) if e.kind == std::io::ErrorKind::NotFound && read.name == "write_file" => {
                    None
                }
                Err(e) => return Err(e.message),
            };
            let (review, lines) = self.remote_review_snapshot(path, &read, fetched.as_ref())?;
            if let Some(expected) = &read.expected {
                if expected != &review {
                    return Err(changed());
                }
                if !self.has_remote_copy(path) {
                    if let Some(data) = fetched {
                        let version = self.cache_fetched(path, data).map_err(|e| e.message)?;
                        self.record_copy(path, version);
                    } else {
                        self.record_new_copy(path);
                    }
                }
            }
            Ok((review, lines))
        })();
        match checked {
            Err(error) => self.remote_review_error(read, error),
            Ok(_) if read.expected.is_some() => {
                // Stay on the UI thread through the editor mutation. Upload still
                // uses the journal's checked base in case the host changes again.
                self.remote_file_tool(read.chat_id, read.call_id, &read.name, &read.input);
            }
            Ok((review, lines)) => {
                self.broadcast(&PaneEvent::AgentPreview {
                    chat_id: read.chat_id,
                    call_id: read.call_id.clone(),
                    lines,
                    review: Some(review),
                });
                self.check_auto_approval(read.chat_id, &read.call_id);
            }
        }
    }

    fn remote_review_snapshot(
        &self,
        path: &Path,
        read: &ReviewRead,
        fetched: Option<&Fetched>,
    ) -> Result<(Review, Vec<String>), String> {
        let ws = self.remote.workspace.as_ref().ok_or_else(changed)?;
        let (rel, target) = self.remote_target(str_arg(&read.input, "path")?, true)?;
        if target != path || ws.file_ops.pending_generation(path).is_some() {
            return Err(changed());
        }
        let host = fetched.map(|f| f.version);
        let bytes = fetched.map_or(&[][..], |f| f.data.as_slice());
        let original =
            std::str::from_utf8(bytes).map_err(|_| t!("SSH preview requires UTF-8 text"))?;
        let cached = ws.copies.entries.get(rel.as_str());
        let mut editor = None;
        if let Some(entry) = cached {
            if !matches!(entry.state, CopyState::OnHost)
                || entry.new_file
                || Some(entry.base) != host
            {
                return Err(t!("Sync the SSH file before reviewing this change."));
            }
            let disk =
                robotou_editor::buffer::read_text(path, FETCH_LIMIT).map_err(|_| changed())?;
            if disk != original {
                return Err(changed());
            }
            for text in self
                .panes
                .values()
                .filter_map(|pane| pane.open_file_text(path))
            {
                if editor.as_ref().is_some_and(|other| other != &text) {
                    return Err(changed());
                }
                editor = Some(text);
            }
        } else if path.try_exists().map_err(|_| changed())? || self.has_remote_copy(path) {
            return Err(changed());
        }
        let old = editor.as_deref().unwrap_or(original);
        let mut hash = Sha256::new();
        // A reconnect can finish on the worker before the next UI poll.
        let link = ws
            .host_link()
            .map(|link| (link.instance_id(), link.generation()));
        // A first preview can itself open a lazy connection.
        if link != read.link
            && !matches!((read.link, link),
            (Some((a, 0)), Some((b, 1))) if a == b && read.expected.is_none())
        {
            return Err(changed());
        }
        let (instance, generation) = link.unwrap_or((0, ws.generation));
        hash.update(instance.to_le_bytes());
        hash.update(generation.to_le_bytes());
        hash.update(
            serde_json::to_vec(&(&ws.destination, &ws.root, &read.name, &read.input, host))
                .map_err(|_| changed())?,
        );
        hash.update(Sha256::digest(bytes));
        hash.update(Sha256::digest(old.as_bytes()));
        let review = Review::Remote {
            file: target,
            workspace_generation: read.workspace,
            stamp: hash.finalize().into(),
        };
        let mut lines = Vec::new();
        if read.expected.is_none() {
            lines = file_diff_preview(&read.name, &read.input, old, old != original)?;
            if host.is_none() {
                lines.insert(0, t!("New SSH file · create only"));
            } else if lines.is_empty() {
                lines.push(t!("no changes"));
            }
        }
        Ok((review, lines))
    }
}

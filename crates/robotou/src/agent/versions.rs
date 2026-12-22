//! Resolve a batch before appending anything to the active chat.
use crate::{app::App, confirm::Then, mentions, modes::Mode, palette::PaletteState};
use robotou_core::{t, AgentDraftReference as Reference, Confirm, PaneId};
use std::collections::HashMap;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Buffer {
    pane: PaneId,
    id: u64,
    epoch: u64,
    bytes: usize,
}

#[derive(Debug)]
pub(crate) struct DraftBatch {
    pub(crate) review: Option<PaletteState>,
    files: Vec<Reference>,
    edits: Vec<(usize, Buffer)>,
    chat: Option<u64>,
}

type Failure = (usize, anyhow::Error);

impl App {
    // Match aliases once per path. No buffer text is copied while the question is open.
    fn agent_edits(&self, files: &[Reference]) -> Result<Vec<(usize, Buffer)>, Failure> {
        let mut dirty = HashMap::new();
        for (&pane, editor) in &self.panes {
            for (path, id, epoch, bytes) in editor.unsaved_document_versions() {
                let key = path.canonicalize().unwrap_or(path);
                dirty
                    .entry(key)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(Buffer {
                        pane,
                        id,
                        epoch,
                        bytes,
                    }));
            }
        }
        let mut edits = vec![];
        if !dirty.is_empty() {
            let root = self.files_root();
            for (index, file) in files.iter().enumerate() {
                let Reference::File {
                    path, image: false, ..
                } = file
                else {
                    continue;
                };
                let full = root.join(path);
                match dirty.get(&full.canonicalize().unwrap_or(full)) {
                    Some(Some(buffer)) => edits.push((index, *buffer)),
                    Some(None) => return Err((index, anyhow::anyhow!(t!("Multiple unsaved versions of {path}. Select text in one editor instead.", path)))),
                    None => {}
                }
            }
        }
        Ok(edits)
    }

    pub(super) fn choose_agent_file_versions(
        &mut self,
        files: Vec<Reference>,
    ) -> Result<(), Failure> {
        let edits = self.agent_edits(&files)?;
        if edits.is_empty() {
            return self.add_agent_references(files).map_err(|e| (0, e));
        }
        let count = edits.len();
        let total = files.len();
        let items = edits
            .iter()
            .map(|(index, _)| {
                let Reference::File { path, .. } = &files[*index] else {
                    unreachable!()
                };
                path.clone()
            })
            .collect();
        let chat = self.panes[&self.docks.agent].agent_chat_id();
        let batch = DraftBatch {
            files,
            edits,
            chat,
            review: None,
        };
        self.ask_then(Confirm {
            title: t!("Agent draft · Unsaved changes"),
            message: t!("Choose a version for {count} of {total} files. Editor text is captured now. Nothing is saved or sent.", count, total),
            items,
            yes: t!("E Editor text"),
            command: "agent.add_files".into(),
            args: vec![],
        }, Then::AgentFiles(Box::new(batch)));
        Ok(())
    }

    fn apply_agent_file_choice(
        &mut self,
        batch: &mut DraftBatch,
        editor: bool,
    ) -> Result<(), Failure> {
        let changed = || anyhow::anyhow!(t!("Files or chat changed. Review the selection again."));
        if batch.chat != self.panes[&self.docks.agent].agent_chat_id() {
            return Err((0, changed()));
        }
        let root = self.files_root();
        for (i, reference) in batch.files.iter().enumerate() {
            let Reference::File { path, .. } = reference else {
                unreachable!()
            };
            let current = self
                .agent_draft_file(&root, &root.join(path))
                .map_err(|e| (i, e))?;
            if current != *reference {
                return Err((i, changed()));
            }
        }
        if editor {
            if self.agent_edits(&batch.files)? != batch.edits {
                return Err((batch.edits[0].0, changed()));
            }
            for &(index, buffer) in &batch.edits {
                let Reference::File {
                    path,
                    workspace_generation,
                    ..
                } = &batch.files[index]
                else {
                    unreachable!()
                };
                if buffer.bytes > mentions::MAX_FILE_BYTES as usize {
                    return Err((
                        index,
                        anyhow::anyhow!(t!("{label} is larger than 200 KB", label = path)),
                    ));
                }
                let text = self
                    .panes
                    .get(&buffer.pane)
                    .and_then(|pane| pane.unsaved_document_text(buffer.id, buffer.epoch))
                    .filter(|text| text.len() == buffer.bytes)
                    .ok_or_else(|| (index, changed()))?;
                batch.files[index] = Reference::EditorSnapshot {
                    path: path.clone(),
                    workspace_generation: *workspace_generation,
                    text: text.into(),
                };
            }
        }
        self.add_agent_references(std::mem::take(&mut batch.files))
            .map_err(|e| (0, e))
    }

    pub(crate) fn finish_agent_file_choice(&mut self, mut batch: DraftBatch, editor: Option<bool>) {
        if let Some(editor) = editor {
            match self.apply_agent_file_choice(&mut batch, editor) {
                Ok(()) => return,
                Err((index, error)) => {
                    if let Some(review) = &mut batch.review {
                        review.review_error(index, error.to_string());
                    } else {
                        self.notify(error.to_string());
                    }
                }
            }
        }
        if let Some(review) = batch.review {
            self.mode = Mode::Palette(review);
        }
    }
}

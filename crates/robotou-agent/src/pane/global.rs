//! Live chats can move between docks. In-flight calls and file drafts stay with their owner.
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn empty(chat: &Chat) -> bool {
    !chat.is_busy()
        && chat.view.is_empty()
        && chat.messages.is_empty()
        && chat.queue.is_empty()
        && chat.input.is_empty()
        && chat.draft_references.is_empty()
        && chat.log.is_empty()
}

fn reset_scope(chat: &mut Chat) {
    chat.revoke_remote_access(true);
    chat.approve_all.clear();
    chat.changes.clear();
    chat.confirmed_changes.clear();
    chat.restrict_workspace = true;
    chat.restrict_shell = false;
}

impl AgentPane {
    pub fn rename_session(&mut self, name: &str) {
        if self.global_session.as_deref() != Some(name) {
            self.global_session = Some(name.to_owned());
        }
    }

    pub fn enter_global(&mut self, session: String, saved: &[Value]) -> Result<(), String> {
        let states = saved
            .iter()
            .map(|state| serde_json::from_value::<SavedState>(state.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        self.global_session = Some(session);
        for chat in &mut self.chats {
            chat.id = next_id();
            reset_scope(chat);
        }
        if !states.is_empty() {
            let mut restored = Vec::new();
            for state in states {
                for chat in state.chats {
                    let mut item = Chat::new(chat.title, chat.provider, chat.model, chat.effort);
                    item.id = next_id();
                    item.restore_drafts(chat.draft, chat.queued);
                    item.messages = chat.messages;
                    item.view = settled(chat.view);
                    item.log = chat.log;
                    reset_scope(&mut item);
                    restored.push(item);
                }
            }
            if !restored.is_empty() {
                self.active = saved[0]["active"].as_u64().unwrap_or(0) as usize;
                self.active = self.active.min(restored.len() - 1);
                restored.extend(self.chats.drain(..).filter(|c| !empty(c)));
                self.chats = restored;
            }
        }
        Ok(())
    }

    pub fn can_move_chat(&self) -> bool {
        let c = self.active_chat();
        !c.is_busy()
            && c.queue.iter().all(|(_, refs)| refs.is_empty())
            && c.restoring == 0
            && c.run.batch.is_none()
            && c.draft_references.is_empty()
    }

    pub fn choose_chat(&mut self, id: u64) -> bool {
        let Some(index) = self.chat_index(id) else {
            return false;
        };
        self.activate(index);
        true
    }

    pub fn bind_session(&mut self, name: Option<&str>) -> Result<(), String> {
        if name.is_some()
            && (self.active_chat().is_busy()
                || self.active_chat().restoring != 0
                || self.active_chat().run.batch.is_some())
        {
            return Err(t!("Finish the current task before changing workspaces."));
        }
        if name.is_some() && self.global_session.as_deref() != name {
            return Err(t!("Choose an open session."));
        }
        self.suggestions = Default::default();
        let chat = self.active_chat_mut();
        if name.is_none() {
            chat.run.batch = None;
        }
        reset_scope(chat);
        chat.restrict_shell = name.is_none() && chat.is_busy();
        chat.remote_access = name.is_some();
        chat.restrict_workspace = name.is_none();
        self.hits.clear();
        Ok(())
    }

    /// Move the actual conversation, including unsent input, without copying execution grants.
    pub fn move_idle_to(&mut self, next: &mut Self, follow_active: bool) {
        let selected = self.shell_chat();
        let mut keep = Vec::new();
        let mut moved = Vec::new();
        for mut chat in self.chats.drain(..) {
            if chat.is_busy()
                || chat.restoring != 0
                || chat.run.batch.is_some()
                || chat.queue.iter().any(|(_, refs)| !refs.is_empty())
                || !chat.draft_references.is_empty()
            {
                keep.push(chat);
            } else if !empty(&chat) || (follow_active && chat.id == selected) {
                reset_scope(&mut chat);
                moved.push(chat);
            }
        }
        self.chats = keep;
        if self.chats.is_empty() {
            let _ = self.new_chat(None);
        }
        self.active = self.chat_index(selected).unwrap_or(0);
        if !moved.is_empty() {
            if next.chats.len() == 1 && empty(&next.chats[0]) {
                next.chats.clear();
                next.active = 0;
            }
            next.chats.extend(moved);
            if follow_active {
                if let Some(index) = next.chat_index(selected) {
                    next.active = index;
                }
            }
        }
        for pane in [self, next] {
            pane.hits.clear();
            pane.selection = None;
            pane.expanded.clear();
            pane.strip_shown = None;
        }
    }

    pub fn has_chat_data(&self) -> bool {
        self.chats.iter().any(|c| !empty(c))
    }
}

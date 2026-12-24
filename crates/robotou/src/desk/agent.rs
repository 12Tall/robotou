//! A single profile owns chat history. Live calls keep their originating App and channels.
use super::{workspaces, App, Arc, Desk, Mutex, PathBuf};
use crate::app::{DockKind, Focus};
use anyhow::{bail, Context, Result};
use robotou_core::{
    session::{atomic_write, AtomicWrite},
    t, Pane,
};
use serde_json::Value;
use std::{collections::BTreeMap, fs};

pub(crate) struct ChatStore {
    path: PathBuf,
    _lock: fs::File,
    slots: Mutex<BTreeMap<u64, Value>>,
}

impl ChatStore {
    fn open() -> Result<(Arc<Self>, Vec<Value>)> {
        let dir = workspaces::agent_sessions_dir().context("Agent data directory unavailable")?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&dir)?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("owner.lock"))?;
        lock.try_lock().context("Agent history in use")?;
        let path = dir.join("chats.json");
        let states: Vec<Value> = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut states = Vec::new();
                if let Some(old) = workspaces::data_file("agent-chats") {
                    let source = old.join("chats.json");
                    if source.try_exists()? {
                        let owner = fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .create(true)
                            .truncate(false)
                            .open(old.join("owner.lock"))?;
                        owner.try_lock().context("Agent history in use")?;
                        let bytes = fs::read(source)?;
                        states = serde_json::from_slice(&bytes)?;
                        atomic_write(&path, &bytes, AtomicWrite::Replace)?;
                    }
                }
                states
            }
            Err(error) => return Err(error.into()),
        };
        Ok((
            Arc::new(Self {
                path,
                _lock: lock,
                slots: Mutex::default(),
            }),
            states,
        ))
    }
}

impl App {
    // Another process may own the history lock. Its absence never grants workspace access.
    fn use_private_chats(&mut self) {
        self.desk.private_chats = true;
        let name = self.session_name.clone();
        if let Some(pane) = self.shell_pane() {
            let _ = pane.enter_global(name, &[]);
        }
    }

    pub(crate) fn agent_pane(&self) -> Option<&robotou_agent::AgentPane> {
        (self.panes.get(&self.docks.agent)?.as_ref() as &dyn std::any::Any).downcast_ref()
    }

    fn attach_chats(&mut self, store: Arc<ChatStore>, states: &[Value]) -> Result<()> {
        self.desk.attach();
        let session = self.session_name.clone();
        self.shell_pane()
            .context("Agent unavailable")?
            .enter_global(session, states)
            .map_err(anyhow::Error::msg)?;
        self.desk.chats = Some(store);
        self.stage_chats();
        Ok(())
    }

    fn stage_chats(&self) {
        let (Some(store), Some(pane)) = (&self.desk.chats, self.agent_pane()) else {
            return;
        };
        let mut slots = store.slots.lock().unwrap_or_else(|e| e.into_inner());
        if self.desk.parked && !pane.has_chat_data() {
            slots.remove(&self.desk.id);
        } else {
            let mut state = pane.save_state();
            if let Some(fields) = state.as_object_mut() {
                fields.remove("root");
            }
            slots.insert(self.desk.id, state);
        }
    }

    pub(crate) fn save_chats(&self) -> Result<()> {
        let Some(store) = &self.desk.chats else {
            return Ok(());
        };
        self.stage_chats();
        let slots = store.slots.lock().unwrap_or_else(|e| e.into_inner());
        let mut ordered = slots.iter().collect::<Vec<_>>();
        ordered.sort_by_key(|(id, _)| **id != self.desk.id || self.desk.parked);
        let bytes = serde_json::to_vec(&ordered.into_iter().map(|(_, v)| v).collect::<Vec<_>>())?;
        atomic_write(&store.path, &bytes, AtomicWrite::Replace)?;
        Ok(())
    }

    pub(super) fn transfer_chats(&mut self, next: &mut App, follow: bool) {
        if self.desk.private_chats && !next.desk.private_chats {
            next.use_private_chats();
        }
        let Some(store) = self.desk.chats.clone() else {
            return;
        };
        if next.desk.chats.is_none() {
            if let Err(error) = next.attach_chats(store, &[]) {
                next.alert(error.to_string());
                return;
            }
        }
        let (Some(source), Some(dest)) = (self.shell_pane(), next.shell_pane()) else {
            return;
        };
        source.move_idle_to(dest, follow);
        if next.agent_commands.folder.is_none() {
            next.agent_commands
                .folder
                .clone_from(&self.agent_commands.folder);
        }
        self.stage_chats();
        next.stage_chats();
    }

    pub(crate) fn choose_agent_session(&mut self, name: &str) -> Result<()> {
        if name.is_empty() {
            self.open_palette(">agent workspace ");
            return Ok(());
        }
        let id = self
            .desk
            .tabs
            .iter()
            .find(|tab| tab.name == name)
            .map(|tab| tab.id)
            .context(t!("Choose an open session."))?;
        let here = id == self.desk.id;
        if !here && self.desk.private_chats {
            bail!(t!("Open the session first."));
        }
        let pane = self.shell_pane().context("Agent unavailable")?;
        if !here && !pane.can_move_chat() {
            bail!(t!(
                "Finish the current task and clear draft references before switching sessions."
            ));
        }
        let chat = pane.shell_chat();
        if here {
            return self.show_agent_chat(chat, Some(name));
        }
        self.desk.agent_request = Some((id, chat, Some(name.to_owned())));
        self.desk.request = Some(id);
        Ok(())
    }

    pub(crate) fn show_agent_chat(&mut self, chat: u64, bind: Option<&str>) -> Result<()> {
        if bind.is_some_and(|name| name != self.session_name) {
            bail!(t!("Choose an open session."));
        }
        let pane = self.shell_pane().context("Agent unavailable")?;
        if !pane.choose_chat(chat) {
            bail!(t!("Chat is no longer available."));
        }
        if bind.is_some() {
            pane.bind_session(bind).map_err(anyhow::Error::msg)?;
        }
        DockKind::Agent.set_visible(self.ws.active_tab_mut(), true);
        self.focus = Focus::Dock(DockKind::Agent);
        Ok(())
    }

    pub(crate) fn choose_global_chat(&mut self, args: &[String]) -> Result<()> {
        if args.is_empty() {
            self.open_palette(">agent chats ");
            return Ok(());
        }
        let [slot, chat] = args else {
            bail!(t!("Chat is no longer available."))
        };
        let (slot, chat) = (slot.parse::<u64>()?, chat.parse::<u64>()?);
        if slot == self.desk.id {
            return self.show_agent_chat(chat, None);
        }
        if !self
            .desk
            .other_chats
            .iter()
            .any(|(s, c, _)| *s == slot && *c == chat)
        {
            bail!(t!("Chat is no longer available."));
        }
        self.desk.agent_request = Some((slot, chat, None));
        self.desk.request = Some(slot);
        Ok(())
    }
}

impl Desk {
    pub(crate) fn start_agent(&mut self, app: &mut App) -> Result<()> {
        let store = ChatStore::open().and_then(|(store, states)| {
            app.attach_chats(store.clone(), &states)?;
            Ok(store)
        });
        let store = match store {
            Ok(store) => store,
            Err(error) => {
                for slot in self.parked.iter_mut().chain(std::iter::once(&mut *app)) {
                    slot.use_private_chats();
                }
                self.sync(app);
                return Err(error);
            }
        };
        for slot in &mut self.parked {
            slot.attach_chats(store.clone(), &[])?;
            slot.transfer_chats(app, false);
        }
        self.sync(app);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent_tests::wait_idle, modes::Mode};
    use robotou_agent::testing::{Fake, Reply};
    use robotou_core::pane::AgentFileReview;
    use serde_json::json;

    #[test]
    fn agent_session_history_migrates_once_and_keeps_the_old_file() {
        let data = tempfile::tempdir().unwrap();
        let _guard = workspaces::test_data_dir(data.path());
        let old = data.path().join("agent-chats");
        fs::create_dir_all(&old).unwrap();
        let source = old.join("chats.json");
        fs::write(&source, b"invalid").unwrap();
        assert!(ChatStore::open().is_err());
        let path = data.path().join(".robotou/sessions/chats.json");
        assert!(!path.exists());
        fs::write(&source, b"[{}]").unwrap();
        let (store, states) = ChatStore::open().unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(store.path, path);
        assert_eq!(fs::read(&source).unwrap(), fs::read(&path).unwrap());
        drop(store);
        fs::write(&path, b"[]").unwrap();
        assert!(ChatStore::open().unwrap().1.is_empty());
    }

    #[test]
    fn global_pending_approval_stays_with_the_original_session_and_is_reachable() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let data = tempfile::tempdir().unwrap();
        let _guard = workspaces::test_data_dir(data.path());
        let fake = Fake::new();
        let mut app = App::new_with_agent(data.path(), &fake);
        app.session_name = "prod".into();
        let mut other = App::new_with_agent(data.path(), &fake);
        other.session_name = "production".into();
        other.desk.parked = true;
        let mut desk = Desk::default();
        desk.parked.push(other);
        desk.start_agent(&mut app).unwrap();
        app.open_palette(">agent workspace pro");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.desk.request.is_none());
        assert!(!app.agent_pane().unwrap().remote_access());
        app.execute("agent.workspace", vec!["prod".into()]).unwrap();
        let slot = app.desk.id;
        let chat = app.agent_pane().unwrap().shell_chat();
        fake.push(crate::agent_tests::tool_reply(vec![(
            "r",
            "run_command",
            json!({"command":"pwd"}),
        )]));
        fake.push(Reply::text(&["finished"]));
        app.execute("agent.ask", vec!["ask before running".into()])
            .unwrap();
        crate::agent_tests::wait_for_text(&mut app, "[Run once]");
        assert!(app
            .execute("agent.workspace", vec!["production".into()])
            .is_err());
        assert!(app.desk.focus_named("production"));
        assert!(desk.poll(&mut app));
        assert_ne!(app.agent_pane().unwrap().shell_chat(), chat);
        assert!(!app.agent_pane().unwrap().remote_access());
        assert!(app
            .desk
            .other_chats
            .iter()
            .any(|&(s, c, _)| s == slot && c == chat));
        app.execute("agent.chats", vec![slot.to_string(), chat.to_string()])
            .unwrap();
        assert!(desk.poll(&mut app));
        assert_eq!(app.session_name, "prod");
        assert_eq!(app.agent_pane().unwrap().shell_chat(), chat);
        assert_eq!(fake.requests().len(), 1);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        wait_idle(&mut app);
        assert_eq!(fake.requests().len(), 2);
    }

    #[test]
    fn global_chats_move_only_on_explicit_binding_and_restore_without_grants() {
        let data = tempfile::tempdir().unwrap();
        let _guard = workspaces::test_data_dir(data.path());
        let fake = Fake::new();
        let a = data.path().join("project-a");
        let b = data.path().join("project-b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let mut app = App::new_with_agent(&a, &fake);
        app.session_name = "alpha".into();
        let mut other = App::new_with_agent(&b, &fake);
        other.session_name = "beta".into();
        other.desk.parked = true;
        let mut desk = Desk::default();
        desk.parked.push(other);
        desk.start_agent(&mut app).unwrap();
        let mut second = App::new_with_agent(&a, &fake);
        assert!(Desk::default().start_agent(&mut second).is_err());
        assert!(!second.agent_needs_local_folder());
        assert!(second.denied_remote_tool(
            second.agent_pane().unwrap().shell_chat(),
            "f",
            "read_file"
        ));
        drop(second);
        let id = app.agent_pane().unwrap().shell_chat();
        assert!(app.denied_remote_tool(id, "a", "read_file"));
        assert!(!app.denied_remote_tool(id, "a", "run_command"));
        assert!(!app.agent_needs_local_folder());
        app.execute("agent.local", vec![a.display().to_string()])
            .unwrap();
        fake.push(Reply::text(&["global reply"]));
        app.execute("agent.ask", vec!["global question".into()])
            .unwrap();
        wait_idle(&mut app);
        assert!(!fake.requests()[0]
            .tools
            .iter()
            .any(|t| t.name == "read_file"));
        assert!(!fake.requests()[0].system.contains("project-a"));
        assert!(!serde_json::to_string(&app.capture())
            .unwrap()
            .contains("global question"));
        assert!(app
            .execute("agent.workspace", vec!["missing".into()])
            .is_err());
        app.execute("agent.workspace", vec![]).unwrap();
        let Mode::Palette(state) = std::mem::replace(&mut app.mode, Mode::Normal) else {
            panic!()
        };
        let index = state
            .rows
            .iter()
            .position(|row| row.label == "beta")
            .unwrap();
        app.click_palette_row(
            state,
            index,
            false,
            ratatui::crossterm::event::KeyModifiers::NONE,
        );
        assert!(desk.poll(&mut app));
        assert_eq!(app.session_name, "beta");
        assert_eq!(app.agent_pane().unwrap().shell_chat(), id);
        assert!(!app.denied_remote_tool(id, "a", "read_file"));
        let (_server, link) = crate::agent_remote::server_for_tests();
        app.local_link = Some(link);
        let (lines, stamp) = app.command_review(id, &json!({"command":"pwd"}));
        assert!(lines[0].contains("beta") && lines[1].contains("project-b"));
        assert!(matches!(stamp, Some(AgentFileReview::Command(_))));
        app.execute("agent.new_chat", vec![]).unwrap();
        let new = app.agent_pane().unwrap().shell_chat();
        assert!(app.denied_remote_tool(new, "a", "read_file"));
        assert!(!app.denied_remote_tool(id, "a", "read_file"));
        let (lines, _) = app.command_review(new, &json!({"command":"pwd"}));
        assert!(lines[1].contains("project-a"));
        app.show_agent_chat(id, None).unwrap();
        app.save_chats().unwrap();
        drop(desk);
        drop(app);
        let mut restored = App::new_with_agent(&a, &fake);
        let mut desk = Desk::default();
        desk.start_agent(&mut restored).unwrap();
        let pane = restored.agent_pane().unwrap();
        assert_eq!(pane.chats().len(), 2);
        assert!(!pane.remote_access());
        assert!(pane.save_state().to_string().contains("global reply"));
        restored.execute("agent.chats", vec![]).unwrap();
        assert!(
            matches!(&restored.mode,Mode::Palette(s) if s.rows.iter().any(|r|r.label.contains("global question")))
        );
    }
}

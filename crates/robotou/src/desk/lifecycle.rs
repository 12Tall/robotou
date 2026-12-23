//! The main window owns the session list. Each session keeps its own data and lock.
use super::{App, Desk, ExitAction, Mode, Reopen};
use crate::workspaces::{self, SessionLock};
use robotou_core::{t, Confirm, CONFIRMED};
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq)]
pub(crate) struct ExitPlan {
    sessions: Vec<(u64, String, Vec<String>)>,
    restart: bool,
}

#[derive(Serialize, Deserialize)]
struct OpenSessions {
    active: String,
    tabs: Vec<String>,
}

impl Desk {
    fn plan(&self, app: &App, restart: bool) -> ExitPlan {
        let mut sessions: Vec<_> = self
            .parked
            .iter()
            .chain([app])
            .map(|a| (a.desk.id, a.session_name.clone(), a.unsaved_files()))
            .collect();
        sessions.sort_by_key(|session| session.0);
        ExitPlan { sessions, restart }
    }

    pub(crate) fn remember_open(&self, app: &App) -> anyhow::Result<()> {
        let mut slots: Vec<_> = self.parked.iter().chain([app]).collect();
        slots.sort_by_key(|slot| slot.desk.id);
        let tabs = slots.iter().map(|a| a.session_name.clone()).collect();
        let state = OpenSessions {
            active: app.session_name.clone(),
            tabs,
        };
        workspaces::save_open_sessions(&app.session_name, &serde_json::to_vec(&state)?)
    }

    pub(crate) fn restore_open(&mut self, app: &mut App) {
        let Some(path) = workspaces::data_file("open-sessions.json") else {
            return;
        };
        let Ok(data) = std::fs::read(path) else {
            return;
        };
        let Ok(state) = serde_json::from_slice::<OpenSessions>(&data) else {
            return;
        };
        if !state.active.eq_ignore_ascii_case(&app.session_name) {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        for name in state.tabs {
            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            if name.eq_ignore_ascii_case(&app.session_name) {
                app.desk.attach();
                continue;
            }
            // Deleted sessions and sessions held by another process stay closed.
            let Ok(Some(existing)) = workspaces::resolve_session_name(&name) else {
                continue;
            };
            let Ok((session, lock)) = SessionLock::acquire_resolved(&existing) else {
                continue;
            };
            if !matches!(workspaces::resolve_session_name(&session), Ok(Some(_))) {
                continue;
            }
            let mut other = crate::persist::start_with_setup(
                &session,
                false,
                app.local_link.clone(),
                Some(lock),
                Reopen::Saved,
                false,
                |slot| {
                    slot.desk.cache_owners = app.desk.cache_owners.clone();
                    slot.desk.parked = true;
                },
            );
            other.desk.attach();
            other.set_application_focused(false);
            if let Some(hub) = &self.sync {
                hub.manage_mail(&mut other, false);
            }
            self.parked.push(other);
        }
        self.sync(app);
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn request_exit(&self, app: &mut App) {
        if matches!(app.mode, Mode::Confirm(_) | Mode::TransferConfirm(_)) {
            return;
        }
        self.ask_exit(app, self.plan(app, false));
    }

    fn ask_exit(&self, app: &mut App, plan: ExitPlan) {
        let mut items = Vec::new();
        let mut dirty = false;
        for (_, name, unsaved) in &plan.sessions {
            items.push(name.clone());
            dirty |= !unsaved.is_empty();
            items.extend(unsaved.iter().map(|file| format!("  {file}")));
        }
        let mut message = if plan.restart {
            t!("The update is installed. Restart restores open sessions. Temporary terminals will close.")
        } else {
            t!("All sessions and their terminals will close. Open sessions will return at the next launch.")
        };
        if dirty {
            message.push(' ');
            message.push_str(&t!(
                "These files have unsaved changes; quitting loses them."
            ));
        }
        app.ask_then(
            Confirm {
                title: if plan.restart {
                    t!("Restart Robotou now?")
                } else {
                    t!("Quit Robotou and all sessions?")
                },
                message,
                items,
                yes: if plan.restart {
                    t!("Restart")
                } else {
                    t!("Quit")
                },
                command: "app.quit".into(),
                args: vec![],
            },
            crate::confirm::Then::ExitDesk(plan),
        );
    }

    /// Only restart after a successful install. Never discard edits in a parked tab.
    pub(crate) fn finish_exit(&mut self, app: &mut App) -> bool {
        let plan = if let Some(plan) = app.desk.confirmed_exit.take() {
            if plan != self.plan(app, plan.restart) {
                app.alert(t!("Sessions changed. Review them before quitting."));
                return false;
            }
            plan
        } else {
            if !self.parked.iter().chain([&*app]).any(|a| a.updates.restart)
                || !matches!(app.mode, Mode::Normal)
                || app.modal.is_some()
            {
                return false;
            }
            for slot in self.parked.iter_mut().chain([&mut *app]) {
                slot.updates.restart = false;
            }
            if !self.can_restart {
                app.notify(t!("Update installed. Restart Robotou to use it."));
                return false;
            }
            let plan = self.plan(app, true);
            if plan.sessions.iter().any(|(_, _, files)| !files.is_empty())
                || self.parked.iter().chain([&*app]).any(|a| {
                    a.panes
                        .get(&a.docks.terminal)
                        .is_some_and(|p| p.terminal_exit_options().1)
                })
            {
                self.ask_exit(app, plan);
                return false;
            }
            plan
        };
        if let Err(err) = self.shutdown_sessions(app, plan.restart) {
            app.alert(err.to_string());
            return false;
        }
        self.exit_action = Some(if plan.restart {
            ExitAction::Restart
        } else {
            ExitAction::Quit
        });
        true
    }

    fn shutdown_sessions(&mut self, app: &mut App, restart: bool) -> anyhow::Result<()> {
        // Validate and persist every slot before starting any teardown.
        for slot in self.parked.iter_mut().chain([&mut *app]) {
            if slot.transfer_running() || slot.replace_is_applying() || slot.updates.installing() {
                anyhow::bail!(t!("wait for the operation to finish first"));
            }
            slot.remote_file_ops_ready_to_leave()
                .map_err(anyhow::Error::msg)?;
            slot.save_now()?;
        }
        self.remember_open(app)?;
        for slot in self.parked.iter_mut().chain([app]) {
            #[cfg(any(target_os = "linux", windows))]
            slot.close_project_window();
            slot.run_command(
                if restart { "app.detach" } else { "app.quit" },
                vec![CONFIRMED.into()],
            );
            anyhow::ensure!(slot.quit, t!("wait for the operation to finish first"));
            #[cfg(any(target_os = "linux", windows))]
            slot.clear_owned_drafts();
            slot.plugins.stop_all();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exiting_a_fallback_or_forgotten_session_preserves_the_startup_choice() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new_default();
        let _data = workspaces::test_data_dir(dir.path());
        let desk = Desk::default();
        let marker = dir.path().join("last-session");
        let tabs = dir.path().join("open-sessions.json");
        app.session_name = "Work".into();
        workspaces::set_last_session("work").unwrap();
        desk.remember_open(&app).unwrap();
        let saved = std::fs::read(&tabs).unwrap();
        let state: OpenSessions = serde_json::from_slice(&saved).unwrap();
        assert_eq!(state.active, "Work");

        app.session_name = "fallback".into();
        desk.remember_open(&app).unwrap();
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "work");
        assert_eq!(std::fs::read(&tabs).unwrap(), saved);
        std::fs::remove_file(&marker).unwrap();
        desk.remember_open(&app).unwrap();
        assert!(!marker.exists());
        assert_eq!(std::fs::read(&tabs).unwrap(), saved);
    }

    #[test]
    fn queued_events_after_shutdown_cannot_activate_a_parked_session() {
        use crate::run::{advance, Step};
        use ratatui::crossterm::event::Event;
        for restart in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = App::new_default();
            let mut other = App::new_default();
            let _data = workspaces::test_data_dir(dir.path());
            app.session_name = "One".into();
            other.session_name = "Two".into();
            app.desk.attach();
            other.desk.attach();
            let mut desk = Desk::default();
            desk.parked.push(other);
            desk.sync(&mut app);
            workspaces::set_last_session("One").unwrap();
            app.desk.confirmed_exit = Some(desk.plan(&app, restart));
            assert!(matches!(advance(&mut app, &mut desk, None), Step::Exit));
            for event in [None, Some(Event::FocusLost)] {
                let step = advance(&mut app, &mut desk, event);
                let marker = dir.path().join("last-session");
                assert_eq!(std::fs::read_to_string(marker).unwrap(), "One");
                assert!(matches!(step, Step::Exit));
            }
            let action = if restart {
                ExitAction::Restart
            } else {
                ExitAction::Quit
            };
            assert_eq!(desk.exit_action, Some(action));
            assert_eq!(app.session_name, "One");
            assert_eq!(desk.parked.len(), 1);
        }
    }

    #[test]
    fn exit_rechecks_each_tab_and_cancel_preserves_the_desk() {
        let mut app = App::new_default();
        let mut other = App::new_default();
        other.desk.attach();
        other.session_name = "second".into();
        let mut desk = Desk::default();
        desk.parked.push(other);
        desk.sync(&mut app);
        let plan = desk.plan(&app, false);
        desk.ask_exit(&mut app, plan);
        app.answer_confirm(false);
        assert!(!desk.finish_exit(&mut app));
        assert!(!app.quit && !desk.parked[0].quit);
        let plan = desk.plan(&app, false);
        desk.ask_exit(&mut app, plan);
        desk.parked[0].session_name = "changed".into();
        app.answer_confirm(true);
        assert!(!desk.finish_exit(&mut app));
        assert!(!app.quit && !desk.parked[0].quit);
    }

    #[test]
    fn restart_waits_for_unsaved_parked_editor_and_can_be_cancelled() {
        use ratatui::crossterm::event::KeyCode;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("doc.txt");
        std::fs::write(&path, "old").unwrap();
        let mut other = App::new_with_root(dir.path());
        other.open_file(path.clone());
        other.handle_key(KeyCode::Char('x').into());
        assert!(!other.unsaved_files().is_empty());
        other.updates.restart = true;
        let mut app = App::new_default();
        let mut desk = Desk {
            can_restart: true,
            ..Desk::default()
        };
        desk.parked.push(other);
        desk.sync(&mut app);
        assert!(!desk.finish_exit(&mut app));
        assert!(matches!(app.mode, Mode::Confirm(_)));
        app.answer_confirm(false);
        assert!(!desk.finish_exit(&mut app));
        assert!(desk.exit_action.is_none() && !app.quit && !desk.parked[0].quit);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "old");
    }
}

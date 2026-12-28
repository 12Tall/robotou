//! Automatic workspace mount, independent of the manual F6 mount.
use super::*;
use std::path::{Component, Path};

pub(super) fn name(root: &Path) -> Result<&str> {
    if !root.is_absolute()
        || root.as_os_str().len() > 4096
        || root
            .components()
            .any(|part| matches!(part, Component::ParentDir) || part.as_os_str() == ".drive")
    {
        return Err(Error::Destination);
    }
    root.file_name()
        .and_then(|v| v.to_str())
        .filter(|v| mount::writable_name(v))
        .ok_or(Error::Name)
}

impl Target {
    // The Files pane cursor is a copy destination, never the mount root.
    fn workspace(app: &App) -> Self {
        Self {
            generation: app.workspace_generation,
            root: app.files_root(),
            folder: RelPath::root(),
            remote: app.transfer_host().map(Box::new),
            link_generation: app
                .remote
                .workspace
                .as_ref()
                .and_then(|ws| ws.host_link())
                .map(|l| l.generation()),
        }
    }

    pub(super) fn workspace_root(&self) -> &Path {
        self.remote
            .as_ref()
            .map_or(self.root.as_path(), |host| Path::new(&host.root))
    }
}

#[derive(Default)]
pub(crate) struct WorkspaceDrive {
    active: Option<mount::Mount>,
    // Remember failed attempts to avoid repeated mkdir requests or SSH prompts.
    failed: Option<Target>,
    next_check: Option<Instant>,
}

impl App {
    fn workspace_mount_failed(&mut self, error: Error) {
        let target = Target::workspace(self);
        let host = if target.remote.is_some() {
            "SSH"
        } else {
            tr("Local")
        };
        self.quark_workspace.failed = Some(target);
        self.notify(format!(
            "{} · {} {} {}",
            host,
            tr("Could not mount .drive."),
            error.text(),
            tr("Press F5 in Quark Drive to retry.")
        ));
    }

    fn refresh_workspace_drive(&mut self) {
        if let Some(pane) = self
            .panes
            .get_mut(&self.docks.files)
            .and_then(|p| (p.as_mut() as &mut dyn Any).downcast_mut::<FilesPane>())
        {
            pane.refresh();
        }
    }

    pub(crate) fn poll_workspace_drive(&mut self) -> bool {
        let enabled = cfg!(target_os = "linux")
            && crate::addons::quark_workspace_enabled()
            && crate::addons::is_enabled("quark");
        if !enabled
            || self.remote.opening_outstanding()
            || !robotou_quark_addon::Client::local().is_ok_and(|c| c.session_available())
        {
            let changed = self.quark_workspace.active.is_some();
            self.quark_workspace = WorkspaceDrive::default();
            if changed {
                self.refresh_workspace_drive();
            }
            return changed;
        }
        if let Some(mut active) = self.quark_workspace.active.take() {
            if !active.target.same_workspace(self) || active.target.root != self.files_root() {
                drop(active);
                self.quark_workspace = WorkspaceDrive::default();
                return true;
            }
            let event = active.poll(self);
            if let Err(error) = event {
                self.refresh_workspace_drive();
                self.workspace_mount_failed(if active.ready && error == Error::Mount {
                    Error::MountDisconnected
                } else {
                    error
                });
                return true;
            }
            self.quark_workspace.active = Some(active);
            match event {
                Ok(Some(mount::Event::Ready)) => {
                    self.refresh_workspace_drive();
                    self.notify(tr("Quark Drive mounted at .drive").to_owned());
                }
                Ok(Some(mount::Event::Failed(path))) => {
                    let mut warning = Error::Write.text().to_owned();
                    if let Some(path) = path {
                        warning.push_str(&format!("  {}  {}", tr("Local draft"), path.display()));
                    }
                    self.alert(warning);
                }
                _ => return false,
            }
            return true;
        }
        let now = Instant::now();
        if self.quark_workspace.next_check.is_some_and(|t| now < t) {
            return false;
        }
        self.quark_workspace.next_check = Some(now + Duration::from_secs(1));
        let target = Target::workspace(self);
        if self.quark_workspace.failed.as_ref() == Some(&target) {
            return false;
        }
        self.quark_workspace.failed = None;
        match mount::Mount::workspace(self, target) {
            Ok(active) => self.quark_workspace.active = Some(active),
            Err(error) => self.workspace_mount_failed(error),
        }
        true
    }
}

impl WorkspaceDrive {
    pub(super) fn retry_failed(&mut self) {
        if self.failed.take().is_some() {
            self.next_check = None;
        }
    }

    pub(super) fn protects(&self, folder: &Folder, item: &Entry) -> bool {
        let Some(active) = &self.active else {
            return false;
        };
        if !item.dir {
            return false;
        }
        match folder.as_slice() {
            [] => item.name == "Robotou",
            [(_, base)] if base == "Robotou" => active
                .target
                .workspace_root()
                .file_name()
                .is_some_and(|v| v == item.name.as_str()),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quark_refresh_retries_a_failed_mount_once() {
        let mut app = App::new_default();
        let mut picker = Picker::default();
        app.workspace_mount_failed(Error::MountDevice);
        app.quark_workspace.next_check = Some(Instant::now() + Duration::from_secs(30));
        let repeat =
            KeyEvent::new_with_kind(KeyCode::F(5), KeyModifiers::NONE, KeyEventKind::Repeat);
        picker.key(repeat, &mut app);
        assert!(app.quark_workspace.failed.is_some());
        picker.key(KeyCode::F(5).into(), &mut app);
        assert!(app.quark_workspace.failed.is_none());
        assert!(app.quark_workspace.next_check.is_none());
        let pending = Some(Instant::now());
        app.quark_workspace.next_check = pending;
        app.quark_workspace.retry_failed();
        assert_eq!(app.quark_workspace.next_check, pending);
    }
}

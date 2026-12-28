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

    fn location(&self) -> String {
        let host = self.remote.as_ref().map_or_else(
            || tr("Local").to_owned(),
            |h| format!("SSH · {}", h.destination),
        );
        format!(
            "{host} · {}",
            self.workspace_root().join(".drive").display()
        )
        .replace(char::is_control, "�")
    }

    pub(super) fn workspace_client(&self, app: &App) -> Result<robotou_server::Client> {
        let (client, generation) = app
            .remote
            .workspace
            .as_ref()
            .and_then(|ws| ws.host_link())
            .and_then(|link| link.pin_connected())
            .ok_or(Error::MountDisconnected)?;
        if self.remote.is_none()
            || self.link_generation != Some(generation)
            || !self.same_workspace(app)
        {
            return Err(Error::Destination);
        }
        Ok(client)
    }

    fn verify_mount(&self, app: &App) -> Result<Receiver<Result<()>>> {
        let client = self
            .remote
            .as_ref()
            .map(|_| self.workspace_client(app))
            .transpose()?;
        let root = self.workspace_root().to_owned();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("quark-check".into())
            .spawn(move || {
                // A brief filesystem or RPC hiccup should not detach a live mount.
                let mut result = check_mount(client.as_ref(), &root);
                for delay in [200, 600] {
                    if result != Err(Error::MountInvisible) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(delay));
                    result = check_mount(client.as_ref(), &root);
                }
                let _ = tx.send(result);
            })
            .map_err(|_| Error::Local)?;
        Ok(rx)
    }
}

// OPEN only confirms the helper's view. Also check the path through the
// workspace's filesystem before telling the user that the drive is available.
pub(super) fn check_mount(client: Option<&robotou_server::Client>, root: &Path) -> Result<()> {
    if let Some(client) = client {
        let root = root.to_str().ok_or(Error::MountRoot)?;
        let failed = || {
            if client.is_closed() {
                Error::MountDisconnected
            } else {
                Error::MountInvisible
            }
        };
        // Check both views. A listable empty directory can be left behind
        // after unmount. The trailing slash follows the legacy symlink.
        client.fs_list(root, ".drive", true).map_err(|_| failed())?;
        let stat = client
            .run(
                &[
                    "/bin/sh",
                    "-c",
                    "PATH=/usr/bin:/bin; exec stat -f -c %t .drive/",
                ]
                .map(String::from),
                root,
                &Default::default(),
                &[],
                Duration::from_secs(5),
            )
            .map_err(|_| failed())?;
        // Linux FUSE_SUPER_MAGIC in hex, also when the workspace is on FUSE.
        if stat.code != Some(0) || stat.stdout.trim_ascii() != b"65735546" {
            return Err(failed());
        }
    } else {
        let point = root.join(".drive");
        if !point.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(Error::MountInvisible);
        }
        #[cfg(target_os = "linux")]
        if !rustix::fs::statfs(&point)
            .is_ok_and(|s| s.f_type as u64 == libc::FUSE_SUPER_MAGIC as u64)
        {
            return Err(Error::MountInvisible);
        }
        std::fs::read_dir(point).map_err(|_| Error::MountInvisible)?;
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct WorkspaceDrive {
    active: Option<mount::Mount>,
    checking: Option<Receiver<Result<()>>>,
    recheck: bool,
    // Remember failed attempts to avoid repeated mkdir requests or SSH prompts.
    failed: Option<Target>,
    next_check: Option<Instant>,
}

impl App {
    pub(crate) fn quark_drive_title(&self) -> String {
        let drive = &self.quark_workspace;
        let status = if let Some(active) = drive.active.as_ref() {
            if active.ready && drive.checking.is_none() && !drive.recheck {
                format!("{} · {}", tr("Mounted"), active.target.location())
            } else {
                format!("{} · {}", tr("Checking .drive…"), active.target.location())
            }
        } else if let Some(target) = drive.failed.as_ref() {
            format!(
                "{} · {}",
                tr(".drive failed · F5 to retry"),
                target.location()
            )
        } else if !crate::addons::quark_workspace_enabled() {
            tr(".drive disabled").to_owned()
        } else {
            tr(".drive not mounted").to_owned()
        };
        format!("{} · {status}", tr("Quark Drive"))
    }

    fn workspace_mount_failed(&mut self, error: Error) {
        let target = Target::workspace(self);
        let host = target.location();
        self.quark_workspace.checking = None;
        self.quark_workspace.recheck = false;
        self.quark_workspace.failed = Some(target);
        self.notify(format!(
            "{} {} {} · {}",
            tr("Could not mount .drive."),
            tr("Press F5 in Quark Drive to retry."),
            error.text(),
            host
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

    fn detach_workspace_drive(&mut self) -> bool {
        let previous = std::mem::take(&mut self.quark_workspace);
        let Some(active) = previous.active else {
            return previous.failed.is_some();
        };
        if active.ready && previous.checking.is_none() {
            self.notify(format!(
                "{} · {}",
                tr("Workspace drive detached"),
                active.target.location()
            ));
        }
        drop(active);
        self.refresh_workspace_drive();
        true
    }

    pub(crate) fn poll_workspace_drive(&mut self) -> bool {
        let enabled = cfg!(target_os = "linux")
            && crate::addons::quark_workspace_enabled()
            && crate::addons::is_enabled("quark");
        if !enabled
            || self.remote.opening_outstanding()
            || !robotou_quark_addon::Client::local().is_ok_and(|c| c.session_available())
        {
            return self.detach_workspace_drive();
        }
        if let Some(mut active) = self.quark_workspace.active.take() {
            if !active.target.same_workspace(self) || active.target.root != self.files_root() {
                self.quark_workspace.active = Some(active);
                return self.detach_workspace_drive();
            }
            let event = active.poll(self).and_then(|event| {
                if matches!(event, Some(mount::Event::Ready)) || self.quark_workspace.recheck {
                    self.quark_workspace.recheck = false;
                    if self.quark_workspace.checking.is_none() {
                        self.quark_workspace.checking = Some(active.target.verify_mount(self)?);
                    }
                    if matches!(event, Some(mount::Event::Ready)) {
                        return Ok(None);
                    }
                }
                if event.is_none() {
                    if let Some(rx) = &self.quark_workspace.checking {
                        match rx.try_recv() {
                            Ok(result) => {
                                result?;
                                self.quark_workspace.checking = None;
                                return Ok(Some(mount::Event::Ready));
                            }
                            Err(TryRecvError::Disconnected) => return Err(Error::MountInvisible),
                            Err(TryRecvError::Empty) => (),
                        }
                    }
                }
                Ok(event)
            });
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
                    self.notify(format!(
                        "{} · {}",
                        tr("Quark Drive mounted at .drive"),
                        Target::workspace(self).location()
                    ));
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
        // An opening or reconnecting link has no client yet. Do not latch a
        // failed attempt or initiate another SSH login while waiting for it.
        if self
            .remote
            .workspace
            .as_ref()
            .and_then(|ws| ws.host_link())
            .is_some_and(|link| link.pin_connected().is_none())
        {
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
    pub(super) fn refresh_mount(&mut self) {
        if self.active.as_ref().is_some_and(|m| m.ready) && self.checking.is_none() {
            self.recheck = true;
        }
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
        let title = app.quark_drive_title();
        assert!(title.contains("F5") && title.contains(".drive"));
        assert!(title.contains(&Target::workspace(&app).location()));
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
        app.quark_workspace.refresh_mount();
        assert_eq!(app.quark_workspace.next_check, pending);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn quark_visibility_requires_a_mount_at_the_workspace_root() {
        let work = tempfile::tempdir().unwrap();
        assert_eq!(check_mount(None, work.path()), Err(Error::MountInvisible));
        std::fs::create_dir(work.path().join(".drive")).unwrap();
        assert_eq!(check_mount(None, work.path()), Err(Error::MountInvisible));
    }
}

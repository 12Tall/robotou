//! Optional workspace mount, independent of the manual F6 mount.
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

pub(super) struct Prompt {
    target: Target,
    enable: bool,
    pub selected: usize,
}

impl Prompt {
    pub fn header(&self) -> String {
        self.target.location()
    }

    pub fn rows(&self) -> Vec<String> {
        let action = if self.enable {
            tr("Mount .drive read-write")
        } else {
            tr("Unmount .drive")
        };
        let mut rows = vec![tr("Cancel").into(), action.into()];
        if let Ok(folder) = name(self.target.workspace_root()) {
            rows.push(format!("quark:/Robotou/{folder}"));
        }
        if self.enable {
            rows.push(tr("Same-name workspaces share files.").into());
        }
        rows
    }
}

impl Picker {
    pub(super) fn workspace_prompt(&mut self, app: &App) {
        let target = Target::workspace(app);
        if !target.same_workspace(app) || name(target.workspace_root()).is_err() {
            self.error = Some(Error::Destination);
            return;
        }
        self.workspace = Some(Prompt {
            target,
            enable: !app.quark_workspace.enabled(),
            selected: 0,
        });
    }

    pub(super) fn workspace_key(&mut self, key: KeyEvent, app: &mut App) {
        match key.code {
            KeyCode::Up | KeyCode::Home | KeyCode::BackTab => self.choose(0),
            KeyCode::Down | KeyCode::End | KeyCode::Tab => self.choose(1),
            KeyCode::Enter | KeyCode::Esc if key.kind == KeyEventKind::Press => {
                let prompt = self.workspace.take().unwrap();
                if key.code == KeyCode::Esc || prompt.selected == 0 {
                    return;
                }
                if !prompt.target.same_workspace(app) || prompt.target.root != app.files_root() {
                    self.error = Some(Error::Destination);
                    return;
                }
                if !prompt.enable {
                    app.detach_workspace_drive();
                }
                let drive = &mut app.quark_workspace;
                drive.choice = (prompt.enable != crate::addons::quark_workspace_enabled())
                    .then_some((prompt.target, prompt.enable));
                drive.refresh_mount();
                drive.next_check = None;
            }
            _ => (),
        }
    }
}

#[derive(Default)]
pub(crate) struct WorkspaceDrive {
    // An explicit choice is scoped to the confirmed workspace and SSH link.
    choice: Option<(Target, bool)>,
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
        } else if !drive.enabled() {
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

    fn refresh_workspace_drive(&mut self, mounted: bool) {
        if let Some(pane) = self
            .panes
            .get_mut(&self.docks.files)
            .and_then(|p| (p.as_mut() as &mut dyn Any).downcast_mut::<FilesPane>())
        {
            pane.set_workspace_drive_mounted(mounted);
        }
    }

    fn detach_workspace_drive(&mut self) -> bool {
        let mut previous = std::mem::take(&mut self.quark_workspace);
        self.quark_workspace.choice = previous.choice.take();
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
        self.refresh_workspace_drive(false);
        true
    }

    pub(crate) fn poll_workspace_drive(&mut self) -> bool {
        if self
            .quark_workspace
            .choice
            .as_ref()
            .is_some_and(|(target, on)| {
                *on == crate::addons::quark_workspace_enabled()
                    || !target.same_workspace(self)
                    || target.root != self.files_root()
            })
        {
            self.quark_workspace.choice = None;
        }
        if self.quark_workspace.enabled() && !crate::addons::is_enabled("quark") {
            self.quark_workspace.choice = None;
            return self.detach_workspace_drive();
        }
        if !self.quark_workspace.enabled()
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
                self.refresh_workspace_drive(false);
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
                    self.refresh_workspace_drive(true);
                    self.notify(format!(
                        "{} · {}",
                        tr("Quark Drive mounted at .drive"),
                        Target::workspace(self).location()
                    ));
                }
                Ok(Some(mount::Event::Failed(warning))) => self.alert(warning),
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
    fn enabled(&self) -> bool {
        cfg!(target_os = "linux")
            && self
                .choice
                .as_ref()
                .map_or_else(crate::addons::quark_workspace_enabled, |(_, on)| *on)
    }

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

    #[test]
    fn workspace_prompt_requires_confirmation_and_does_not_follow_a_new_ssh_link() {
        let mut app = crate::remote_tests::quark_workspace();
        crate::addons::configure("[addons.quark]\nauto_mount=false").unwrap();
        let mut picker = Picker::default();
        picker.key(KeyCode::F(8).into(), &mut app);
        assert!(picker.header().contains("SSH") && picker.header().contains(".drive"));
        assert_eq!(picker.rows()[0], tr("Cancel"));
        picker.key(KeyCode::Enter.into(), &mut app);
        assert!(!app.quark_workspace.enabled());
        picker.key(KeyCode::F(8).into(), &mut app);
        assert_eq!(picker.setup_click(1, 2), Some(false));
        assert_eq!(picker.setup_click(1, 1), Some(true));
        picker.key(KeyCode::Enter.into(), &mut app);
        assert!(app.quark_workspace.enabled());
        assert!(!crate::addons::quark_workspace_enabled());
        picker.key(KeyCode::F(8).into(), &mut app);
        assert_eq!(picker.rows()[1], tr("Unmount .drive"));
        picker.key(KeyCode::Down.into(), &mut app);
        app.workspace_generation += 1;
        picker.key(KeyCode::Enter.into(), &mut app);
        assert_eq!(picker.error, Some(Error::Destination));
        app.poll_workspace_drive();
        assert!(!app.quark_workspace.enabled());
    }
}

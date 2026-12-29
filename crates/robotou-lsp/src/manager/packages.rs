//! Package operations are bound to the installer that was active when they started.
use super::*;
use crate::install::{self, InstallSpec, Platform};

pub(super) struct Removal {
    language: String,
    answer: Receiver<io::Result<()>>,
}

pub(super) type Lookup = Receiver<io::Result<HashMap<String, CatalogState>>>;

impl From<&InstallSpec> for InstallKey {
    fn from(spec: &InstallSpec) -> Self {
        Self {
            server: spec.server,
            folder: spec.folder(),
        }
    }
}

impl LspManager {
    pub fn package_plan(&self, language: &str) -> Result<InstallSpec, String> {
        let platform = match &self.remote {
            None => Platform::current(),
            Some((_, _, Some(host))) => host.platform.clone(),
            Some((_, _, None)) => return Err(t!("no connection to the host's robotou server")),
        };
        self.install_plan(language, &platform).map(|(spec, _)| spec)
    }

    pub fn package_removing(&self, language: &str) -> bool {
        install::spec(language).is_some_and(|s| self.removing.contains_key(&s.into()))
    }

    pub fn package_installing(&self, language: &str) -> bool {
        install::spec(language).is_some_and(|s| self.installing.contains_key(&s.into()))
    }

    pub fn package_running(&self, language: &str) -> bool {
        self.servers.iter().any(|(key, server)| {
            key.0 == language
                && server.state == ServerState::Running
                && self.is_remote_key(key) == self.remote.is_some()
        })
    }

    pub fn checking_packages(&self) -> bool {
        self.lookup.is_some()
    }

    /// A PATH hit takes precedence on the host. Never infer a managed copy from a PATH hit.
    pub fn refresh_packages(&mut self) {
        let Some((_, _, Some(host))) = &self.remote else {
            return;
        };
        if self.checking_packages() || !self.installing.is_empty() || !self.removing.is_empty() {
            return;
        }
        let resolve = host.resolve.clone();
        let candidates = self
            .config
            .languages()
            .filter_map(|(language, _)| {
                let server = self.config.server(language)?;
                Some((
                    language.to_owned(),
                    server.command[0].clone(),
                    self.config.built_in(language),
                    self.config.legacy_jx(language),
                    !server.command_overridden && install::spec(language).is_some(),
                ))
            })
            .collect::<Vec<_>>();
        let (tx, rx) = channel();
        self.lookup = Some(rx);
        std::thread::spawn(move || {
            let result = candidates
                .into_iter()
                .map(|(language, command, built_in, legacy_jx, managed)| {
                    let state = if built_in {
                        if resolve(&language, &command, true)?.is_some() {
                            CatalogState::BuiltIn
                        } else {
                            CatalogState::LocalBuffer
                        }
                    } else if resolve(&language, &command, false)?.is_some() {
                        CatalogState::Found
                    } else if legacy_jx {
                        CatalogState::LocalBuffer
                    } else if managed && resolve(&language, &command, true)?.is_some() {
                        CatalogState::Installed
                    } else {
                        CatalogState::Missing
                    };
                    Ok((language, state))
                })
                .collect();
            let _ = tx.send(result);
        });
    }

    fn check_idle(&self, language: &str) -> io::Result<()> {
        if self.package_installing(language) || self.package_removing(language) {
            return Err(io::Error::other(t!("Package operation in progress")));
        }
        Ok(())
    }

    pub fn remove_package(&mut self, language: &str) -> io::Result<()> {
        self.check_idle(language)?;
        let spec = self.package_plan(language).map_err(io::Error::other)?;
        let remote = self.remote.as_ref().and_then(|(_, _, host)| host.clone());
        let (tx, rx) = channel();
        let job = robotou_core::jobs::Job::new(t!("Removing {language}", language));
        self.new_jobs.push(job.watch());
        self.lookup = None;
        self.removing.insert(
            (&spec).into(),
            Removal {
                language: language.to_owned(),
                answer: rx,
            },
        );
        std::thread::spawn(move || {
            let _job = job;
            let result = match remote {
                Some(host) => (host.uninstall)(spec.language),
                None => install::uninstall(&spec),
            };
            let _ = tx.send(result);
        });
        Ok(())
    }

    pub(super) fn forget_package(&mut self, key: &InstallKey) {
        self.remote_states.retain(|language, _| {
            !install::spec(language).is_some_and(|s| InstallKey::from(s) == *key)
        });
    }

    pub(super) fn poll_packages(&mut self) {
        if let Some(answer) = self.lookup.as_ref().and_then(receive) {
            self.lookup = None;
            self.remote_states.clear();
            match answer {
                Ok(states) => {
                    self.remote_states.extend(states);
                    self.out.push(LspReply::Status {
                        message: t!("Language servers refreshed"),
                    });
                }
                Err(error) => self.out.push(LspReply::Error {
                    message: error.to_string(),
                }),
            }
        }
        let mut finished = Vec::new();
        self.removing.retain(|key, removal| {
            let Some(result) = receive(&removal.answer) else {
                return true;
            };
            finished.push((key.clone(), removal.language.clone(), result));
            false
        });
        for (key, language, result) in finished {
            match result {
                Ok(()) => {
                    self.forget_package(&key);
                    self.out.push(LspReply::Status {
                        message: t!("uninstalled the {language} server", language),
                    });
                }
                Err(error) => self.out.push(LspReply::Error {
                    message: error.to_string(),
                }),
            }
        }
    }

    pub(super) fn prepare_uninstall(&mut self, language: &str) -> io::Result<()> {
        self.check_idle(language)?;
        self.lookup = None;
        Ok(())
    }
}

fn receive<T>(rx: &Receiver<io::Result<T>>) -> Option<io::Result<T>> {
    match rx.try_recv() {
        Ok(answer) => Some(answer),
        Err(std::sync::mpsc::TryRecvError::Empty) => None,
        Err(error) => Some(Err(io::Error::other(error))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(manager: &mut LspManager, pending: impl Fn(&LspManager) -> bool) {
        let start = std::time::Instant::now();
        while pending(manager) {
            manager.poll();
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn shared_remote_install_and_failed_refresh_do_not_leave_stale_removal_targets() {
        let root = tempfile::tempdir().unwrap();
        let mut manager = LspManager::new(LspConfig::defaults(), root.path().to_owned());
        manager.set_remote_with_installer(
            root.path().to_owned(),
            Box::new(|_, _, _, _| panic!()),
            Some(RemoteInstaller {
                platform: Platform::new("linux", "x86_64"),
                install: Arc::new(|_, _| Ok("/host/lsp".into())),
                resolve: Arc::new(|_, _, _| Err(io::Error::other("disconnected"))),
                uninstall: Arc::new(|_| panic!()),
            }),
        );
        manager.install("javascript");
        wait(&mut manager, |m| m.package_installing("typescript"));
        let shared = |manager: &LspManager| {
            manager
                .packages()
                .into_iter()
                .find(|(name, _, _)| name == "typescript")
                .unwrap()
                .2
        };
        assert_eq!(shared(&manager), CatalogState::Installed);
        manager.refresh_packages();
        wait(&mut manager, LspManager::checking_packages);
        assert_eq!(shared(&manager), CatalogState::Unchecked);
        manager.set_remote(root.path().to_owned(), Box::new(|_, _, _, _| panic!()));
        assert!(manager.package_plan("typescript").is_err());
        assert!(manager.remove_package("typescript").is_err());
        assert_eq!(shared(&manager), CatalogState::Unchecked);
    }
}

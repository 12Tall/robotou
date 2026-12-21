//! A read-only snapshot for the project scanner. No install or spawn capability
//! is passed to the worker, and an unreachable host is never treated as local.
use super::*;
use crate::install::{self, InstallSpec, Platform};
use std::collections::{BTreeMap, BTreeSet};

pub struct Probe {
    candidates: Vec<(InstallSpec, String)>,
    resolve: Option<Arc<RemoteResolve>>,
}

impl LspManager {
    /// Invalidate outstanding scans and approvals when the installer is replaced.
    pub fn install_target(&self) -> (u64, bool) {
        (self.install_epoch, self.remote.is_some())
    }

    pub fn asks_before_installing(&self) -> bool {
        self.config.install_policy() == crate::InstallPolicy::Ask
    }

    pub fn recommendation_probe(&self) -> Option<Probe> {
        if self.config.install_policy() == crate::InstallPolicy::Never {
            return None;
        }
        let (platform, resolve) = match &self.remote {
            Some((_, _, Some(host))) => (host.platform.clone(), Some(host.resolve.clone())),
            Some((_, _, None)) => return None,
            None => (Platform::current(), None),
        };
        let candidates = self
            .config
            .languages()
            .filter_map(|(language, _)| {
                let (spec, command) = self.install_plan(language, &platform).ok()?;
                if !self.config.server(language)?.install
                    || self.installing.contains_key(&InstallKey {
                        server: spec.server,
                        folder: spec.folder(),
                    })
                    || self.servers.iter().any(|(key, server)| {
                        key.0 == language
                            && server.state == ServerState::Running
                            && self.is_remote_key(key) == self.remote.is_some()
                    })
                {
                    return None;
                }
                Some((spec, command.to_owned()))
            })
            .collect::<Vec<_>>();
        (!candidates.is_empty()).then_some(Probe {
            candidates,
            resolve,
        })
    }
}

impl Probe {
    pub fn eligible(&self, language: &str) -> bool {
        self.candidates
            .iter()
            .any(|(spec, _)| spec.language == language)
    }

    /// One representative language per missing package, in stable server order.
    /// An unsuccessful lookup is not evidence of a missing program.
    pub fn missing(&self, languages: &BTreeSet<&str>) -> io::Result<Vec<&'static str>> {
        let mut missing = BTreeMap::new();
        let local = if self.resolve.is_none() {
            Some(install::host_root()?)
        } else {
            None
        };
        for (spec, command) in &self.candidates {
            if !languages.contains(spec.language) || missing.contains_key(spec.server) {
                continue;
            }
            let found = match (&self.resolve, &local) {
                (Some(resolve), _) => resolve(spec.language, command, true)?.is_some(),
                (_, Some(data)) => {
                    install::resolve_executable(command.as_ref(), data, spec).is_some()
                }
                _ => unreachable!(),
            };
            if !found {
                missing.insert(spec.server, spec.language);
            }
        }
        Ok(missing.into_values().collect())
    }
}

/// Recognize project markers even before a project contains source files.
/// Only relative file names from the workspace backend are inspected.
pub fn project_languages<'a>(names: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'static str> {
    let mut languages = BTreeSet::new();
    for name in names {
        let mut parts = name.rsplit('/');
        let Some(base) = parts.next() else { continue };
        if name.contains('\\')
            || parts.any(|part| {
                matches!(
                    part,
                    "" | "."
                        | ".."
                        | ".git"
                        | ".venv"
                        | "venv"
                        | "node_modules"
                        | "vendor"
                        | "target"
                        | "dist"
                        | "build"
                        | "__pycache__"
                )
            })
        {
            continue;
        }
        let language = match base {
            "Cargo.toml" => Some("rust"),
            "pyproject.toml" | "requirements.txt" | "setup.py" | "Pipfile" => Some("python"),
            "package.json" => Some("javascript"),
            "tsconfig.json" => Some("typescript"),
            "go.mod" => Some("go"),
            "CMakeLists.txt" => {
                languages.insert("cmake");
                Some("cpp")
            }
            "compile_commands.json" => Some("cpp"),
            "composer.json" => Some("php"),
            "Gemfile.lock" => Some("ruby"),
            "package-lock.json" | "pnpm-lock.yaml" => None,
            _ => language_for_path(Path::new(base)),
        };
        if let Some(language) = language {
            languages.insert(language);
        }
    }
    languages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_and_file_names_skip_generated_and_outside_paths() {
        let found = project_languages([
            "Cargo.toml",
            "pyproject.toml",
            "src/lib.rs",
            "go.mod",
            "src/app.tsx",
            "Dockerfile",
            "node_modules/pkg/script.js",
            "dir/target/out.c",
            "foo/.venv/third.sql",
            "../secret.lua",
            "/outside.css",
            "dir/../out.sh",
            "src\\vendor\\a.html",
            "package-lock.json",
        ]);
        assert_eq!(
            found,
            BTreeSet::from(["dockerfile", "go", "python", "rust", "typescript"])
        );
    }

    #[test]
    fn detects_project_languages_once_and_only_offers_managed_servers() {
        let found = project_languages([
            "a.PS1",
            "src/b.psm1",
            "data.psd1",
            "Gemfile.lock",
            "composer.json",
            "views/app.vue",
            "vendor/test.kt",
            "CMakeLists.txt",
        ]);
        assert_eq!(
            found,
            BTreeSet::from(["powershell", "php", "ruby", "vue", "cmake", "cpp"])
        );
        let manager = LspManager::new(LspConfig::defaults(), ".".into());
        let probe = manager.recommendation_probe().unwrap();
        assert!(probe.eligible("powershell"));
        assert!(!probe.eligible("ruby"));
    }

    #[test]
    fn remote_probe_filters_policy_custom_commands_installed_and_shared_packages() {
        let config = LspConfig::from_toml("[lsp.python]\ninstall = false\n[lsp.lua]\nenabled = false\n[lsp.go]\ncommand = ['custom']\n").unwrap();
        let mut manager = LspManager::new(config, ".".into());
        let spawn = || -> Spawner { Box::new(|_, _, _, _| panic!("probe spawned a server")) };
        manager.set_remote("cache".into(), spawn());
        assert!(manager.recommendation_probe().is_none());
        manager.set_remote_with_installer(
            "cache".into(),
            spawn(),
            Some(RemoteInstaller {
                platform: Platform::new("linux", "x86_64"),
                install: Arc::new(|_, _| panic!("probe tried to install")),
                uninstall: Arc::new(|_| panic!("probe tried to remove")),
                resolve: Arc::new(|language, _, private| {
                    assert!(private);
                    match language {
                        "rust" => Ok(Some("/host/bin/rust-analyzer".into())),
                        "javascript" | "typescript" => Ok(None),
                        "bash" => Err(io::Error::other("offline")),
                        _ => panic!("unexpected probe: {language}"),
                    }
                }),
            }),
        );
        let probe = manager.recommendation_probe().unwrap();
        let found =
            project_languages(["x.py", "x.lua", "go.mod", "x.js", "x.ts", "x.rs", "x.java"]);
        assert_eq!(probe.missing(&found).unwrap(), ["javascript"]);
        assert!(probe.missing(&BTreeSet::from(["bash"])).is_err());
        let never = LspConfig::from_toml("[lsp]\ninstall = 'never'").unwrap();
        assert!(LspManager::new(never, ".".into())
            .recommendation_probe()
            .is_none());
    }
}

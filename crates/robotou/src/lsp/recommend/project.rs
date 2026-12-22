//! Project choices live in the user's local profile, never in a checkout or SSH cache.
use super::*;
use robotou_core::session::{atomic_write, AtomicWrite};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Decision {
    #[default]
    Ask,
    Allow,
    Deny,
    Later,
}

#[derive(Default)]
pub(super) struct Project {
    pub directory: Option<PathBuf>,
    pub decision: Decision,
    pub waiting: Vec<&'static str>,
}

impl Target {
    fn decision_path(&self, dir: &Path) -> PathBuf {
        let mut digest = Sha256::new();
        if let Some((destination, profile, root)) = &self.host {
            digest.update(b"ssh\0");
            for value in [destination, profile, root] {
                digest.update((value.len() as u64).to_le_bytes());
                digest.update(value.as_bytes());
            }
        } else {
            digest.update(b"local\0");
            digest.update(self.root.as_os_str().as_encoded_bytes());
        }
        dir.join(format!("{:x}", digest.finalize()))
    }

    fn project_label(&self) -> String {
        match &self.host {
            Some((host, _, root)) => format!("{host}  {root}"),
            None => self.root.display().to_string(),
        }
    }
}

impl Project {
    pub(super) fn load(&mut self, target: &Target) {
        self.waiting.clear();
        self.decision = match self
            .directory
            .as_ref()
            .and_then(|dir| std::fs::read(target.decision_path(dir)).ok())
            .as_deref()
        {
            Some(b"allow\n") => Decision::Allow,
            Some(b"deny\n") => Decision::Deny,
            _ => Decision::Ask,
        };
    }

    fn save(&mut self, target: &Target, allow: bool) -> std::io::Result<()> {
        let dir = self
            .directory
            .as_ref()
            .ok_or(std::io::ErrorKind::NotFound)?;
        atomic_write(
            &target.decision_path(dir),
            if allow { b"allow\n" } else { b"deny\n" },
            AtomicWrite::Replace,
        )?;
        self.decision = if allow {
            Decision::Allow
        } else {
            Decision::Deny
        };
        Ok(())
    }
}

impl App {
    pub(crate) fn set_lsp_project_directory(&mut self, directory: PathBuf) {
        self.recommendations.project.directory = Some(directory);
    }

    pub(in crate::lsp) fn project_lsp_enabled(&self) -> bool {
        self.recommendations.project.directory.is_some() && self.lsp.asks_before_installing()
    }

    pub(in crate::lsp) fn project_lsp_status(&self) -> String {
        match self.recommendations.project.decision {
            Decision::Allow => t!("Automatic downloads allowed for this project"),
            Decision::Deny => t!("Automatic downloads disabled for this project"),
            Decision::Ask | Decision::Later => t!("No download choice saved for this project"),
        }
    }

    // File opens can reveal languages outside the bounded workspace scan.
    pub(in crate::lsp) fn missing_project_server(&mut self, language: &str) {
        let Some(spec) = robotou_lsp::install::spec(language) else {
            return;
        };
        if !self.lsp_target_ready()
            || self.remote.workspace.is_some() != self.lsp.install_target().1
            || !self
                .lsp
                .recommendation_probe()
                .is_some_and(|p| p.eligible(language))
        {
            return;
        }
        let project = &mut self.recommendations.project;
        if matches!(project.decision, Decision::Allow | Decision::Ask)
            && !project.waiting.contains(&spec.language)
        {
            project.waiting.push(spec.language);
        }
    }

    pub(super) fn check_waiting_project(&mut self) -> bool {
        if !self.project_lsp_enabled()
            || self.recommendations.project.waiting.is_empty()
            || !matches!(self.mode, crate::modes::Mode::Normal)
            || self.modal.is_some()
            || !self.application_focused()
        {
            return false;
        }
        let languages = std::mem::take(&mut self.recommendations.project.waiting);
        let target = self.scan_target();
        match self.recommendations.project.decision {
            Decision::Ask => self.show_project_choice(Batch { target, languages }),
            Decision::Allow => {
                self.scan_project(Intent::Approved, Some(Batch { target, languages }))
            }
            Decision::Deny | Decision::Later => return false,
        }
        true
    }

    pub(crate) fn review_lsp_project(&mut self) -> anyhow::Result<()> {
        self.require_lsp_target()?;
        if !self.project_lsp_enabled() {
            bail!(
                "{}",
                t!("Set LSP installation to ask to use project choices.")
            );
        }
        let target = self.scan_target();
        if self
            .recommendations
            .pending
            .as_ref()
            .is_some_and(|p| p.intent == Intent::Approved)
        {
            bail!("{}", t!("Checking project language servers…"));
        }
        self.take_project_check();
        self.recommendations.project.load(&target);
        self.scan_project(Intent::Project, None);
        Ok(())
    }

    pub(super) fn show_project_choice(&mut self, batch: Batch) {
        let mut items: Vec<String> = batch
            .languages
            .iter()
            .filter_map(|lang| robotou_lsp::install::spec(lang))
            .map(|spec| format!("{}  {}", spec.server, spec.version))
            .collect();
        items.sort();
        items.dedup();
        self.ask_then(robotou_core::Confirm {
            title:t!("Automatic LSP downloads for this project?"),
            message:t!("{project}\n{state}\nRemember this choice. Allow installs missing servers now and later for your account on {target}.",
                       project=batch.target.project_label(),state=self.project_lsp_status(),target=self.lsp_target()),
            items,yes:t!("Allow"),command:"lsp.project".into(),args:vec![],
        },crate::confirm::Then::ProjectDownloads(Box::new(batch)));
    }

    pub(crate) fn decide_project_downloads(&mut self, batch: Batch, answer: Option<bool>) {
        if !self.lsp_target_ready()
            || !self.project_lsp_enabled()
            || batch.target != self.scan_target()
            || self.recommendations.pending.is_some()
        {
            self.notify(t!("Workspace changed. Run lsp project again."));
            return;
        }
        let project = &mut self.recommendations.project;
        let Some(allow) = answer else {
            if project.decision == Decision::Ask {
                project.decision = Decision::Later;
            }
            project.waiting.clear();
            return;
        };
        if project.save(&batch.target, allow).is_err() {
            self.alert(t!(
                "Could not save the project choice. No servers were installed."
            ));
            return;
        }
        self.notify(self.project_lsp_status());
        if allow && !batch.languages.is_empty() {
            self.install_recommendations(batch);
        }
    }
}

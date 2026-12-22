//! Background discovery. Only a confirmed batch or a saved project decision
//! may queue an installation. Explicit scans stay read-only.
mod project;
use super::*;
use project::{Decision, Project};
use robotou_lsp::manager::recommend::project_languages;
use std::sync::mpsc::{self, Receiver, TryRecvError};

const FILE_LIMIT: usize = 4096;

#[derive(Debug, PartialEq, Eq, Clone)]
struct Target {
    generation: u64,
    installer: (u64, bool),
    root: PathBuf,
    host: Option<(String, String, String)>,
}

#[derive(Debug, Clone)]
pub(crate) struct Batch {
    target: Target,
    languages: Vec<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Intent {
    Background,
    Scan,
    Review,
    Approved,
    Project,
}

struct Pending {
    target: Target,
    result: Receiver<std::io::Result<Vec<&'static str>>>,
    intent: Intent,
    progress: Option<std::time::Instant>,
}

#[derive(Default)]
pub(crate) struct Recommendations {
    scanned: Option<(u64, (u64, bool))>,
    pending: Option<Pending>,
    project: Project,
}

impl Recommendations {
    /// New user input must not be captured by a late review dialog.
    pub(crate) fn interrupt_review(&mut self) {
        if let Some(pending) = &mut self.pending {
            if matches!(pending.intent, Intent::Review | Intent::Project) {
                pending.intent = Intent::Scan;
            }
        }
    }
}

impl App {
    fn scan_target(&self) -> Target {
        Target {
            generation: self.workspace_generation,
            installer: self.lsp.install_target(),
            root: self.files_root(),
            host: self
                .remote
                .workspace
                .as_ref()
                .map(|ws| (ws.destination.clone(), ws.key.clone(), ws.root.clone())),
        }
    }

    fn scan_project(&mut self, intent: Intent, approved: Option<Batch>) {
        self.recommendations.scanned = Some((self.workspace_generation, self.lsp.install_target()));
        let target = self.scan_target();
        if intent == Intent::Background {
            self.recommendations.project.load(&target);
        }
        let probe = self
            .lsp
            .recommendation_probe()
            .filter(|_| self.lsp.install_target().1 == self.remote.workspace.is_some());
        let Some(probe) = probe else {
            if intent == Intent::Project {
                self.show_project_choice(Batch {
                    target,
                    languages: Vec::new(),
                });
            } else if intent != Intent::Background {
                self.notify(t!("No project language servers to recommend."));
            }
            return;
        };
        let (tx, result) = mpsc::channel();
        let files = self.listed_files();
        std::thread::spawn(move || {
            let check = || {
                // Recheck only the packages named in the dialog, never a newly
                // discovered language, even if the project changed meanwhile.
                if let Some(batch) = approved {
                    return probe.missing(&batch.languages.into_iter().collect());
                }
                let paths = files.list_files(FILE_LIMIT)?;
                let languages =
                    project_languages(paths.iter().take(FILE_LIMIT).map(|path| path.as_str()));
                probe.missing(&languages)
            };
            let _ = tx.send(check());
        });
        self.recommendations.pending = Some(Pending {
            target,
            result,
            intent,
            progress: None,
        });
    }

    fn take_project_check(&mut self) -> Option<Pending> {
        let pending = self.recommendations.pending.take()?;
        // Clear only this check's own progress, not a newer foreground message.
        if self
            .status
            .as_ref()
            .is_some_and(|(_, at)| Some(*at) == pending.progress)
        {
            self.status = None;
        }
        Some(pending)
    }

    fn discard_project_check(&mut self) -> bool {
        self.recommendations.scanned = None;
        self.recommendations.project.waiting.clear();
        self.recommendations.project.decision = Decision::Ask;
        if self
            .take_project_check()
            .is_some_and(|p| p.intent == Intent::Approved)
        {
            self.suggest_in_background(t!("Approval discarded. Run lsp recommend again."));
            return true;
        }
        false
    }

    pub(super) fn poll_recommendations(&mut self) -> bool {
        if !self.lsp_target_ready() {
            return self.discard_project_check();
        }
        if self.recommendations.scanned
            != Some((self.workspace_generation, self.lsp.install_target()))
        {
            let changed = self.discard_project_check();
            self.scan_project(Intent::Background, None);
            if changed {
                return true;
            }
        }
        let Some(pending) = &self.recommendations.pending else {
            return self.check_waiting_project();
        };
        let result = match pending.result.try_recv() {
            Err(TryRecvError::Empty) => return false,
            result => result,
        };
        if pending.target != self.scan_target() {
            return self.discard_project_check();
        }
        let pending = self.take_project_check().expect("pending scan");
        let report = |app: &mut App, message| {
            if pending.intent != Intent::Background && app.status.is_none() {
                app.notify(message);
            } else {
                app.suggest_in_background(message);
            }
        };
        let Ok(Ok(mut languages)) = result else {
            report(
                self,
                t!("Could not check project language servers. Run lsp scan to retry."),
            );
            return true;
        };
        let current = self.lsp.recommendation_probe();
        languages.retain(|language| {
            current
                .as_ref()
                .is_some_and(|probe| probe.eligible(language))
        });
        if pending.intent == Intent::Project {
            if matches!(self.mode, crate::modes::Mode::Normal) && self.modal.is_none() {
                self.show_project_choice(Batch {
                    target: pending.target,
                    languages,
                });
            }
            return true;
        }
        if pending.intent == Intent::Background && self.project_lsp_enabled() {
            match self.recommendations.project.decision {
                Decision::Deny | Decision::Later => return false,
                Decision::Ask => {
                    self.recommendations.project.waiting.extend(languages);
                    return self.check_waiting_project();
                }
                Decision::Allow => {}
            }
        }
        if languages.is_empty() {
            if pending.intent != Intent::Background {
                report(self, t!("No project language servers to recommend."));
            }
        } else if pending.intent == Intent::Approved
            || (pending.intent == Intent::Background
                && self.project_lsp_enabled()
                && self.recommendations.project.decision == Decision::Allow)
        {
            for language in languages {
                self.lsp.install(language);
            }
        } else if pending.intent == Intent::Review
            && matches!(self.mode, crate::modes::Mode::Normal)
        {
            self.show_recommendations(pending.target, languages);
        } else {
            let servers = languages
                .iter()
                .filter_map(|language| robotou_lsp::install::spec(language))
                .map(|spec| spec.server)
                .collect::<Vec<_>>()
                .join(", ");
            report(
                self,
                t!(
                    "Missing on {target}: {servers}. Review with lsp recommend.",
                    target = self.lsp_target(),
                    servers
                ),
            );
        }
        true
    }

    pub(super) fn review_recommendations(&mut self, refresh: bool) -> anyhow::Result<()> {
        self.require_lsp_target()?;
        let intent = if refresh {
            Intent::Scan
        } else {
            Intent::Review
        };
        let target = self.scan_target();
        if self
            .recommendations
            .pending
            .as_ref()
            .is_some_and(|p| p.target != target)
        {
            self.discard_project_check();
        }
        if let Some(pending) = &mut self.recommendations.pending {
            if pending.intent != Intent::Approved {
                pending.intent = intent;
            }
        } else {
            // Never offer a cached list: another install may have finished
            // since detection, including one outside this process.
            self.scan_project(intent, None);
        }
        if self.recommendations.pending.is_some() {
            self.notify(t!("Checking project language servers…"));
            if let Some(pending) = &mut self.recommendations.pending {
                pending.progress = self.status.as_ref().map(|(_, at)| *at);
            }
        }
        Ok(())
    }

    fn show_recommendations(&mut self, target: Target, languages: Vec<&'static str>) {
        let items = languages
            .iter()
            .filter_map(|language| robotou_lsp::install::spec(language))
            .map(|spec| format!("{}  {}  ({})", spec.server, spec.version, spec.language))
            .collect();
        self.ask_then(
            robotou_core::Confirm {
                title: t!("Install recommended language servers?"),
                message: t!(
                    "{target} · installations shared across your projects",
                    target = self.lsp_target()
                ),
                items,
                yes: t!("Install"),
                command: "lsp.status".into(),
                args: vec![],
            },
            crate::confirm::Then::InstallRecommendations(Box::new(Batch { target, languages })),
        );
    }

    pub(crate) fn install_recommendations(&mut self, batch: Batch) {
        if !self.lsp_target_ready()
            || batch.target != self.scan_target()
            || self.recommendations.pending.is_some()
        {
            self.notify(t!("Approval discarded. Run lsp recommend again."));
            return;
        }
        self.scan_project(Intent::Approved, Some(batch));
    }
}

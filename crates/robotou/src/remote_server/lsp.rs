//! Explicit, post-deploy language tools. No workspace or editor process is needed.

use robotou_core::{jobs::Job, t};
use robotou_lsp::{install::Platform, LspManager};
use robotou_remote::{deploy, lsp_install, HostLink, OpenSsh};

use super::InstallJob;

#[derive(Debug, Clone)]
pub(crate) struct Tool {
    pub language: &'static str,
    command: String,
}

pub(super) fn plan(manager: &LspManager, list: &str, target: &str) -> Result<Vec<Tool>, String> {
    let platform = Platform::new(
        if target.contains("windows") {
            "windows"
        } else {
            "linux"
        },
        target.split('-').next().unwrap_or_default(),
    );
    let mut tools: Vec<Tool> = Vec::new();
    for language in list.split(',').map(str::trim) {
        if language.is_empty() {
            return Err(t!("usage: remote server install --lsp rust,python"));
        }
        let (spec, command) = manager.install_plan(language, &platform)?;
        if !tools.iter().any(|tool| tool.language == language) {
            tools.push(Tool {
                language: spec.language,
                command: command.to_owned(),
            });
        }
    }
    Ok(tools)
}

pub(super) fn names(tools: &[Tool]) -> String {
    tools
        .iter()
        .map(|tool| tool.language)
        .collect::<Vec<_>>()
        .join(",")
}

pub(super) fn provision(job: &InstallJob, ssh: &OpenSsh, progress: &Job) -> String {
    let path = deploy::reported_path(&job.home, job.windows);
    let link = HostLink::over_ssh(ssh.clone(), &job.destination, &path, job.windows);
    let cancel = progress.cancel_flag();
    run(
        &job.tools,
        progress,
        |tool| {
            lsp_install::available_on_host(&link, tool.language, &tool.command)
                .map_err(|e| e.to_string())
        },
        |tool| lsp_install::install_on_host(&link, tool.language, &cancel).map(|_| ()),
    )
}

// Check each command just before installing: a previous package may also provide it.
// The server itself is already installed; a tool failure should not prevent reconnecting.
fn run(
    tools: &[Tool],
    progress: &Job,
    mut available: impl FnMut(&Tool) -> Result<bool, String>,
    mut install: impl FnMut(&Tool) -> Result<(), String>,
) -> String {
    let mut failures = Vec::new();
    for tool in tools {
        if progress.cancelled() {
            break;
        }
        let language = tool.language;
        progress.phase(t!("Checking shared language server: {language}", language));
        match available(tool) {
            Ok(true) => continue,
            Ok(false) if progress.cancelled() => break,
            Ok(false) => {
                progress.phase(t!("installing the {language} server", language));
                if let Err(error) = install(tool) {
                    failures.push(format!("{language}: {error}"));
                }
            }
            Err(error) => failures.push(format!("{language}: {error}")),
        }
    }
    if progress.cancelled() {
        failures.push(t!("language server installation cancelled"));
    }
    if failures.is_empty() {
        t!(
            "Shared language servers ready: {languages}",
            languages = names(tools)
        )
    } else {
        t!(
            "Language server setup incomplete: {errors}",
            errors = failures.join("; ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_lsp::LspConfig;

    #[test]
    fn deployment_reuses_shared_tools_and_reports_failed_lookups_without_installing_them() {
        let manager = LspManager::new(LspConfig::defaults(), ".".into());
        let tools = plan(
            &manager,
            "python,json,html,rust,python",
            "x86_64-unknown-linux-musl",
        )
        .unwrap();
        assert_eq!(names(&tools), "python,json,html,rust");
        let mut installed = Vec::new();
        let shared = std::cell::Cell::new(false);
        let summary = run(
            &tools,
            &Job::cancellable("deploy"),
            |tool| match tool.language {
                "python" => Ok(true),
                "rust" => Err("lookup failed".into()),
                _ => Ok(shared.get()),
            },
            |tool| {
                installed.push(tool.language);
                shared.set(true);
                Ok(())
            },
        );
        assert_eq!(installed, ["json"]);
        assert!(summary.contains("rust: lookup failed"));
        let progress = Job::cancellable("deploy");
        let summary = run(
            &tools,
            &progress,
            |_| {
                progress.watch().cancel();
                Ok(false)
            },
            |_| panic!("cancelled during probe"),
        );
        assert!(summary.contains("cancelled"));
    }
}

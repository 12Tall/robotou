//! The workspace's project, reached the same way whether it is on this machine or on a host:
//! through the robotou server there. Its files, its git repository, and the tools of the agent and
//! of plugins that need only these.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use robotou_core::workspace_fs::{FileSystemBackend, RelPath};
use robotou_git::GitRepo;
use robotou_remote::server_files::ServerFiles;
use robotou_remote::{HostLink, RemoteFiles};
use serde_json::Value;

use crate::agent_tools::{
    format_entries, git_diff_text, git_status_text, resolve, str_arg, SEARCH_DEFAULT, SEARCH_MAX,
};
use crate::app::App;
use crate::remote_file_ops::RemoteReadFiles;

/// How the project's repository is reached, for a worker thread: finding it runs git.
pub(crate) enum ProjectGit {
    Here(PathBuf),
    Host {
        /// The host's robotou server; `None` for tests' hosts.
        link: Option<Arc<HostLink>>,
        root: String,
        /// The folder here that stands for `root`.
        cache_root: PathBuf,
    },
}

impl ProjectGit {
    /// The repository; `None` when the project is in none.
    pub(crate) fn open(&self) -> Option<GitRepo> {
        match self {
            ProjectGit::Here(root) => GitRepo::discover(root),
            ProjectGit::Host {
                link,
                root,
                cache_root,
            } => {
                let link = Arc::clone(link.as_ref()?);
                let host = robotou_remote::git::HostGit::through_server(link, cache_root, root);
                GitRepo::discover_with(cache_root, Arc::new(host))
            }
        }
    }

    /// The project's file `rel` as the repository takes it.
    pub(crate) fn file(&self, rel: &RelPath) -> PathBuf {
        match self {
            // Git names its folder where links lead.
            ProjectGit::Here(root) => rel.to_local(&real(root)),
            ProjectGit::Host { cache_root, .. } => rel.to_local(cache_root),
        }
    }
}

fn real(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// The read-only project calls used by listings and searches.
pub(crate) enum ProjectFiles {
    Remote(Arc<RemoteReadFiles>),
    Here(Arc<dyn RemoteFiles>),
}

impl ProjectFiles {
    pub(crate) fn list_dir(
        &self,
        dir: &RelPath,
    ) -> std::io::Result<Vec<robotou_core::workspace_fs::DirEntry>> {
        match self {
            ProjectFiles::Remote(files) => files.list_dir(dir),
            ProjectFiles::Here(files) => files.list_dir(dir),
        }
    }

    pub(crate) fn search(
        &self,
        dir: &RelPath,
        pattern: &str,
        max: usize,
    ) -> Option<std::io::Result<String>> {
        match self {
            ProjectFiles::Remote(files) => files.search(dir, pattern, max),
            ProjectFiles::Here(files) => files.search(dir, pattern, max),
        }
    }
}

impl App {
    pub(crate) fn project_git(&self) -> ProjectGit {
        match &self.remote.workspace {
            Some(ws) => ProjectGit::Host {
                link: ws.file_ops.host_link(),
                root: ws.root.clone(),
                cache_root: self.files_root(),
            },
            None => ProjectGit::Here(self.files_root()),
        }
    }

    /// The project's files as its server gives them; `None` without a connection to it.
    pub(crate) fn project_files(&self) -> Option<ProjectFiles> {
        match &self.remote.workspace {
            Some(ws) => Some(ProjectFiles::Remote(ws.file_ops.read_files())),
            None => {
                let link = self.local_link.clone()?;
                Some(ProjectFiles::Here(Arc::new(ServerFiles::here(
                    link,
                    &self.files_root(),
                ))))
            }
        }
    }

    /// The project's files to list: as [`App::project_files`], but in tests without a server too.
    pub(crate) fn listed_files(&self) -> Arc<dyn FileSystemBackend> {
        match &self.remote.workspace {
            Some(ws) => ws.file_ops.read_files(),
            None => robotou_files::local_files(&self.files_root()),
        }
    }

    /// The `path` a tool was given, in the project. An error when it leaves it.
    fn project_path(&self, path: &str) -> Result<RelPath, String> {
        let root = self.files_root();
        // `resolve` gives the path where links lead.
        let resolved = resolve(&root, path, false)?;
        RelPath::from_local(&real(&root), &resolved).map_err(|e| format!("{path}: {e}"))
    }

    /// The folder a tool is about (the project's root when it names none), and the files.
    fn tool_folder(&self, input: &Value) -> Result<(ProjectFiles, RelPath), String> {
        let path = str_arg(input, "path").unwrap_or(".").trim();
        let dir = self.project_path(if path.is_empty() { "." } else { path })?;
        let files = self.project_files().ok_or_else(|| self.no_server())?;
        Ok((files, dir))
    }

    /// `list_dir`: the folder's entries, as the files tree has them.
    pub(crate) fn list_tool(&mut self, chat_id: u64, call_id: String, input: &Value) {
        let (files, dir) = match self.tool_folder(input) {
            Ok(found) => found,
            Err(e) => return self.answer_agent(chat_id, call_id, false, e),
        };
        let path = str_arg(input, "path").unwrap_or(".").to_string();
        self.spawn_job(chat_id, call_id, move || match files.list_dir(&dir) {
            Ok(entries) => {
                let entries = entries.into_iter().map(|e| (e.name, e.is_dir));
                (true, format_entries(entries))
            }
            Err(e) => (false, format!("cannot list {path}: {e}")),
        });
    }

    /// `search_text`, run by the project's server.
    pub(crate) fn search_tool(&mut self, chat_id: u64, call_id: String, input: &Value) {
        let pattern = str_arg(input, "pattern").unwrap_or("").to_string();
        if pattern.is_empty() {
            return self.answer_agent(chat_id, call_id, false, "missing pattern".into());
        }
        let max = input
            .get("max_results")
            .and_then(Value::as_u64)
            .map_or(SEARCH_DEFAULT, |n| (n as usize).clamp(1, SEARCH_MAX));
        let (files, dir) = match self.tool_folder(input) {
            Ok(found) => found,
            Err(e) => return self.answer_agent(chat_id, call_id, false, e),
        };
        let no_server = self.no_server();
        self.spawn_job(chat_id, call_id, move || {
            match files.search(&dir, &pattern, max) {
                Some(Ok(text)) => (true, text),
                Some(Err(e)) => (false, format!("search failed: {e}")),
                None => (false, no_server.into()),
            }
        });
    }

    /// `git_status`, or with `diff` `git_diff`, of the project's repository.
    pub(crate) fn git_tool(&mut self, chat_id: u64, call_id: String, diff: bool, input: &Value) {
        let path = input.get("path").and_then(Value::as_str);
        let file = match path.filter(|_| diff).map(|path| self.project_path(path)) {
            Some(Err(e)) => return self.answer_agent(chat_id, call_id, false, e),
            Some(Ok(file)) => Some(file),
            None => None,
        };
        let git = self.project_git();
        self.spawn_job(chat_id, call_id, move || {
            let Some(repo) = git.open() else {
                return (false, "the project is not a git repository".into());
            };
            let result = if diff {
                git_diff_text(&repo, file.map(|rel| git.file(&rel)).as_deref())
            } else {
                git_status_text(&repo)
            };
            result.map(|t| (true, t)).unwrap_or_else(|e| (false, e))
        });
    }
}

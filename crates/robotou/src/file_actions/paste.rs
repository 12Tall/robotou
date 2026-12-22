//! File-manager copies and explicit terminal paste events share the normal transfer path.
use super::*;
use crate::confirm::Then;
use std::hash::{DefaultHasher, Hash, Hasher};

#[cfg(test)]
pub(crate) mod fixture {
    thread_local! {
        pub static FILES: std::cell::RefCell<Vec<std::path::PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
    }
}

fn desktop_files() -> Vec<PathBuf> {
    #[cfg(test)]
    return fixture::FILES.with(|paths| paths.borrow().clone());
    #[cfg(not(test))]
    Clipboard::new().file_list()
}

// The file clipboard follows focus across workspaces. A pre-existing desktop
// selection must not supersede a later in-app cut or copy.
thread_local! {
    static AT_COPY: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn fingerprint(paths: &[PathBuf]) -> u64 {
    let mut hasher = DefaultHasher::new();
    paths.hash(&mut hasher);
    hasher.finish()
}

pub(super) fn remember_desktop() {
    AT_COPY.set(Some(fingerprint(&desktop_files())));
}

fn invalid() -> anyhow::Error {
    anyhow::anyhow!(t!(
        "Copy local files or folders, or paste absolute paths one per line."
    ))
}

fn text_paths(text: &str) -> Result<Vec<PathBuf>> {
    ensure!(text.len() <= 1024 * 1024, invalid());
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .peekable();
    if matches!(lines.peek(), Some(&"copy" | &"cut")) {
        lines.next();
    }
    let mut paths = Vec::new();
    for line in lines {
        if line.starts_with('#') {
            continue;
        }
        if line.starts_with("file://") {
            let url = url::Url::parse(line).map_err(|_| invalid())?;
            ensure!(
                url.host_str().is_none() && url.query().is_none() && url.fragment().is_none(),
                invalid()
            );
            paths.push(url.to_file_path().map_err(|_| invalid())?);
        } else if line.starts_with(['"', '\'']) {
            paths.extend(
                robotou_core::cmdline::fragment_words(line)
                    .into_iter()
                    .map(|word| PathBuf::from(word.value)),
            );
        } else {
            paths.push(PathBuf::from(line));
        }
    }
    Ok(paths)
}

#[derive(Debug)]
pub(crate) struct Upload {
    target: Host,
    into: RelPath,
    sources: Vec<String>,
}

impl App {
    pub(super) fn paste_desktop(&mut self) -> Result<bool> {
        let files = desktop_files();
        if files.is_empty()
            || (self.desk.clipboard.is_some() && AT_COPY.get() == Some(fingerprint(&files)))
        {
            return Ok(false);
        }
        self.paste_local_paths(files, false)?;
        Ok(true)
    }

    pub(crate) fn paste_file_text(&mut self, text: &str) -> Result<()> {
        self.paste_local_paths(text_paths(text)?, true)
    }

    fn paste_local_paths(&mut self, paths: Vec<PathBuf>, from_text: bool) -> Result<()> {
        ensure!(
            !self.remote.opening_outstanding() && !self.transfer_running(),
            t!("Not available now")
        );
        ensure!(!paths.is_empty(), invalid());
        let mut sources = Vec::new();
        let mut seen = HashSet::new();
        for path in paths {
            ensure!(path.is_absolute() && path.file_name().is_some(), invalid());
            let name = path.to_str().ok_or_else(invalid)?;
            ensure!(!name.chars().any(char::is_control), invalid());
            if seen.insert(name.to_owned()) {
                sources.push(name.to_owned());
            }
        }
        // Text may have come from any application. Show the destination before
        // sending it to a host, and check the same host and folder on approval.
        if let Some(target) = self.transfer_host().filter(|_| from_text) {
            let into = RelPath::from_local(&self.files_root(), self.paste_folder()?)?;
            self.ask_then(
                Confirm {
                    title: t!("Upload pasted paths?"),
                    message: t!(
                        "Upload local files and folders to {folder}?",
                        folder = target.label(into.as_str())
                    ),
                    items: sources.clone(),
                    yes: t!("Upload"),
                    command: "files.paste".into(),
                    args: Vec::new(),
                },
                Then::PasteUpload(Box::new(Upload {
                    target,
                    into,
                    sources,
                })),
            );
            return Ok(());
        }
        self.execute("files.upload_many", sources)
    }

    pub(crate) fn confirm_paste_upload(&mut self, plan: Upload) -> Result<()> {
        ensure!(
            !self.remote.opening_outstanding()
                && !self.transfer_running()
                && self.transfer_host().as_ref() == Some(&plan.target)
                && RelPath::from_local(&self.files_root(), self.paste_folder()?)? == plan.into,
            t!("the selected entries changed; open the prompt again")
        );
        self.execute("files.upload_many", plan.sources)
    }
}

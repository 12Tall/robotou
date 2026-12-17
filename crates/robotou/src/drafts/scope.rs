//! Bind recovery to the committed workspace, not the connection picker or a
//! local cache spelling. Host data is export-only; it never joins the sync journal.
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use robotou_core::{session::SessionId, t};
use robotou_editor::buffer::Buffer;
use sha2::{Digest, Sha256};

use super::{copy_base, safe_relative, Slot, Source, Target};
use crate::app::App;
use crate::remote::RemoteWorkspace;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Scope {
    Local(PathBuf),
    Host {
        destination: String,
        root: String,
        windows: bool,
    },
}

impl Target {
    pub(super) fn for_host(data: &Path, id: &SessionId, ws: &RemoteWorkspace) -> Option<Self> {
        if [&ws.key, &ws.destination, &ws.root]
            .into_iter()
            .any(|s| s.is_empty() || s.chars().any(char::is_control))
        {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(b"robotou/remote-editor-drafts/v1\0");
        hash.update(data.as_os_str().as_encoded_bytes());
        for field in [id.as_str(), &ws.key, &ws.destination, &ws.root] {
            hash.update([0]);
            hash.update(field.as_bytes());
        }
        hash.update([u8::from(ws.windows)]);
        let digest = hash.finalize();
        Some(Self {
            scope: Scope::Host {
                destination: ws.destination.clone(),
                root: ws.root.clone(),
                windows: ws.windows,
            },
            path: data.join("drafts").join(format!("{digest:x}.sealed")),
            binding: digest.into(),
        })
    }
}

impl Scope {
    pub(super) fn remote(&self) -> bool {
        matches!(self, Self::Host { .. })
    }

    pub(super) fn label(&self, source: &Source) -> String {
        match (self, source) {
            (
                Self::Host {
                    destination,
                    root,
                    windows,
                },
                Source::File(relative),
            ) => {
                let path = format!("{}/{}", root.trim_end_matches('/'), relative.display());
                let path = if *windows {
                    robotou_remote::windows::native_path(&path)
                } else {
                    path
                };
                format!("{destination}:{path}")
            }
            (_, Source::File(path)) => path.display().to_string(),
            (_, Source::Untitled { untitled }) => t!("Untitled #{number}", number = untitled),
        }
    }

    /// Host children are never interpreted as local directories. Export the
    /// basename into the verified local project behind the remote file tree.
    pub(super) fn copy_root(&self, app: &App) -> Result<PathBuf> {
        if let Self::Local(root) = self {
            return Ok(root.clone());
        }
        let unavailable =
            || t!("No safe local project folder for remote recovery. The checkpoint is unchanged.");
        let ws = app.remote.workspace.as_ref().with_context(unavailable)?;
        let local = app.local_root();
        ensure!(local.is_absolute(), unavailable());
        let local = local.canonicalize().with_context(unavailable)?;
        let cache = app
            .remote
            .cache_base()
            .and_then(|p| p.canonicalize().ok())
            .with_context(unavailable)?;
        ensure!(
            local.is_dir() && !local.starts_with(&cache) && ws.copies.rel(&local).is_none(),
            unavailable()
        );
        Ok(local)
    }

    pub(super) fn copy_source(&self, root: &Path, source: &Source) -> PathBuf {
        match source {
            Source::File(path) if self.remote() => {
                // Authenticated relative paths have been through safe_relative.
                copy_base(root, Path::new(path.file_name().unwrap()))
            }
            Source::File(path) => copy_base(root, path),
            Source::Untitled { untitled } => root.join(format!("untitled-{untitled}")),
        }
    }
}

impl Slot {
    pub(super) fn source(
        &self,
        app: &App,
        buf: &Buffer,
        cache: Option<&Path>,
        untitled: &mut usize,
    ) -> Option<Source> {
        match &self.target.scope {
            Scope::Host { .. } => {
                if !buf.remote_copy {
                    // An exported draft can be edited again before Ctrl+S. Only
                    // its runtime identity, never a guessed suffix, authorizes it.
                    return self.exports.get(&buf.identity()).cloned();
                }
                let copies = &app.remote.workspace.as_ref()?.copies;
                let rel = copies.rel(buf.path.as_deref()?)?;
                if !copies.entries.contains_key(rel.as_str()) {
                    return None;
                }
                let relative = Path::new(rel.as_str());
                safe_relative(relative).then(|| Source::File(relative.to_owned()))
            }
            Scope::Local(root) => {
                let Some(path) = buf.path.as_ref() else {
                    *untitled += 1;
                    return Some(Source::Untitled {
                        untitled: *untitled,
                    });
                };
                let relative = path.strip_prefix(root).ok()?;
                (safe_relative(relative) && !cache.is_some_and(|c| path.starts_with(c)))
                    .then(|| Source::File(relative.to_owned()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_labels_use_host_paths_but_export_only_the_leaf() {
        let source = Source::File("deep/src/main.rs".into());
        let linux = Scope::Host {
            destination: "user@server".into(),
            root: "/srv/project/".into(),
            windows: false,
        };
        assert_eq!(
            linux.label(&source),
            "user@server:/srv/project/deep/src/main.rs"
        );
        let windows = Scope::Host {
            destination: "win".into(),
            root: "/C:/work".into(),
            windows: true,
        };
        assert_eq!(windows.label(&source), r"win:C:\work\deep\src\main.rs");
        assert_eq!(
            linux.copy_source(Path::new("/project"), &source),
            Path::new("/project/main.rs")
        );
    }
}

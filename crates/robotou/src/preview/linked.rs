//! Resolve only explicit static references. The renderer receives a bounded
//! in-memory document, without a filesystem base URL or network access.
use super::{hosts::ReadFile, FILE_LIMIT};
use crate::file_web::{
    assets::{self, AssetKind, FrozenAssetSource, LocalAssetSource},
    wiring::asset_wiring::rewrite_preview_assets,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};
use std::{io, path::Path, sync::Arc};

type Reader = Arc<dyn Fn(&ScopedPath, usize) -> Option<Vec<u8>> + Send + Sync>;
type DocumentAssets = (Option<std::path::PathBuf>, EndpointPlatform, String, Reader);
#[cfg(feature = "desktop")]
pub(crate) type EditorImages =
    Box<dyn FnMut(Vec<String>) -> std::collections::BTreeMap<String, String> + Send>;

#[cfg(feature = "desktop")]
pub(crate) fn memo_images(root: Option<std::path::PathBuf>) -> EditorImages {
    let (platform, base, fetch) = local_assets(root.as_deref(), Some(String::new()));
    editor_images(root, platform, base, fetch)
}

#[cfg(feature = "desktop")]
pub(crate) fn document_images(text: &str) -> Vec<String> {
    use pulldown_cmark::{Event, Parser, Tag};
    Parser::new(text)
        .filter_map(|event| match event {
            Event::Start(Tag::Image { dest_url, .. }) => Some(dest_url.into_string()),
            _ => None,
        })
        .take(16)
        .collect()
}

// Resolve references on the parent worker. The editing process may name an
// image, but scope, type, size and the per-window quota are enforced here.
#[cfg(feature = "desktop")]
fn editor_images(
    root: Option<std::path::PathBuf>,
    platform: EndpointPlatform,
    base: String,
    fetch: Reader,
) -> EditorImages {
    let (mut reads, mut quota) = (128usize, 32usize << 20);
    Box::new(move |urls| {
        let mut map = std::collections::BTreeMap::new();
        let mut remaining = quota.min(2 << 20);
        for url in urls.into_iter().take(16) {
            if url.len() > 2048 || map.contains_key(&url) {
                continue;
            }
            let Some(name) = document_path(root.as_deref(), &base, &url) else {
                continue;
            };
            let Ok((
                mime @ ("image/png" | "image/jpeg" | "image/gif" | "image/webp"),
                AssetKind::Image,
            )) = assets::mime_for_name(&name)
            else {
                continue;
            };
            let Ok(path) = ScopedPath::parse(Path::new(&name), platform) else {
                continue;
            };
            if reads == 0 || remaining == 0 {
                break;
            }
            reads -= 1;
            if let Some(bytes) = fetch(&path, remaining) {
                remaining = remaining.saturating_sub(bytes.len());
                quota = quota.saturating_sub(bytes.len());
                map.insert(
                    url,
                    format!("data:{mime};base64,{}", STANDARD.encode(bytes)),
                );
                if remaining == 0 {
                    break;
                }
            }
        }
        map
    })
}
struct Assets {
    scripts: bool,
    local_root: Option<std::path::PathBuf>,
    platform: EndpointPlatform,
    read: Reader,
    count: usize,
    remaining: usize,
}
// Local file URLs use normal drive paths even when canonicalize returned a verbatim path.
fn local_relative(path: &Path, root: &Path) -> Option<String> {
    #[cfg(windows)]
    let (path, root) = (
        crate::workspaces::strip_verbatim(path.to_owned()),
        crate::workspaces::strip_verbatim(root.to_owned()),
    );
    Some(path.strip_prefix(root).ok()?.to_str()?.replace('\\', "/"))
}

// A site-root URL is relative to the workspace, never the host filesystem.
// Keep protocol-relative URLs, schemes and paths above the root out of the reader.
fn document_path(root: Option<&Path>, base: &str, reference: &str) -> Option<String> {
    let reference = reference.trim();
    if reference.starts_with("//") {
        return None;
    }
    if let Some(root) = root {
        // Only convert absolute filenames within the local workspace to scoped
        // names. A remote document never gets a reader for this machine.
        if reference
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
        {
            let url = url::Url::parse(reference).ok()?;
            if url.host_str().is_some() {
                return None;
            }
            let file = url.to_file_path().ok()?;
            return local_relative(&file, root);
        }
        if Path::new(reference).is_absolute() {
            let path = assets::percent_decode(reference.split(['#', '?']).next()?).ok()?;
            if let Some(relative) = local_relative(Path::new(&path), root) {
                return Some(relative);
            }
        }
    }
    let base = if reference.starts_with('/') { "" } else { base };
    assets::resolved_relative(base, reference)
}

impl Assets {
    fn inline(&mut self, source: &str, base: &str, depth: usize) -> String {
        rewrite_preview_assets(source, depth > 0, |reference, script_src| {
            if depth > 4 || self.count >= 64 || self.remaining < 16 {
                return None;
            }
            let name = document_path(self.local_root.as_deref(), base, reference)?;
            let (mime, kind) = assets::mime_for_name(&name).ok()?;
            if script_src {
                if !self.scripts || kind != AssetKind::Script {
                    return None;
                }
            } else if !matches!(kind, AssetKind::Css | AssetKind::Image | AssetKind::Font) {
                return None;
            }
            let path = ScopedPath::parse(Path::new(&name), self.platform).ok()?;
            self.count += 1;
            let raw = (self.read)(&path, self.remaining.min(4 * 1024 * 1024))?;
            let bytes = if kind == AssetKind::Css {
                let text = std::str::from_utf8(&raw).ok()?;
                let parent = name.rsplit_once('/').map_or("", |(base, _)| base);
                self.inline(text, parent, depth + 1).into_bytes()
            } else {
                raw
            };
            let url = format!(
                "data:{};base64,{}",
                mime.split(';').next()?,
                STANDARD.encode(bytes)
            );
            self.remaining = self.remaining.checked_sub(url.len())?;
            Some(url)
        })
    }
}

fn local_assets(
    root: Option<&Path>,
    relative: Option<String>,
) -> (EndpointPlatform, String, Reader) {
    let platform = if cfg!(windows) {
        EndpointPlatform::Windows
    } else {
        EndpointPlatform::Unix
    };
    let source = root
        .filter(|_| relative.is_some())
        .and_then(|dir| LocalAssetSource::open(dir).ok());
    let base = relative.unwrap_or_default();
    (
        platform,
        base,
        Arc::new(move |path, limit| source.as_ref()?.read_frozen(path, limit).ok()),
    )
}

// A memo has no filesystem path. Only the active local workspace may supply
// static assets. An SSH workspace never receives references from private notes.
pub(super) fn memo_reader(text: &str, root: Option<std::path::PathBuf>) -> ReadFile {
    let bytes = text.as_bytes().to_vec();
    let (platform, base, fetch) = local_assets(root.as_deref(), Some(String::new()));
    document_reader(
        Arc::new(move |_| Ok(bytes.clone())),
        true,
        root,
        platform,
        base,
        fetch,
    )
}

fn document_reader(
    read: ReadFile,
    markdown: bool,
    local_root: Option<std::path::PathBuf>,
    platform: EndpointPlatform,
    base: String,
    fetch: Reader,
) -> ReadFile {
    Arc::new(move |limit| {
        let bytes = read(limit)?;
        let text = String::from_utf8_lossy(&bytes);
        let html = if markdown {
            super::markdown::render(&text).map_err(|_| io::ErrorKind::FileTooLarge)?
        } else {
            text.into_owned()
        };
        let mut assets = Assets {
            scripts: !markdown,
            local_root: local_root.clone(),
            platform,
            read: fetch.clone(),
            count: 0,
            remaining: (FILE_LIMIT as usize).saturating_sub(html.len()),
        };
        let html = assets.inline(&html, &base, 0);
        if html.len() as u64 > limit {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok(html.into_bytes())
    })
}

impl crate::app::App {
    pub(crate) fn linked_reader(
        &mut self,
        path: &Path,
        read: ReadFile,
        markdown: bool,
    ) -> Result<ReadFile, String> {
        let (local_root, platform, base, fetch) = self.document_assets(path)?;
        Ok(document_reader(
            read, markdown, local_root, platform, base, fetch,
        ))
    }
    #[cfg(feature = "desktop")]
    pub(crate) fn editor_images(&mut self, path: &Path) -> Result<EditorImages, String> {
        let (root, platform, base, fetch) = self.document_assets(path)?;
        Ok(editor_images(root, platform, base, fetch))
    }
    fn document_assets(&mut self, path: &Path) -> Result<DocumentAssets, String> {
        let root = self.files_root();
        let parent = path.parent().unwrap_or(&root);
        let (platform, base, fetch): (_, String, Reader) = if self.remote.workspace.is_some() {
            let generation = self.file_web.issue_document().id.0;
            let (permit, relative, platform) =
                self.issue_file_web_preview_permit(generation, path)?;
            let base = relative
                .as_str()
                .rsplit_once('/')
                .map_or("", |(base, _)| base)
                .to_owned();
            (
                platform,
                base,
                Arc::new(move |path, limit| permit.read(path, limit as u64).ok().map(|v| v.bytes)),
            )
        } else {
            local_assets(Some(&root), local_relative(parent, &root))
        };
        let local_root = self.remote.workspace.is_none().then_some(root);
        Ok((local_root, platform, base, fetch))
    }
    pub(crate) fn follow_document_link(
        &mut self,
        path: &Path,
        reference: &str,
    ) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or_else(|| robotou_core::t!("Link outside the workspace or unavailable"))?;
        self.follow_link_from(parent, reference)
    }

    pub(crate) fn follow_link_from(
        &mut self,
        parent: &Path,
        reference: &str,
    ) -> Result<(), String> {
        let invalid = || robotou_core::t!("Link outside the workspace or unavailable");
        let root = self.files_root();
        let base = if self.remote.workspace.is_none() {
            local_relative(parent, &root).ok_or_else(invalid)?
        } else {
            parent
                .strip_prefix(&root)
                .map_err(|_| invalid())?
                .to_string_lossy()
                .replace('\\', "/")
        };
        let name = document_path(
            self.remote.workspace.is_none().then_some(root.as_path()),
            &base,
            reference,
        )
        .ok_or_else(invalid)?;
        let scoped = ScopedPath::parse(
            Path::new(&name),
            if cfg!(windows) {
                EndpointPlatform::Windows
            } else {
                EndpointPlatform::Unix
            },
        )
        .map_err(|_| invalid())?;
        let target = root.join(scoped.to_path_buf());
        if self.remote.workspace.is_none()
            && (!target.is_file()
                || !target
                    .canonicalize()
                    .map_err(|_| invalid())?
                    .starts_with(root.canonicalize().map_err(|_| invalid())?))
        {
            return Err(invalid());
        }
        if let Some((_, id)) = reference.split_once('#') {
            if !id.is_empty()
                && Self::desktop_document(&target)
                && !crate::app::is_sqlite(&target)
                && !self.replace_writes_path(&target)
            {
                return self.preview_document_at(target, assets::percent_decode(id).ok());
            }
        }
        self.open_file(target);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn html_images_resolve_from_document_and_site_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::create_dir(root.join("assets")).unwrap();
        std::fs::write(root.join("assets/a b.png"), b"PNG").unwrap();
        std::fs::write(
            root.join("docs/site.css"),
            "body{background:url('/assets/a%20b.png')}",
        )
        .unwrap();
        let absolute = root.join("assets/a b.png");
        let file_url = url::Url::from_file_path(&absolute).unwrap();
        for reference in [file_url.as_str(), absolute.to_str().unwrap()] {
            assert_eq!(
                document_path(Some(root), "docs", reference).as_deref(),
                Some("assets/a b.png")
            );
        }
        assert!(document_path(None, "docs", file_url.as_str()).is_none());
        assert!(document_path(Some(root), "docs", "file:///outside/a.png").is_none());
        let path = root.join("docs/index.html");
        std::fs::write(&path, r#"<img src="/assets/a%20b.png?v=1"><img srcset="../assets/a%20b.png 1x, /assets/a%20b.png 2x"><link rel="stylesheet" href="site.css">"#).unwrap();
        let mut app = crate::app::App::new_with_root(root);
        let reader = app.preview_window_reader(&path).unwrap();
        let read = app.linked_reader(&path, reader, false).unwrap();
        let html = String::from_utf8(read(FILE_LIMIT).unwrap()).unwrap();
        assert_eq!(html.matches("data:image/png;base64,UE5H").count(), 3);
        let css = html
            .split("data:text/css;base64,")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert!(String::from_utf8(STANDARD.decode(css).unwrap())
            .unwrap()
            .contains("data:image/png;base64,UE5H"));
        for invalid in [
            "//example.com/icon.png",
            "/../outside.png",
            "/%2e%2e/icon.png",
            "https://example.com/a.png",
        ] {
            assert!(document_path(Some(root), "docs", invalid).is_none());
        }
    }

    #[test]
    fn relative_images_styles_and_links_stay_in_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("a b.png"), b"PNG").unwrap();
        std::fs::write(
            root.join("docs/doc.css"),
            b"body{background:url('../a%20b.png')}",
        )
        .unwrap();
        let path = root.join("docs/doc.md");
        std::fs::write(&path, "![alt](../a%20b.png)\n\n[other](preface.md)").unwrap();
        let mut app = crate::app::App::new_with_root(root);
        let reader = app.preview_window_reader(&path).unwrap();
        let read = app.linked_reader(&path, reader, true).unwrap();
        let html = String::from_utf8(read(FILE_LIMIT).unwrap()).unwrap();
        assert!(
            html.contains("data:image/png;base64,UE5H") && html.contains("preface.md"),
            "{html}"
        );
        std::fs::write(&path, r#"<link rel="stylesheet" href="doc.css">"#).unwrap();
        let reader = app.preview_window_reader(&path).unwrap();
        let read = app.linked_reader(&path, reader, false).unwrap();
        let html = String::from_utf8(read(FILE_LIMIT).unwrap()).unwrap();
        let css = html
            .split("data:text/css;base64,")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert!(String::from_utf8(STANDARD.decode(css).unwrap())
            .unwrap()
            .contains("data:image/png;base64,UE5H"));
        let note = path.parent().unwrap().join("notes here.txt");
        std::fs::write(&note, "local text").unwrap();
        let editor = app.focused_id();
        app.follow_document_link(&path, "notes%20here.txt").unwrap();
        assert!(app.modal.is_none());
        assert_eq!(
            app.panes[&editor].open_file_text(&note).as_deref(),
            Some("local text")
        );
        assert!(app.follow_document_link(&path, "../../outside.md").is_err());
        assert!(app
            .follow_document_link(&path, "https://example.com")
            .is_err());
    }
    #[test]
    fn memo_matches_markdown_file_and_only_inlines_local_workspace_assets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("sample image.png"), b"PNG").unwrap();
        std::fs::write(tmp.path().join("outside.png"), b"PRIVATE").unwrap();
        let text = r#"# Sample

| Item | Count |
| --- | --- |
| Widget | 10 |

- [x] done
- [ ] next

> [!NOTE]
> Useful

$x^2$

```rust
fn main() {}
```

![image](sample%20image.png)
![outside](../outside.png)
![net](https://example.org/image.png)
[notes](intro.md#first)
"#;
        let path = root.join("page.md");
        std::fs::write(&path, text).unwrap();
        let mut app = crate::app::App::new_with_root(&root);
        let reader = app.preview_window_reader(&path).unwrap();
        let file = app.linked_reader(&path, reader, true).unwrap();
        let memo = memo_reader(text, Some(root));
        let bytes = memo(FILE_LIMIT).unwrap();
        assert_eq!(bytes, file(FILE_LIMIT).unwrap());
        let html = String::from_utf8(bytes).unwrap();
        for part in [
            "<table>",
            "☑",
            "<msup>",
            "class=\"keyword\"",
            "markdown-alert-note",
            "data:image/png;base64,UE5H",
            "intro.md#first",
            include_str!("markdown.css"),
        ] {
            assert!(html.contains(part), "missing {part}");
        }
        assert_eq!(html.matches("data:image/png").count(), 1);
        assert!(!html.contains(&STANDARD.encode(b"PRIVATE")));
        let offline = memo_reader(text, None);
        assert!(!String::from_utf8(offline(FILE_LIMIT).unwrap())
            .unwrap()
            .contains("data:image/png"));
        assert!(memo(64).is_err());
        let diagram = memo_reader("```mermaid\nflowchart LR\n A --> B\n```", None);
        assert!(String::from_utf8(diagram(FILE_LIMIT).unwrap())
            .unwrap()
            .contains("data:image/svg+xml;base64,"));
    }
}

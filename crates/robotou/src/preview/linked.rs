//! Resolve only explicit static references. The renderer receives a bounded
//! in-memory document, without a filesystem base URL or network access.
use super::{hosts::ReadFile, FILE_LIMIT};
use crate::file_web::{
    assets::{self, AssetKind, FrozenAssetSource, LocalAssetSource},
    markdown::{render_markdown, ReferenceMap},
    wiring::asset_wiring::rewrite_preview_assets,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};
use std::{io, path::Path, sync::Arc};

type Reader = Arc<dyn Fn(&ScopedPath, usize) -> Option<Vec<u8>> + Send + Sync>;
struct Assets {
    platform: EndpointPlatform,
    read: Reader,
    count: usize,
    remaining: usize,
}
impl Assets {
    fn inline(&mut self, source: &str, base: &str, depth: usize) -> String {
        rewrite_preview_assets(source, depth > 0, |reference| {
            if depth > 4 || self.count >= 64 || self.remaining < 16 || reference.starts_with('/') {
                return None;
            }
            let name = assets::resolved_relative(base, reference)?;
            let (mime, kind) = assets::mime_for_name(&name).ok()?;
            if !matches!(kind, AssetKind::Css | AssetKind::Image | AssetKind::Font) {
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
impl crate::app::App {
    pub(super) fn linked_reader(
        &mut self,
        path: &Path,
        read: ReadFile,
        markdown: bool,
    ) -> Result<ReadFile, String> {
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
            let platform = if cfg!(windows) {
                EndpointPlatform::Windows
            } else {
                EndpointPlatform::Unix
            };
            let base = parent
                .strip_prefix(&root)
                .ok()
                .and_then(|p| p.to_str())
                .unwrap_or("")
                .replace('\\', "/");
            let source = parent
                .starts_with(&root)
                .then(|| LocalAssetSource::open(&root).ok())
                .flatten();
            (
                platform,
                base,
                Arc::new(move |path, limit| source.as_ref()?.read_frozen(path, limit).ok()),
            )
        };
        Ok(Arc::new(move |limit| {
            let bytes = read(limit)?;
            let text = String::from_utf8_lossy(&bytes);
            let html = if markdown {
                render_markdown(&text, &ReferenceMap::default())
                    .map_err(|_| io::ErrorKind::FileTooLarge)?
            } else {
                text.into_owned()
            };
            let mut assets = Assets {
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
        }))
    }
    pub(crate) fn follow_document_link(
        &mut self,
        path: &Path,
        reference: &str,
    ) -> Result<(), String> {
        let invalid = || robotou_core::t!("Link outside the workspace or unavailable");
        let root = self.files_root();
        let parent = path
            .parent()
            .and_then(|p| p.strip_prefix(&root).ok())
            .ok_or_else(invalid)?;
        let name =
            assets::resolved_relative(&parent.to_string_lossy().replace('\\', "/"), reference)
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
}

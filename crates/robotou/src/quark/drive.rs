//! Shared drive contract and native Quark Web API client.
mod native;
pub(super) mod webapi;
use super::{Entry, Error, Result};
pub(super) use native::{configured_id, enroll, login_qr, uses_qr};
use serde_json::Value;
use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(super) fn connect(webapi: bool) -> Result<Box<dyn Drive>> {
    if webapi {
        Ok(Box::new(webapi::WebApi::local()?))
    } else {
        native::connect()
    }
}

const MAX_ROWS: usize = 20_000;
pub(super) const MAX_COPY: u64 = 256 * 1024 * 1024;
pub(super) const MAX_ITEMS: usize = 512;
pub(super) const MAX_DEPTH: usize = 32;

fn check(cancel: &AtomicBool, end: Instant) -> Result<()> {
    if cancel.load(Ordering::Acquire) || Instant::now() >= end {
        Err(Error::Interrupted)
    } else {
        Ok(())
    }
}

fn field<'a>(v: &'a Value, name: &str) -> Result<&'a str> {
    v[name]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(Error::Protocol)
}

pub(super) fn normal_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
        && !matches!(name, "." | "..")
        && !name.eq_ignore_ascii_case(".git")
        && !name.ends_with(['.', ' '])
}

fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !s.starts_with('-')
        && s.split('|').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}

#[cfg(test)]
fn list(text: &str, parent: &str, count: u64) -> Result<Vec<Entry>> {
    entries_from_rows(
        text.lines()
            .map(|line| serde_json::from_str(line).map_err(|_| Error::Protocol)),
        parent,
        count,
    )
}

fn entries_from_rows(
    rows: impl IntoIterator<Item = Result<Value>>,
    parent: &str,
    count: u64,
) -> Result<Vec<Entry>> {
    if count > MAX_ROWS as u64 {
        return Err(Error::Limit);
    }
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for row in rows {
        let item = row?;
        let id = field(&item, "fid")?;
        let name = field(&item, "filename")?;
        if !valid_id(id)
            || id == "0"
            || id == parent
            || !seen.insert(id.to_owned())
            || name.chars().any(char::is_control)
            || item["parent_fid"] != parent
            || entries.len() >= count as usize
        {
            return Err(Error::Protocol);
        }
        let dir = match &item["file_type"] {
            value if value == "0" || value == 0 => true,
            value if value == "1" || value == 1 => false,
            _ => return Err(Error::Protocol),
        };
        let size = if dir {
            0
        } else {
            item["size"].as_u64().ok_or(Error::Protocol)?
        };
        entries.push(Entry {
            version: format!("{}:{}", item["updated_at"], item["content_hash"]),
            id: id.into(),
            name: name.into(),
            dir,
            size,
        });
    }
    if entries.len() != count as usize {
        return Err(Error::Protocol);
    }
    entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.cmp(&b.name)));
    Ok(entries)
}

pub(super) enum Change<'a> {
    Folder(&'a str),
    Upload(&'a Path),
    Move(&'a str),
    Rename(&'a Entry, &'a str),
}

pub(super) trait Drive {
    fn login(&mut self, _cancel: &AtomicBool, _open: &dyn Fn(&str) -> bool) -> Result<()> {
        Err(Error::Command)
    }
    fn change(
        &self,
        _parent: &str,
        _op: Change<'_>,
        _stop: &AtomicBool,
        _end: Instant,
    ) -> Result<String> {
        Err(Error::Write)
    }
    fn browse(&self, parent: &str, cancel: &AtomicBool, end: Instant) -> Result<Vec<Entry>>;
    fn download(&self, item: &Entry, dir: &Path, cancel: &AtomicBool, end: Instant) -> Result<()>;
}

#[derive(Debug)]
pub(super) struct Staged {
    pub temp: tempfile::TempDir,
    pub source: PathBuf,
}

pub(super) fn private_dir() -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("robotou-drive-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir().map_err(|_| Error::Local)
}

pub(super) fn stage(drive: &dyn Drive, entry: Entry, cancel: &AtomicBool) -> Result<Staged> {
    let end = Instant::now() + Duration::from_secs(1800);
    let temp = private_dir()?;
    let source = temp.path().join(&entry.name);
    walk(
        drive,
        entry,
        cancel,
        end,
        temp.path().to_owned(),
        None,
        |item, dir| {
            let path = dir.join(&item.name);
            if item.dir {
                fs::create_dir(&path).map_err(|_| Error::Local)?;
            } else {
                // Give each download an empty private directory. Only the exact
                // verified file can enter the tree sent to the workspace.
                let slot = tempfile::tempdir_in(temp.path()).map_err(|_| Error::Local)?;
                drive.download(item, slot.path(), cancel, end)?;
                let file = slot.path().join(&item.name);
                let meta = fs::symlink_metadata(&file).map_err(|_| Error::Changed)?;
                if !meta.is_file()
                    || meta.len() != item.size
                    || path.try_exists().map_err(|_| Error::Local)?
                {
                    return Err(Error::Changed);
                }
                fs::rename(file, &path).map_err(|_| Error::Local)?;
            }
            Ok(path)
        },
    )?;
    Ok(Staged { temp, source })
}

/// Inventory only the selected subtree. Each consumer supplies a parent path or inode.
pub(super) fn walk<T: Clone>(
    drive: &dyn Drive,
    entry: Entry,
    cancel: &AtomicBool,
    end: Instant,
    root: T,
    exclude: Option<&str>,
    mut visit: impl FnMut(&Entry, &T) -> Result<T>,
) -> Result<()> {
    let mut pending = vec![(entry, root, 0)];
    let mut visited = HashSet::new();
    let mut remaining = MAX_COPY;
    while let Some((item, dir, depth)) = pending.pop() {
        check(cancel, end)?;
        if !normal_name(&item.name) || !valid_id(&item.id) || !visited.insert(item.id.clone()) {
            return Err(Error::Changed);
        }
        if visited.len() > MAX_ITEMS || depth > MAX_DEPTH || item.size > remaining {
            return Err(Error::Limit);
        }
        let parent = visit(&item, &dir)?;
        if item.dir {
            let mut children = drive.browse(&item.id, cancel, end)?;
            if let Some(hidden) = exclude {
                children.retain(|child| !child.name.eq_ignore_ascii_case(hidden));
            }
            if children.len() + visited.len() + pending.len() > MAX_ITEMS {
                return Err(Error::Limit);
            }
            let mut names = HashSet::new();
            for child in children {
                if !names.insert(child.name.to_lowercase()) {
                    return Err(Error::Changed);
                }
                pending.push((child, parent.clone(), depth + 1));
            }
        } else {
            remaining -= item.size;
        }
    }
    check(cancel, end)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn directory_requires_exact_count_full_ids_and_real_entries() {
        let row = r#"{"fid":"0000000000000001","parent_fid":"0","filename":"数据.txt","size":3,"file_type":"1"}"#;
        let item = list(row, "0", 1).unwrap().pop().unwrap();
        assert_eq!(item.id, "0000000000000001");
        assert_eq!(item.name, "数据.txt");
        let composite = row.replace("0000000000000001", "owner|file");
        assert_eq!(list(&composite, "0", 1).unwrap()[0].id, "owner|file");
        for invalid in ["|file", "owner|", "root||file", "../file", "dir|../file"] {
            assert!(!valid_id(invalid));
        }
        assert!(list(row, "0", 2).is_err());
        assert!(list(row, "x", 1).is_err());
        assert!(list(&row.replace("数据", r"\u001b[2J"), "0", 1).is_err());
        assert!(list(&row.replace("parent_fid", "other"), "0", 1).is_err());
        assert!(list(&format!("{row}\n{row}"), "0", 2).is_err());
        assert!(list(&row.replace("0000000000000001", "--other"), "0", 1).is_err());
        assert!(list("", "0", 0).unwrap().is_empty());
        assert!(list("{}", "0", 1).is_err());
        for name in ["../x", "..", "x\\y", "a/b", "C:file", "\n", "tmp.", ".git"] {
            assert!(!normal_name(name), "{name:?}");
        }
    }
}

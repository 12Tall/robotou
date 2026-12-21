//! Shared drive contract, native client and optional legacy CLI adapter.
mod native;
use super::{Entry, Error, Result};
pub(super) use native::connect;
use serde_json::Value;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_LIST_BYTES: u64 = 16 * 1024 * 1024;
const MAX_OUTPUT: u64 = 2 * 1024 * 1024;
const MAX_ROWS: usize = 20_000;
pub(super) const MAX_COPY: u64 = 256 * 1024 * 1024;
pub(super) const MAX_ITEMS: usize = 512;
pub(super) const MAX_DEPTH: usize = 32;

pub(super) struct Cli {
    script: PathBuf,
    node: PathBuf,
}

impl Cli {
    pub fn discover() -> Result<Self> {
        let home = directories::BaseDirs::new().ok_or(Error::Missing)?;
        let script = if let Some(path) = std::env::var_os("ROBOTOU_QUARK_CLI") {
            PathBuf::from(path)
        } else {
            [
                ".codex/skills",
                ".agents/skills",
                ".openclaw/skills",
                ".claude/skills",
            ]
            .into_iter()
            .map(|dir| {
                home.home_dir()
                    .join(dir)
                    .join("quarkclouddrive/scripts/quark-drive.cjs")
            })
            .find(|p| p.is_file())
            .ok_or(Error::Missing)?
        };
        if !script.is_absolute()
            || !script.is_file()
            || script.file_name().is_none_or(|n| n != "quark-drive.cjs")
        {
            return Err(Error::Missing);
        }
        let node = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(if cfg!(windows) { "node.exe" } else { "node" }))
            .find(|path| path.is_file())
            .ok_or(Error::Missing)?;
        Ok(Self { script, node })
    }

    fn root(&self) -> Result<&Path> {
        self.script
            .parent()
            .and_then(Path::parent)
            .ok_or(Error::Missing)
    }

    fn run(&self, args: &[&str], cancel: &AtomicBool, end: Instant) -> Result<Vec<Value>> {
        let mut output = tempfile::tempfile().map_err(|_| Error::Local)?;
        let stdout = output.try_clone().map_err(|_| Error::Local)?;
        check(cancel, end)?;
        let mut child = Command::new(&self.node)
            .arg(&self.script)
            .args(args)
            .current_dir(self.root()?)
            .env_remove("NODE_OPTIONS")
            .env_remove("NODE_PATH")
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Error::Missing)?;
        let result = (|| {
            loop {
                check(cancel, end)?;
                if output.metadata().map_err(|_| Error::Local)?.len() > MAX_OUTPUT {
                    return Err(Error::Limit);
                }
                if let Some(status) = child.try_wait().map_err(|_| Error::Command)? {
                    if !status.success() {
                        return Err(Error::Command);
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            output.rewind().map_err(|_| Error::Local)?;
            let text = bounded(output, MAX_OUTPUT)?;
            responses(&text, args[0])
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    pub fn login(&self, cancel: &AtomicBool) -> Result<()> {
        self.run(
            &["login"],
            cancel,
            Instant::now() + Duration::from_secs(180),
        )?;
        Ok(())
    }
}

fn check(cancel: &AtomicBool, end: Instant) -> Result<()> {
    if cancel.load(Ordering::Acquire) || Instant::now() >= end {
        Err(Error::Interrupted)
    } else {
        Ok(())
    }
}

fn bounded(file: File, max: u64) -> Result<String> {
    let mut text = String::new();
    file.take(max + 1)
        .read_to_string(&mut text)
        .map_err(|_| Error::Protocol)?;
    if text.len() as u64 > max {
        return Err(Error::Limit);
    }
    Ok(text)
}

fn responses(text: &str, action: &str) -> Result<Vec<Value>> {
    let mut events = Vec::new();
    let mut finished = false;
    for line in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if !line.starts_with('{') {
            continue;
        }
        let value: Value = serde_json::from_str(line).map_err(|_| Error::Protocol)?;
        if value["action"] != action {
            continue;
        }
        if value["code"].as_i64().is_some_and(|n| n != 0) || value["type"] == "error" {
            return Err(Error::Command);
        }
        if !matches!(value["type"].as_str(), Some("result" | "artifact")) {
            continue;
        }
        if value["code"] != 0
            || !value["data"].is_object()
            || events.iter().any(|e: &Value| e["type"] == value["type"])
        {
            return Err(Error::Protocol);
        }
        finished |= value["type"] == "result";
        events.push(value);
    }
    if !finished {
        return Err(Error::Protocol);
    }
    Ok(events)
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
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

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
    fn login(&mut self, _cancel: &AtomicBool) -> Result<()> {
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

impl Drive for Cli {
    fn login(&mut self, cancel: &AtomicBool) -> Result<()> {
        Cli::login(self, cancel)
    }
    fn change(
        &self,
        parent: &str,
        op: Change<'_>,
        stop: &AtomicBool,
        end: Instant,
    ) -> Result<String> {
        if !valid_id(parent) {
            return Err(Error::Protocol);
        }
        if let Change::Rename(old, name) = op {
            if !valid_id(&old.id)
                || old.id == "0"
                || old.id == parent
                || !normal_name(&old.name)
                || !normal_name(name)
            {
                return Err(Error::Protocol);
            }
            let temp = private_dir()?;
            let path = temp.path().join("items.json");
            let plan = serde_json::json!({
                "schema_version": 1,
                "items": [{"fid":old.id,"old_name":old.name,"new_name":name}]
            });
            fs::write(&path, plan.to_string()).map_err(|_| Error::Local)?;
            let events = self.run(
                &["rename", "--items-file", path.to_str().ok_or(Error::Local)?],
                stop,
                end,
            )?;
            let data = &events
                .iter()
                .find(|e| e["type"] == "result")
                .ok_or(Error::Protocol)?["data"];
            // A terminal batch can also contain failures or unresolved items.
            if data["result_status"] != "SUCCESS"
                || data["total"] != 1
                || data["success_count"] != 1
                || ["fail_count", "unknown_count", "pending_count"]
                    .iter()
                    .any(|key| data[*key] != 0)
            {
                return Err(Error::Write);
            }
            return Ok(old.id.clone());
        }
        let args = match op {
            Change::Folder(name) if normal_name(name) => {
                vec!["create-folder", "--dir-path", name, "--parent-fid", parent]
            }
            Change::Upload(file) if file.is_absolute() && file.is_file() => vec![
                "upload",
                "--file-path",
                file.to_str().ok_or(Error::Local)?,
                "--parent-fid",
                parent,
            ],
            Change::Move(id) if valid_id(id) && id != "0" && id != parent => {
                vec!["move", id, "--target-fid", parent]
            }
            _ => return Err(Error::Protocol),
        };
        let events = self.run(&args, stop, end)?;
        let data = &events
            .iter()
            .find(|v| v["type"] == "result")
            .ok_or(Error::Protocol)?["data"];
        let id = match op {
            Change::Folder(_) => field(data, "fid")?,
            Change::Move(id)
                if data["targetFid"] == parent && data["fids"] == serde_json::json!([id]) =>
            {
                id
            }
            Change::Upload(_)
                if data["successCount"] == 1
                    && data["fileCount"] == 1
                    && data["fids"].as_array().is_some_and(|a| a.len() == 1) =>
            {
                data["fids"][0].as_str().ok_or(Error::Protocol)?
            }
            _ => return Err(Error::Write),
        };
        if !valid_id(id) || id == "0" || id == parent {
            return Err(Error::Protocol);
        }
        Ok(id.into())
    }

    fn browse(&self, parent: &str, cancel: &AtomicBool, end: Instant) -> Result<Vec<Entry>> {
        if !valid_id(parent) {
            return Err(Error::Protocol);
        }
        let events = self.run(&["browse", "--parent-fid", parent, "--all"], cancel, end)?;
        let artifact = &events
            .iter()
            .find(|e| e["type"] == "artifact")
            .ok_or(Error::Protocol)?["data"];
        if artifact["format"] != "jsonl" {
            return Err(Error::Protocol);
        }
        let path = Path::new(field(artifact, "file_path")?);
        let count = artifact["count"].as_u64().ok_or(Error::Protocol)?;
        if !events
            .iter()
            .any(|e| e["type"] == "result" && e["data"]["total"] == count)
        {
            return Err(Error::Protocol);
        }
        // The official CLI stores search/<account>/search-*.jsonl under its
        // installation directory. Do not interpret an arbitrary output path.
        let root = self.root()?.canonicalize().map_err(|_| Error::Local)?;
        if !path.is_absolute() || !fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
            return Err(Error::Protocol);
        }
        let path = path.canonicalize().map_err(|_| Error::Local)?;
        let rel = path.strip_prefix(root).map_err(|_| Error::Protocol)?;
        let components: Vec<_> = rel.iter().collect();
        if components.len() != 4
            || components[1] != "search"
            || !path
                .file_name()
                .and_then(|x| x.to_str())
                .is_some_and(|s| s.starts_with("search-") && s.ends_with(".jsonl"))
        {
            return Err(Error::Protocol);
        }
        let text = bounded(File::open(&path).map_err(|_| Error::Local)?, MAX_LIST_BYTES)?;
        list(&text, parent, count)
    }

    fn download(&self, item: &Entry, dir: &Path, cancel: &AtomicBool, end: Instant) -> Result<()> {
        let args = [
            "download",
            "--fid",
            &item.id,
            "--output-dir",
            dir.to_str().ok_or(Error::Local)?,
        ];
        let events = self.run(&args, cancel, end)?;
        let result = &events
            .iter()
            .find(|e| e["type"] == "result")
            .ok_or(Error::Protocol)?["data"];
        let reported = Path::new(field(result, "filePath")?);
        let path = dir.join(&item.name);
        if !reported.is_absolute()
            || reported.canonicalize().ok()
                != Some(path.canonicalize().map_err(|_| Error::Protocol)?)
        {
            return Err(Error::Changed);
        }
        Ok(())
    }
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

    #[test]
    fn failed_or_duplicate_results_cannot_publish_a_partial_list() {
        let ok = r#"{"code":0,"type":"result","action":"browse","data":{}}"#;
        let bad = r#"{"code":1,"type":"result","action":"browse","data":{}}"#;
        assert!(responses(ok, "browse").is_ok());
        assert!(responses(ok, "download").is_err());
        for line in [ok, bad, "{"] {
            assert!(responses(&format!("{ok}\n{line}"), "browse").is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn official_cli_contract_uses_full_artifact_and_private_download_slot() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let path = root.join("scripts/quark-drive.cjs");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::create_dir_all(root.join("test/search/user")).unwrap();
        fs::write(&path, r#"set -eu
case "$1" in
  browse)
    test "$2" = --parent-fid && test "$3" = 0 && test "$4" = --all || exit 9
    file="$PWD/test/search/user/search-test.jsonl"
    printf '%s\n' '{"fid":"f1","parent_fid":"0","filename":"报告 test.txt","file_type":"1","size":3}' > "$file"
    printf '%s\n' '{"code":0,"type":"result","action":"browse","data":{"total":1,"file_list":[]}}'
    printf '{"code":0,"type":"artifact","action":"browse","data":{"file_path":"%s","count":1,"format":"jsonl"}}\n' "$file"
    ;;
  download)
    test "$2" = --fid && test "$3" = f1 && test "$4" = --output-dir || exit 9
    printf abc > "$5/报告 test.txt"
    printf '{"code":0,"type":"result","action":"download","data":{"filePath":"%s/报告 test.txt"}}\n' "$5"
    ;;
  create-folder)
    test "$2" = --dir-path && test "$3" = Robotou-Recovery && test "$4" = --parent-fid && test "$5" = folder || exit 9
    printf '%s\n' '{"code":0,"type":"result","action":"create-folder","data":{"fid":"archive"}}'
    ;;
  upload)
    test "$2" = --file-path && test -f "$3" && test "$4" = --parent-fid && test "$5" = folder || exit 9
    printf '%s\n' '{"code":0,"type":"result","action":"upload","data":{"fileCount":1,"successCount":1,"fids":["new"]}}'
    ;;
  move)
    test "$2" = new && test "$3" = --target-fid || exit 9
    printf '%s\n' '{"code":0,"type":"result","action":"move","data":{"targetFid":"archive","fids":["new"]}}'
    ;;
  rename)
    test "$2" = --items-file && test -f "$3" || exit 9
    grep -q '"fid":"f1"' "$3" && grep -q '"old_name":"报告 test.txt"' "$3" || exit 9
    if grep -q '"new_name":"改名后.txt"' "$3"; then
      printf '%s\n' '{"code":0,"type":"result","action":"rename","data":{"result_status":"SUCCESS","total":1,"success_count":1,"fail_count":0,"unknown_count":0,"pending_count":0}}'
    else
      printf '%s\n' '{"code":0,"type":"result","action":"rename","data":{"result_status":"OUTCOME_UNKNOWN","total":1,"success_count":0,"fail_count":0,"unknown_count":1,"pending_count":0}}'
    fi
    ;;
  *) exit 4;;
esac"#).unwrap();
        let cli = Cli {
            script: path,
            node: "/bin/sh".into(),
        };
        let cancel = AtomicBool::new(false);
        let entries = cli
            .browse("0", &cancel, Instant::now() + Duration::from_secs(4))
            .unwrap();
        let staged = stage(&cli, entries[0].clone(), &cancel).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let permissions = staged.temp.path().metadata().unwrap().permissions();
        assert_eq!(permissions.mode() & 0o077, 0);
        assert_eq!(fs::read(&staged.source).unwrap(), b"abc");
        let until = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            cli.change("folder", Change::Folder("Robotou-Recovery"), &cancel, until)
                .unwrap(),
            "archive"
        );
        assert_eq!(
            cli.change("folder", Change::Upload(&staged.source), &cancel, until)
                .unwrap(),
            "new"
        );
        assert_eq!(
            cli.change("archive", Change::Move("new"), &cancel, until)
                .unwrap(),
            "new"
        );
        assert!(cli
            .change("wrong", Change::Move("new"), &cancel, until)
            .is_err());
        assert!(cli
            .change("0", Change::Move("new"), &cancel, until)
            .is_err());
        assert_eq!(
            cli.change(
                "folder",
                Change::Rename(&entries[0], "改名后.txt"),
                &cancel,
                until
            )
            .unwrap(),
            "f1"
        );
        assert!(cli
            .change(
                "folder",
                Change::Rename(&entries[0], "unknown"),
                &cancel,
                until
            )
            .is_err());
        assert!(cli
            .change(
                "folder",
                Change::Rename(&entries[0], "../escape"),
                &cancel,
                until
            )
            .is_err());
        let local = staged.source.clone();
        drop(staged);
        assert!(!local.exists());
        cancel.store(true, Ordering::Release);
        assert!(matches!(
            stage(&cli, entries[0].clone(), &cancel),
            Err(Error::Interrupted)
        ));
    }
}

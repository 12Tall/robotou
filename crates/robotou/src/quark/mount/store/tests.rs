use super::*;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

struct Record {
    parent: String,
    entry: Entry,
    bytes: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct Memory {
    items: Mutex<Vec<Record>>,
    fail_publish: AtomicBool,
    hide_new_once: AtomicBool,
    lost_move_reply: AtomicBool,
    fail_rename: AtomicBool,
    fail_after_temp: AtomicBool,
    populate_during_move: AtomicBool,
}

pub(crate) fn root() -> Entry {
    Entry {
        id: "root".into(),
        version: "1".into(),
        name: "documents".into(),
        size: 0,
        dir: true,
    }
}

impl Memory {
    pub(crate) fn seeded() -> Self {
        let drive = Self::default();
        drive.items.lock().unwrap().push(Record {
            parent: "root".into(),
            entry: Entry {
                id: "first".into(),
                version: "1".into(),
                name: "data".into(),
                size: 3,
                dir: false,
            },
            bytes: b"abc".to_vec(),
        });
        drive
    }
    pub(crate) fn with_root() -> Self {
        let drive = Memory::seeded();
        drive.items.lock().unwrap().push(Record {
            parent: "0".into(),
            entry: root(),
            bytes: vec![],
        });
        drive
    }
    pub(crate) fn bytes(&self, name: &str) -> Option<Vec<u8>> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.parent == "root" && r.entry.name == name)
            .map(|r| r.bytes.clone())
    }
    pub(crate) fn archived(&self, bytes: &[u8]) -> bool {
        let items = self.items.lock().unwrap();
        items.iter().any(|r| {
            !r.entry.dir
                && r.bytes == bytes
                && items.iter().any(|folder| {
                    folder.entry.id == r.parent && folder.entry.name.starts_with("old-")
                })
        })
    }
}
impl Drive for Memory {
    fn browse(&self, parent: &str, _: &AtomicBool, _: Instant) -> Result<Vec<Entry>> {
        Ok(self
            .items
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.parent == parent)
            .filter(|r| r.entry.name != "lag" || !self.hide_new_once.swap(false, Ordering::SeqCst))
            .map(|r| r.entry.clone())
            .collect())
    }
    fn download(&self, item: &Entry, path: &Path, _: &AtomicBool, _: Instant) -> Result<()> {
        let items = self.items.lock().unwrap();
        let file = items
            .iter()
            .find(|r| r.entry.id == item.id)
            .ok_or(Error::Changed)?;
        fs::write(path.join(&item.name), &file.bytes).unwrap();
        Ok(())
    }
    fn change(&self, parent: &str, op: Change<'_>, _: &AtomicBool, _: Instant) -> Result<String> {
        let mut items = self.items.lock().unwrap();
        let (name, dir, bytes) = match op {
            Change::Rename(entry, name) => {
                if self.fail_rename.swap(false, Ordering::SeqCst)
                    || (entry.name.starts_with("robotou-move-")
                        && self.fail_after_temp.swap(false, Ordering::SeqCst))
                {
                    return Err(Error::Command);
                }
                let file = items
                    .iter_mut()
                    .find(|r| r.parent == parent && r.entry == *entry)
                    .ok_or(Error::Changed)?;
                file.entry.name = name.into();
                return Ok(entry.id.clone());
            }
            Change::Move(id) => {
                if parent == "root" && self.fail_publish.swap(false, Ordering::SeqCst) {
                    return Err(Error::Command);
                }
                items.iter_mut().find(|r| r.entry.id == id).unwrap().parent = parent.into();
                if self.populate_during_move.swap(false, Ordering::SeqCst) {
                    items.push(Record {
                        parent: id.into(),
                        entry: Entry {
                            id: "late".into(),
                            name: "late file".into(),
                            size: 1,
                            dir: false,
                            version: "1".into(),
                        },
                        bytes: vec![3],
                    });
                }
                if self.lost_move_reply.swap(false, Ordering::SeqCst) {
                    return Err(Error::Command);
                }
                return Ok(id.into());
            }
            Change::Folder(name) => (name.to_string(), true, Vec::new()),
            Change::Upload(file) => (
                file.file_name().unwrap().to_str().unwrap().to_owned(),
                false,
                fs::read(file).unwrap(),
            ),
        };
        let id = format!("item{}", items.len());
        items.push(Record {
            parent: parent.into(),
            entry: Entry {
                id: id.clone(),
                version: "1".into(),
                name,
                dir,
                size: bytes.len() as u64,
            },
            bytes,
        });
        Ok(id)
    }
}

fn apply(
    src: &mut Source,
    drive: &Memory,
    op: u32,
    ino: u32,
    offset: u64,
    data: &[u8],
) -> Result<Vec<u8>> {
    let mut req = [0; 16];
    req[..4].copy_from_slice(&((op << 28) | ino).to_be_bytes());
    req[4..12].copy_from_slice(&offset.to_be_bytes());
    req[12..].copy_from_slice(&(data.len() as u32).to_be_bytes());
    src.mutate(drive, &AtomicBool::new(false), req, data)
}
fn source(drive: &Memory) -> Source {
    Source::inventory(drive, root(), &AtomicBool::new(false))
        .unwrap()
        .0
}

#[test]
fn writes_preserve_unmodified_bytes_and_delete_archives_the_published_version() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, WRITE, 2, 1, b"X").unwrap();
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
    apply(&mut src, &drive, COMMIT, 2, 0, b"").unwrap();
    assert_eq!(drive.bytes("data").unwrap(), b"aXc");
    assert!(drive.archived(b"abc"));
    apply(&mut src, &drive, UNLINK, 2, 0, b"").unwrap();
    assert!(drive.archived(b"aXc"));
    assert!(drive.bytes("data").is_none());
    assert_eq!(source(&drive).files.len(), 1);
    assert!(apply(&mut src, &drive, UNLINK, 2, 0, b"").is_err());
}

#[test]
fn concurrent_update_blocks_overwrite_and_delete_and_preserves_the_local_draft() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    let mut stale = source(&drive);
    drive.items.lock().unwrap()[0].entry.version = "2".into();
    assert!(apply(&mut stale, &drive, UNLINK, 2, 0, b"").is_err());
    apply(&mut src, &drive, RESIZE, 2, 0, b"").unwrap();
    apply(&mut src, &drive, WRITE, 2, 0, b"draft").unwrap();
    assert!(apply(&mut src, &drive, COMMIT, 2, 0, b"").is_err());
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
    let path = src.files[1].cache.as_ref().unwrap().source.clone();
    drop(src);
    assert_eq!(fs::read(&path).unwrap(), b"draft");
    fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn failed_publish_restores_old_cloud_file_without_repeating_upload() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    drive.fail_publish.store(true, Ordering::SeqCst);
    apply(&mut src, &drive, WRITE, 2, 1, b"y").unwrap();
    assert!(apply(&mut src, &drive, COMMIT, 2, 0, b"").is_err());
    let count = drive.items.lock().unwrap().len();
    assert!(apply(&mut src, &drive, COMMIT, 2, 0, b"").is_err());
    assert_eq!(drive.items.lock().unwrap().len(), count);
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
    src.files[1].cache.take();
}

#[test]
fn create_and_remove_are_scoped_to_known_parents_and_empty_folders() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    for name in ["../secret", "Robotou-Recovery", ".git", "data", "a/b"] {
        assert!(apply(&mut src, &drive, CREATE, 1, 0, name.as_bytes()).is_err());
    }
    assert!(apply(&mut src, &drive, RMDIR, 1, 0, b"").is_err());
    assert!(apply(&mut src, &drive, CREATE, 100, 0, b"x").is_err());
    apply(&mut src, &drive, MKDIR, 1, 0, b"sub").unwrap();
    apply(&mut src, &drive, CREATE, 3, 0, b"new").unwrap();
    apply(&mut src, &drive, WRITE, 4, 0, b"1234").unwrap();
    apply(&mut src, &drive, COMMIT, 4, 0, b"").unwrap();
    assert!(apply(&mut src, &drive, RMDIR, 3, 0, b"").is_err());
    apply(&mut src, &drive, UNLINK, 4, 0, b"").unwrap();
    apply(&mut src, &drive, RMDIR, 3, 0, b"").unwrap();
    assert!(drive.archived(b"1234"));
    assert!(apply(&mut src, &drive, CREATE, 3, 0, b"denied").is_err());
}

#[test]
fn rename_rejects_an_unexpected_destination_and_rolls_back_on_failure() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, CREATE, 1, 0, b"draft").unwrap();
    apply(&mut src, &drive, WRITE, 3, 0, b"new text").unwrap();
    for (expected, name) in [(0, "data"), (2, "other"), (0, "../bad"), (0, RECOVERY)] {
        assert!(apply(&mut src, &drive, RENAME, 3, expected, name.as_bytes()).is_err());
    }
    drive.fail_rename.store(true, Ordering::SeqCst);
    assert!(apply(&mut src, &drive, RENAME, 3, 2, b"data").is_err());
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
    assert_eq!(drive.bytes("draft").unwrap(), b"new text");
    assert_eq!(src.files[2].original.name, "draft");
    assert!(!src.files[1].removed);
}

#[test]
fn rename_checks_cloud_versions_and_preserves_changed_targets() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, CREATE, 1, 0, b"staged").unwrap();
    apply(&mut src, &drive, WRITE, 3, 0, b"test").unwrap();
    apply(&mut src, &drive, COMMIT, 3, 0, b"").unwrap();
    drive.items.lock().unwrap()[0].entry.version = "another save".into();
    assert_eq!(
        apply(&mut src, &drive, RENAME, 3, 2, b"data"),
        Err(Error::Changed)
    );
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
    assert_eq!(drive.bytes("staged").unwrap(), b"test");
    assert!(!drive.archived(b"abc"));
}

#[test]
fn rename_before_close_keeps_the_writer_and_switches_the_cache_name() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, CREATE, 1, 0, b"draft").unwrap();
    apply(&mut src, &drive, WRITE, 3, 0, b"new").unwrap();
    apply(&mut src, &drive, RENAME, 3, 2, b"data").unwrap();
    assert!(drive.archived(b"abc"));
    assert!(drive.bytes("draft").is_none());
    assert_eq!(drive.bytes("data").unwrap(), b"new");
    apply(&mut src, &drive, WRITE, 3, 3, b" draft").unwrap();
    apply(&mut src, &drive, COMMIT, 3, 0, b"").unwrap();
    assert_eq!(drive.bytes("data").unwrap(), b"new draft");
}

fn create_file(src: &mut Source, drive: &Memory, parent: u32, name: &str, data: &[u8]) -> u32 {
    let id = apply(src, drive, CREATE, parent, 0, name.as_bytes()).unwrap();
    let ino = u32::from_be_bytes(id.try_into().unwrap());
    apply(src, drive, WRITE, ino, 0, data).unwrap();
    apply(src, drive, COMMIT, ino, 0, b"").unwrap();
    ino
}

#[test]
fn move_checks_parent_cycles_depth_and_stale_ancestors_before_mutating() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, MKDIR, 1, 0, b"A").unwrap();
    apply(&mut src, &drive, MKDIR, 3, 0, b"B").unwrap();
    for parent in [2u64, 3, 4, 90] {
        assert!(apply(&mut src, &drive, RENAME, 3, parent << 32, b"other").is_err());
    }
    assert_eq!(src.files[2].parent, 1);
    drive
        .items
        .lock()
        .unwrap()
        .iter_mut()
        .find(|r| r.entry.name == "A")
        .unwrap()
        .parent = "outside".into();
    assert!(apply(&mut src, &drive, RENAME, 2, 4 << 32, b"data").is_err());
    assert_eq!(drive.bytes("data").unwrap(), b"abc");

    let mut parent = 1;
    for _ in 1..drive::MAX_DEPTH {
        src.files.push(Slot::new(root(), parent));
        parent = src.files.len() as u32;
    }
    assert_eq!(src.check_move(2, parent), Err(Error::Limit));
}

#[test]
fn move_keeps_both_unrelated_names_when_source_and_target_names_collide() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, MKDIR, 1, 0, b"folder").unwrap();
    create_file(&mut src, &drive, 1, "target", b"preserve source sibling");
    create_file(&mut src, &drive, 3, "data", b"preserve target sibling");
    let to = create_file(&mut src, &drive, 3, "target", b"old");
    let dest = (3u64 << 32) | u64::from(to);
    assert!(apply(&mut src, &drive, RENAME, 2, 3 << 32, b"target").is_err());
    apply(&mut src, &drive, RENAME, 2, dest, b"target").unwrap();
    assert_eq!(drive.bytes("target").unwrap(), b"preserve source sibling");
    assert!(drive.bytes("data").is_none());
    assert!(drive.archived(b"old"));
    let items = drive.items.lock().unwrap();
    let parent = &src.files[2].original.id;
    let child = |name: &str| {
        items
            .iter()
            .find(|r| &r.parent == parent && r.entry.name == name)
            .unwrap()
            .bytes
            .clone()
    };
    assert_eq!(child("data"), b"preserve target sibling");
    assert_eq!(child("target"), b"abc");
    assert!(items
        .iter()
        .all(|r| !r.entry.name.starts_with("robotou-move-")));
}

#[test]
fn move_and_rename_restores_both_sides_if_final_rename_fails() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, MKDIR, 1, 0, b"folder").unwrap();
    let to = create_file(&mut src, &drive, 3, "target", b"old");
    drive.fail_rename.store(true, Ordering::SeqCst);
    let dest = (3u64 << 32) | u64::from(to);
    assert!(apply(&mut src, &drive, RENAME, 2, dest, b"target").is_err());
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
    assert_eq!(src.files[1].parent, 1);
    assert!(!src.files[to as usize - 1].removed);
    assert!(drive
        .items
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.entry.name == "target"
            && r.parent == src.files[2].original.id
            && r.bytes == b"old"));
}

#[test]
fn move_verifies_a_lost_cloud_reply_and_keeps_the_original_inode() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, MKDIR, 1, 0, b"folder").unwrap();
    drive.lost_move_reply.store(true, Ordering::SeqCst);
    apply(&mut src, &drive, RENAME, 2, 3 << 32, b"data").unwrap();
    assert_eq!(src.files[1].parent, 3);
    assert_eq!(src.files[1].original.id, "first");
    assert!(drive.bytes("data").is_none());
    assert!(!drive.lost_move_reply.load(Ordering::SeqCst));
    apply(&mut src, &drive, RENAME, 2, 1 << 32, b"data").unwrap();
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
}

#[test]
fn case_only_rename_rolls_back_and_keeps_the_same_file_and_cache() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    drive.fail_after_temp.store(true, Ordering::SeqCst);
    assert!(apply(&mut src, &drive, RENAME, 2, 2, b"DATA").is_err());
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
    assert_eq!(drive.items.lock().unwrap().len(), 1);
    apply(&mut src, &drive, WRITE, 2, 1, b"Z").unwrap();
    apply(&mut src, &drive, RENAME, 2, 2, b"DATA").unwrap();
    assert_eq!(drive.bytes("DATA").unwrap(), b"aZc");
    assert!(!src.files[1].removed);
    let cache = src.files[1].cache.as_ref().unwrap();
    assert_eq!(cache.source.file_name().unwrap(), "DATA");
    let cached = fs::read_dir(cache.temp.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(cached.file_name(), "DATA");
    assert_eq!(fs::read(cached.path()).unwrap(), b"aZc");
    apply(&mut src, &drive, WRITE, 2, 3, b"d").unwrap();
    apply(&mut src, &drive, COMMIT, 2, 0, b"").unwrap();
    assert_eq!(drive.bytes("DATA").unwrap(), b"aZcd");
}

#[test]
fn case_only_move_across_folders_preserves_unrelated_siblings() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, MKDIR, 1, 0, b"folder").unwrap();
    apply(&mut src, &drive, RENAME, 2, 3 << 32, b"DATA").unwrap();
    assert_eq!(src.files[1].parent, 3);
    assert_eq!(src.files[1].original.name, "DATA");
    assert_eq!(src.files[1].original.id, "first");
    let sibling = create_file(&mut src, &drive, 1, "Data", b"keep");
    let dest = (1 << 32) | u64::from(sibling);
    assert_eq!(
        apply(&mut src, &drive, RENAME, 2, dest, b"data"),
        Err(Error::Changed)
    );
    assert_eq!(drive.bytes("Data").unwrap(), b"keep");
}

#[test]
fn replacing_a_directory_requires_an_empty_target_on_both_sides() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, MKDIR, 1, 0, b"from").unwrap();
    apply(&mut src, &drive, MKDIR, 1, 0, b"to").unwrap();
    let original = src.files[3].original.id.clone();
    assert!(apply(&mut src, &drive, RENAME, 2, 4, b"to").is_err());
    assert!(apply(&mut src, &drive, RENAME, 3, 2, b"data").is_err());
    let child = create_file(&mut src, &drive, 4, "child", b"keep");
    assert!(apply(&mut src, &drive, RENAME, 3, 4, b"to").is_err());
    src.files[child as usize - 1].removed = true; // Simulate an out-of-date local directory view.
    assert!(apply(&mut src, &drive, RENAME, 3, 4, b"to").is_err());
    let items = drive.items.lock().unwrap();
    assert!(items
        .iter()
        .any(|r| r.parent == original && r.bytes == b"keep"));
    assert!(!items.iter().any(|r| r.entry.name == RECOVERY));
}

#[test]
fn concurrent_insert_restores_the_moved_directory_and_its_new_child() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, MKDIR, 1, 0, b"from").unwrap();
    apply(&mut src, &drive, MKDIR, 1, 0, b"to").unwrap();
    let original = src.files[3].original.id.clone();
    drive.populate_during_move.store(true, Ordering::SeqCst);
    assert_eq!(
        apply(&mut src, &drive, RENAME, 3, 4, b"to"),
        Err(Error::Changed)
    );
    let items = drive.items.lock().unwrap();
    assert!(items
        .iter()
        .any(|r| r.parent == "root" && r.entry.name == "to" && r.entry.id == original));
    assert!(items
        .iter()
        .any(|r| r.parent == original && r.entry.id == "late"));
    assert!(items
        .iter()
        .any(|r| r.parent == "root" && r.entry.name == "from"));
}

#[test]
fn replacement_archives_only_the_empty_directory_and_keeps_source_children() {
    let drive = Memory::seeded();
    let mut src = source(&drive);
    apply(&mut src, &drive, MKDIR, 1, 0, b"from").unwrap();
    apply(&mut src, &drive, MKDIR, 1, 0, b"to").unwrap();
    let child = create_file(&mut src, &drive, 3, "child", b"keep");
    apply(&mut src, &drive, RENAME, 3, 4, b"to").unwrap();
    assert!(src.files[3].removed);
    assert_eq!(src.files[2].original.name, "to");
    assert_eq!(src.files[child as usize - 1].parent, 3);
    let items = drive.items.lock().unwrap();
    let archived = items
        .iter()
        .find(|r| r.entry.id == src.files[3].original.id)
        .unwrap();
    assert!(items
        .iter()
        .any(|r| r.entry.id == archived.parent && r.entry.name.starts_with("old-")));
}

mod recovery_tests;

#[test]
fn quark_files_share_revisions_with_editor_and_reject_stale_or_unversioned_replacements() {
    use crate::quark::files::request;
    use serde_json::json;
    let drive = Memory::with_root();
    let stop = AtomicBool::new(false);
    let call = |method, path, params| request(&drive, method, path, &params, &stop);
    let path = "quark:/documents/data";
    assert_eq!(
        call("files/list", "quark:/", json!({})).unwrap(),
        json!({"entries":["documents/"]})
    );
    let read = call("files/read", path, json!({})).unwrap();
    assert_eq!(read["text"], "abc");
    assert!(read["version"].is_string());
    assert!(call("files/write", path, json!({"text":"unsafe"})).is_err());
    let update = json!({"text":"updated","version":read["version"]});
    let new = call("files/write", path, update.clone()).unwrap();
    assert_ne!(new["version"], read["version"]);
    assert!(drive.archived(b"abc"));
    assert_eq!(call("files/write", path, update), Err(Error::Changed));
    let folder = vec![("root".to_string(), "documents".to_string())];
    let original = drive
        .browse("root", &stop, Instant::now())
        .unwrap()
        .into_iter()
        .find(|v| v.name == "data")
        .unwrap();
    call(
        "files/write",
        path,
        json!({"text":"on SSH","version":new["version"]}),
    )
    .unwrap();
    assert!(matches!(
        recovery::save(&drive, &stop, &folder, "data", Some(&original), b"stale"),
        Err(Error::Changed)
    ));
    assert_eq!(drive.bytes("data").unwrap(), b"on SSH");
    let binary = "quark:/documents/bytes";
    call("files/write", binary, json!({"base64":"AP8="})).unwrap();
    assert_eq!(
        call("files/read", binary, json!({"encoding":"base64"})).unwrap()["base64"],
        "AP8="
    );
    assert_eq!(call("files/read", binary, json!({})), Err(Error::Text));
    for bad in [
        "quark:/../bad",
        "quark://data",
        "quark:/documents/Robotou-Recovery",
        "quark:/documents/data/bad",
    ] {
        assert!(call("files/write", bad, json!({"text":"bad"})).is_err());
    }
    let dir = recovery::organize(&drive, &stop, &folder, None, "new").unwrap();
    assert_eq!(
        recovery::organize(&drive, &stop, &folder, Some(&dir), "renamed")
            .unwrap()
            .name,
        "renamed"
    );
}

#[test]
fn pane_quark_requests_read_and_write_without_a_workspace_path() {
    use robotou_core::{Ctx, Request};
    use serde_json::json;
    let drive = Memory::with_root();
    let run = |method, params| {
        let mut ctx = Ctx::new();
        let pending = ctx.quark_files(method, params);
        let Request::QuarkFiles(op) = ctx.take_requests().pop().unwrap() else {
            panic!()
        };
        let result = crate::quark::files::perform(&drive, &op).unwrap();
        op.finish(Ok(result));
        pending.rx.try_recv().unwrap().unwrap()
    };
    let path = "quark:/documents/data";
    let value = run("files/read", json!({"path":path}));
    run(
        "files/write",
        json!({"path":path,"text":"from pane","version":value["version"]}),
    );
    assert_eq!(drive.bytes("data").unwrap(), b"from pane");
    let mut ctx = Ctx::new();
    drop(ctx.quark_files("files/list", json!({"dir":"quark:/"})));
    let Request::QuarkFiles(op) = ctx.take_requests().pop().unwrap() else {
        panic!()
    };
    assert!(op.cancel.load(Ordering::Acquire));
}

#[test]
fn workspace_folders_and_picker_organize_without_duplicates_or_overwrite() {
    let d = Memory::default();
    let stop = AtomicBool::default();
    let project = workspace_folder(&d, &stop, "项目").unwrap();
    assert_eq!(workspace_folder(&d, &stop, "项目").unwrap().id, project.id);
    assert_ne!(workspace_folder(&d, &stop, "other").unwrap().id, project.id);
    let root = d.browse("0", &stop, Instant::now()).unwrap();
    assert_eq!(root.len(), 1);
    assert_eq!(root[0].name, "Robotou");
    let base = vec![(root[0].id.clone(), root[0].name.clone())];
    let mut path = base.clone();
    path.push((project.id.clone(), project.name.clone()));
    let src = recovery::organize(&d, &stop, &path, None, "新文件夹").unwrap();
    let renamed = recovery::organize(&d, &stop, &path, Some(&src), "new").unwrap();
    assert!(renamed.dir);
    assert_eq!(renamed.id, src.id);
    assert!(matches!(
        recovery::relocate(&d, &stop, &path, &src, &base),
        Err(Error::Changed)
    ));
    let mut nested = path.clone();
    nested.push((src.id.clone(), renamed.name.clone()));
    assert!(matches!(
        recovery::relocate(&d, &stop, &path, &renamed, &nested),
        Err(Error::MoveTarget)
    ));
    let other = recovery::organize(&d, &stop, &base, None, "new").unwrap();
    assert!(matches!(
        recovery::relocate(&d, &stop, &path, &renamed, &base),
        Err(Error::Exists)
    ));
    recovery::remove(&d, &stop, &base, &other).unwrap();
    d.lost_move_reply.store(true, Ordering::SeqCst);
    let moved = recovery::relocate(&d, &stop, &path, &renamed, &base).unwrap();
    assert_eq!(moved.id, src.id);
    assert!(d
        .browse(&project.id, &stop, Instant::now())
        .unwrap()
        .is_empty());
    recovery::remove(&d, &stop, &base, &moved).unwrap();
    assert!(d
        .browse(&root[0].id, &stop, Instant::now())
        .unwrap()
        .iter()
        .all(|e| e.id != moved.id));
    assert!(d
        .items
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.entry.id == moved.id));
}

#[test]
fn mkdir_and_touch_wait_for_visibility_without_repeating_a_write() {
    for op in [MKDIR, CREATE] {
        let drive = Memory::default();
        let mut src = source(&drive);
        drive.hide_new_once.store(true, Ordering::Release);
        let reply = apply(&mut src, &drive, op, 1, 0, b"lag").unwrap();
        assert_eq!(reply, 2u32.to_be_bytes());
        if op == CREATE {
            apply(&mut src, &drive, COMMIT, 2, 0, b"").unwrap();
        }
        let items = drive.items.lock().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].entry.dir, op == MKDIR);
        assert_eq!(items[0].entry.size, 0);
        assert!(!drive.hide_new_once.load(Ordering::Acquire));
    }
}

#[test]
fn uploaded_jpeg_backgrounds_are_stored_once_without_the_source_name() {
    let drive = Memory::default();
    let jpeg = b"\xff\xd8\xff\xe0JFIF\x00test";
    save_background(&drive, jpeg).unwrap();
    save_background(&drive, jpeg).unwrap();
    let folder = workspace_folder(&drive, &AtomicBool::default(), "喜欢的背景").unwrap();
    let items = drive.items.lock().unwrap();
    let files: Vec<_> = items.iter().filter(|r| r.parent == folder.id).collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].bytes, jpeg);
    assert!(files[0].entry.name.ends_with(".jpg"));
}

#[test]
fn liked_backgrounds_use_a_single_private_cloud_copy() {
    let drive = Memory::default();
    let bytes = include_bytes!("../../../../../../assets/icon/robotou-48.png");
    save_background(&drive, bytes).unwrap();
    save_background(&drive, bytes).unwrap();
    let folder = workspace_folder(&drive, &AtomicBool::default(), "喜欢的背景").unwrap();
    {
        let mut records = drive.items.lock().unwrap();
        assert_eq!(records.len(), 3);
        let file = records.iter_mut().find(|r| r.parent == folder.id).unwrap();
        assert_eq!(file.bytes, bytes);
        assert!(file.entry.name.ends_with(".png"));
        file.bytes[0] = 0;
    }
    assert_eq!(save_background(&drive, bytes), Err(Error::Exists));
    assert_eq!(drive.items.lock().unwrap().len(), 3);
}

#[test]
#[cfg(unix)]
fn client_upload_binary_empty_duplicate_changed_parent_and_cancel() {
    let drive = Memory::with_root();
    let stop = AtomicBool::new(false);
    let dir = tempfile::tempdir().unwrap();
    let folder = vec![(root().id, root().name)];
    let path = dir.path().join("本机.bin");
    let bytes = [0, 255, 7];
    fs::write(&path, bytes).unwrap();
    let item = recovery::upload(&drive, &stop, &folder, &path).unwrap();
    assert_eq!(item.size, 3);
    assert_eq!(drive.bytes("本机.bin").unwrap(), bytes);
    fs::write(&path, b"changed").unwrap();
    assert!(recovery::upload(&drive, &stop, &folder, &path).is_err());
    assert_eq!(drive.bytes("本机.bin").unwrap(), bytes);
    let empty = dir.path().join("zero");
    fs::write(&empty, []).unwrap();
    assert!(recovery::upload(&drive, &stop, &[("other".into(), root().name)], &empty).is_err());
    assert!(recovery::upload(&drive, &AtomicBool::new(true), &folder, &empty).is_err());
    assert!(drive.bytes("zero").is_none());
    assert_eq!(
        recovery::upload(&drive, &stop, &folder, &empty)
            .unwrap()
            .size,
        0
    );
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(recovery::upload(&drive, &stop, &folder, &link).is_err());
    let large = dir.path().join("large");
    File::create(&large).unwrap().set_len(MAX_COPY + 1).unwrap();
    assert!(matches!(
        recovery::upload(&drive, &stop, &folder, &large),
        Err(Error::Limit)
    ));
}

#[test]
fn client_upload_can_cancel_while_another_writer_is_stalled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upload");
    fs::write(&path, b"test").unwrap();
    let guard = WRITE_LOCK.lock().unwrap();
    let stop = Arc::new(AtomicBool::default());
    let worker = stop.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = recovery::upload(&Memory::default(), &worker, &[], &path);
        tx.send(result.err()).unwrap();
    });
    std::thread::sleep(Duration::from_millis(30));
    stop.store(true, Ordering::Release);
    let result = rx.recv_timeout(Duration::from_secs(2));
    drop(guard);
    assert_eq!(result.unwrap(), Some(Error::Interrupted));
}

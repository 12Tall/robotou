use super::*;
use recovery::{history, restore};

fn setup() -> (Memory, Source, crate::quark::Folder) {
    let drive = Memory::with_root();
    let src = source(&drive);
    (drive, src, vec![(root().id, root().name)])
}

#[test]
fn restore_into_chosen_subfolder_after_delete_only_once() {
    let (drive, mut src, mut path) = setup();
    let stop = AtomicBool::new(false);
    apply(&mut src, &drive, MKDIR, 1, 0, b"sub").unwrap();
    let sub = src.files[2].original.clone();
    apply(&mut src, &drive, UNLINK, 2, 0, b"").unwrap();
    path.push((sub.id.clone(), sub.name));
    let backup = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    assert!(restore(&drive, &stop, &path[..1], &backup).is_err());
    drive.lost_move_reply.store(true, Ordering::SeqCst);
    let restored = restore(&drive, &stop, &path, &backup).unwrap();
    assert_eq!(restored.id, "first");
    assert_eq!(restored.name, "data");
    assert!(drive.bytes("data").is_none());
    assert_eq!(
        drive.browse(&sub.id, &stop, Instant::now()).unwrap().len(),
        1
    );
    assert!(restore(&drive, &stop, &path, &backup).is_err());
    assert!(history(&drive, &stop, &path, "").unwrap().items.is_empty());
}

#[test]
fn restore_after_overwrite_keeps_newer_file_and_rolls_back_failed_move() {
    let (drive, mut src, path) = setup();
    let stop = AtomicBool::new(false);
    apply(&mut src, &drive, WRITE, 2, 1, b"X").unwrap();
    apply(&mut src, &drive, COMMIT, 2, 0, b"").unwrap();
    let backup = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    assert_eq!(backup.target_name, "data (restored)");
    drive.fail_publish.store(true, Ordering::SeqCst);
    assert!(restore(&drive, &stop, &path, &backup).is_err());
    assert!(drive.archived(b"abc"));
    assert_eq!(drive.bytes("data").unwrap(), b"aXc");
    let backup = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    assert_eq!(backup.item.name, "data");
    restore(&drive, &stop, &path, &backup).unwrap();
    assert_eq!(drive.bytes("data (restored)").unwrap(), b"abc");
    assert_eq!(drive.bytes("data").unwrap(), b"aXc");
}

#[test]
fn preview_rechecks_parent_version_and_destination_before_mutating() {
    let (drive, mut src, path) = setup();
    let stop = AtomicBool::new(false);
    apply(&mut src, &drive, UNLINK, 2, 0, b"").unwrap();
    let preview = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    drive.items.lock().unwrap()[1].entry.name = "renamed".into();
    assert!(restore(&drive, &stop, &path, &preview).is_err());
    drive.items.lock().unwrap()[1].entry = root();
    drive.items.lock().unwrap()[0].entry.version = "changed".into();
    assert!(restore(&drive, &stop, &path, &preview).is_err());
    let preview = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    create_file(&mut src, &drive, 1, "DATA", b"latest");
    assert!(restore(&drive, &stop, &path, &preview).is_err());
    assert!(drive.archived(b"abc"));
    create_file(&mut src, &drive, 1, "data (restored)", b"other");
    let preview = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    assert_eq!(preview.target_name, "data (restored 2)");
    restore(&drive, &stop, &path, &preview).unwrap();
    assert_eq!(drive.bytes("data (restored 2)").unwrap(), b"abc");
    assert_eq!(drive.bytes("DATA").unwrap(), b"latest");
    assert_eq!(drive.bytes("data (restored)").unwrap(), b"other");
}

#[test]
fn only_empty_directories_and_single_item_archives_are_restorable() {
    let (drive, mut src, mut path) = setup();
    let stop = AtomicBool::new(false);
    apply(&mut src, &drive, MKDIR, 1, 0, b"sub").unwrap();
    apply(&mut src, &drive, RMDIR, 3, 0, b"").unwrap();
    let backup = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    let sub = backup.item.id.clone();
    drive
        .change(&sub, Change::Folder("child"), &stop, Instant::now())
        .unwrap();
    assert!(restore(&drive, &stop, &path, &backup).is_err());
    assert!(history(&drive, &stop, &path, "").unwrap().items.is_empty());
    drive.items.lock().unwrap().pop();
    let parent = drive
        .items
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.entry.id == sub)
        .unwrap()
        .parent
        .clone();
    drive
        .change(&parent, Change::Folder("extra"), &stop, Instant::now())
        .unwrap();
    assert!(restore(&drive, &stop, &path, &backup).is_err());
    assert!(history(&drive, &stop, &path, "").unwrap().items.is_empty());
    drive.items.lock().unwrap().pop();
    assert!(restore(&drive, &stop, &path, &backup).unwrap().dir);
    path.push(("recovery".into(), RECOVERY.into()));
    assert!(history(&drive, &stop, &path, "").is_err());
    assert!(history(&drive, &stop, &[], "").unwrap().items.is_empty());
}

#[test]
fn history_paginates_newest_first_and_ignores_pending_and_invalid_folders() {
    let (drive, mut src, path) = setup();
    let stop = AtomicBool::new(false);
    apply(&mut src, &drive, UNLINK, 2, 0, b"").unwrap();
    let folder = drive
        .items
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.entry.name == RECOVERY)
        .unwrap()
        .entry
        .id
        .clone();
    for name in [
        "pending-9",
        "old-x",
        "old-+1",
        "old-0",
        "old-1",
        "old-2",
        "old-3",
        "old-4",
        "old-5",
        "old-6",
        "old-7",
        "old-8",
    ] {
        let id = drive
            .change(&folder, Change::Folder(name), &stop, Instant::now())
            .unwrap();
        drive
            .change(&id, Change::Folder(name), &stop, Instant::now())
            .unwrap();
    }
    let page = history(&drive, &stop, &path, "").unwrap();
    assert!(page.more.is_some());
    assert_eq!(page.items.len(), 8);
    assert_eq!(page.items[0].item.name, "data");
    assert_eq!(page.items[1].item.name, "old-8");
    let last = page
        .more
        .unwrap()
        .read(&drive, &stop, "", Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert!(last.more.is_none());
    assert_eq!(last.items.len(), 1);
    assert_eq!(last.items[0].item.name, "old-1");
}

#[test]
fn picker_previews_final_name_and_escape_preserves_browser_state() {
    use crate::quark::{History, Picker};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (drive, mut src, folder) = setup();
    let stop = AtomicBool::new(false);
    let name = format!("{}.md", "云".repeat(84));
    let ino = create_file(&mut src, &drive, 1, &name, b"old");
    apply(&mut src, &drive, UNLINK, ino, 0, b"").unwrap();
    create_file(&mut src, &drive, 1, &name, b"current");
    let page = history(&drive, &stop, &folder, "").unwrap();
    assert!(page.items[0].target_name.len() <= 255);
    let mut picker = Picker {
        folder,
        history: Some(History::new(page)),
        query: "filter".into(),
        ..Picker::default()
    };
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    picker.key(enter, &mut app);
    assert!(picker.header().starts_with("/documents/"));
    assert!(picker.header().ends_with(" (restored).md"));
    picker.paste("unexpected");
    assert!(picker.worker.is_none());
    picker.choose(1);
    picker.key(enter, &mut app);
    assert!(picker.worker.is_none());
    picker.key(enter, &mut app);
    for _ in 0..2 {
        assert!(!picker.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut app));
    }
    assert!(picker.history.is_none());
    assert_eq!(picker.query, "filter");
    assert!(drive.archived(b"old"));
}

#[test]
fn nested_original_survives_rename_and_rechecks_path_after_preview() {
    let (drive, mut src, path) = setup();
    let stop = AtomicBool::new(false);
    apply(&mut src, &drive, MKDIR, 1, 0, b"work").unwrap();
    apply(&mut src, &drive, MKDIR, 3, 0, b"project").unwrap();
    let note = create_file(&mut src, &drive, 4, "note.md", b"nested");
    apply(&mut src, &drive, UNLINK, note, 0, b"").unwrap();
    apply(&mut src, &drive, RENAME, 3, 0, b"renamed").unwrap();
    let page = history(&drive, &stop, &path, "").unwrap();
    assert!(page.items[0].lookup_original);
    let original = recovery::original(&drive, &stop, &path, page.items[0].clone())
        .unwrap()
        .unwrap();
    assert_eq!(original.folder[1].1, "renamed");
    assert_eq!(original.folder[2].1, "project");
    assert!(!history(&drive, &stop, &original.folder, "").unwrap().items[0].lookup_original);
    apply(&mut src, &drive, RENAME, 4, 0, b"new").unwrap();
    assert!(restore(&drive, &stop, &original.folder, &original.backup).is_err());
    assert!(drive.archived(b"nested"));
    let preview = recovery::original(&drive, &stop, &path, page.items[0].clone())
        .unwrap()
        .unwrap();
    let restored = restore(&drive, &stop, &preview.folder, &preview.backup).unwrap();
    assert_eq!(restored.name, "note.md");
    assert_eq!(
        drive
            .browse(&src.files[3].original.id, &stop, Instant::now())
            .unwrap()[0]
            .id,
        restored.id
    );
}

#[test]
fn replaced_directory_with_same_name_does_not_inherit_original_destination() {
    let (drive, mut src, path) = setup();
    let stop = AtomicBool::new(false);
    apply(&mut src, &drive, MKDIR, 1, 0, b"old").unwrap();
    let ino = create_file(&mut src, &drive, 3, "report.txt", b"old report");
    apply(&mut src, &drive, UNLINK, ino, 0, b"").unwrap();
    let backup = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    let original = recovery::original(&drive, &stop, &path, backup.clone())
        .unwrap()
        .unwrap();
    apply(&mut src, &drive, RMDIR, 3, 0, b"").unwrap();
    apply(&mut src, &drive, MKDIR, 1, 0, b"old").unwrap();
    assert!(restore(&drive, &stop, &original.folder, &original.backup).is_err());
    assert!(recovery::original(&drive, &stop, &path, backup.clone())
        .unwrap()
        .is_none());
    restore(&drive, &stop, &path, &backup).unwrap();
    assert_eq!(drive.bytes("report.txt").unwrap(), b"old report");
}

#[test]
fn replacement_uses_target_folder_and_previews_distinct_collision_names() {
    use crate::quark::History;
    let (drive, mut src, path) = setup();
    let stop = AtomicBool::new(false);
    apply(&mut src, &drive, MKDIR, 1, 0, b"inbox").unwrap();
    let dest = create_file(&mut src, &drive, 3, "note.txt", b"previous");
    apply(
        &mut src,
        &drive,
        RENAME,
        2,
        (3 << 32) | u64::from(dest),
        b"note.txt",
    )
    .unwrap();
    let page = history(&drive, &stop, &path, "").unwrap();
    let original = recovery::original(&drive, &stop, &path, page.items[0].clone())
        .unwrap()
        .unwrap();
    let mut view = History::new(page);
    let folder = original.folder.clone();
    let backup = original.backup.clone();
    view.preview(Some(original));
    assert_eq!(
        view.header("documents"),
        "/documents/inbox/note (restored).txt"
    );
    assert_eq!(view.rows(&path).len(), 3);
    assert!(view.rows(&path)[1].ends_with("/documents/note.txt"));
    view.choose(1);
    assert_eq!(view.header("documents"), "/documents/note.txt");
    assert!(view.dismiss_preview());
    assert_eq!(view.rows(&path).len(), 1);
    restore(&drive, &stop, &folder, &backup).unwrap();
    let entries = drive.items.lock().unwrap();
    for (name, bytes) in [
        ("note.txt", b"abc".as_slice()),
        ("note (restored).txt", b"previous"),
    ] {
        assert!(entries
            .iter()
            .any(|r| r.parent == folder[1].0 && r.entry.name == name && r.bytes == bytes));
    }
}

#[test]
fn legacy_and_mismatched_records_never_supply_an_original_destination() {
    let (drive, mut src, path) = setup();
    let stop = AtomicBool::new(false);
    apply(&mut src, &drive, MKDIR, 1, 0, b"sub").unwrap();
    let ino = create_file(&mut src, &drive, 3, "old", b"before");
    apply(&mut src, &drive, UNLINK, ino, 0, b"").unwrap();
    let change_archive = |name: &str| {
        let mut items = drive.items.lock().unwrap();
        items
            .iter_mut()
            .find(|r| r.entry.name.starts_with("old-"))
            .unwrap()
            .entry
            .name = name.into();
    };
    let archive = drive
        .items
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.entry.name.starts_with("old-"))
        .unwrap()
        .entry
        .name
        .clone();
    let mut invalid = archive[..archive.len() - 1].to_owned();
    invalid.push(if archive.ends_with('0') { '1' } else { '0' });
    change_archive(&invalid);
    let preview = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    assert!(recovery::original(&drive, &stop, &path, preview)
        .unwrap()
        .is_none());
    for malformed in ["old-1-v1-2", "old-1-v1-../../", "old-1-v1-云"] {
        change_archive(malformed);
        assert!(history(&drive, &stop, &path, "").unwrap().items.is_empty());
    }
    change_archive("old-1");
    let legacy = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    assert!(!legacy.lookup_original);
    restore(&drive, &stop, &path, &legacy).unwrap();
    assert_eq!(drive.bytes("old").unwrap(), b"before");
}

#[test]
fn deepest_supported_archive_fits_one_component_without_raw_folder_ids() {
    let dir = Directory {
        root: "root".into(),
        descendants: vec!["private-directory".into(); drive::MAX_DEPTH - 1],
    };
    let name = recovery::archive_name(i64::MAX as u128, &dir, &root());
    assert!(writable_name(&name));
    assert!(!name.contains("private-directory"));
}

fn archive_fixture(drive: &Memory, folder: &str, stamp: usize, name: Option<&str>) {
    let stop = AtomicBool::new(false);
    let id = drive
        .change(
            folder,
            Change::Folder(&format!("old-{stamp}")),
            &stop,
            Instant::now(),
        )
        .unwrap();
    if let Some(name) = name {
        drive
            .change(&id, Change::Folder(name), &stop, Instant::now())
            .unwrap();
    }
}

#[test]
fn empty_archives_are_skipped_in_bounded_batches_and_cancellation_is_retryable() {
    let (drive, _, path) = setup();
    let stop = AtomicBool::new(false);
    let folder = drive
        .change("root", Change::Folder(RECOVERY), &stop, Instant::now())
        .unwrap();
    archive_fixture(&drive, &folder, 1, Some("earliest"));
    for stamp in 2..=30 {
        archive_fixture(&drive, &folder, stamp, None);
    }
    let page = history(&drive, &stop, &path, "").unwrap();
    assert!(page.items.is_empty());
    let more = page.more.unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    stop.store(true, Ordering::Release);
    assert!(matches!(
        more.clone().read(&drive, &stop, "", end),
        Err(Error::Interrupted)
    ));
    stop.store(false, Ordering::Release);
    let last = more.read(&drive, &stop, "", end).unwrap();
    assert!(last.more.is_none());
    assert_eq!(last.items[0].item.name, "earliest");
}

#[test]
fn search_reuses_results_and_keeps_a_stable_order_until_refresh() {
    use crate::quark::{History, Picker};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (drive, _, folder) = setup();
    let stop = AtomicBool::new(false);
    let vault = drive
        .change("root", Change::Folder(RECOVERY), &stop, Instant::now())
        .unwrap();
    archive_fixture(&drive, &vault, 1, Some("报告.DOC"));
    for stamp in 2..=12 {
        archive_fixture(&drive, &vault, stamp, Some(&format!("entry-{stamp}")));
    }
    let page = history(&drive, &stop, &folder, "").unwrap();
    let more = page.more.clone().unwrap();
    let mut picker = Picker {
        folder,
        history: Some(History::new(page)),
        query: "outside".into(),
        ..Picker::default()
    };
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    picker.paste("报告.\ndoc");
    assert!(picker.header().ends_with("报告.doc"));
    assert!(picker.keys().contains(&("Enter", "load more")));
    archive_fixture(&drive, &vault, 13, Some("newer.doc"));
    let older = more
        .read(
            &drive,
            &stop,
            "报告.doc",
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(older.items.len(), 4);
    assert!(older.more.is_none());
    let time = older.items.last().unwrap().time.clone();
    picker.history.as_mut().unwrap().append(older);
    assert_eq!(picker.rows().len(), 1);
    assert!(picker.rows()[0].contains("报告.DOC"));
    picker.key(press(KeyCode::Enter), &mut app);
    assert_eq!(picker.header(), "/documents/报告.DOC");
    picker.key(press(KeyCode::Esc), &mut app);
    assert!(picker.header().ends_with("报告.doc"));
    picker.key(press(KeyCode::Esc), &mut app);
    assert_eq!(picker.rows().len(), 8);
    assert!(picker.rows()[0].ends_with("entry-12/"));
    picker.key(press(KeyCode::PageDown), &mut app);
    assert_eq!(picker.rows().len(), 4);
    assert!(picker.rows()[0].ends_with("entry-4/"));
    picker.key(press(KeyCode::PageUp), &mut app);
    assert!(picker.rows()[0].ends_with("entry-12/"));
    picker.paste(&time);
    assert_eq!(picker.rows().len(), 8);
    picker.key(
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
        &mut app,
    );
    picker.paste("newer");
    assert!(!picker.rows()[0].contains("newer.doc"));
    let updated = history(&drive, &stop, &picker.folder, "newer").unwrap();
    picker.history.as_mut().unwrap().refresh(updated);
    assert!(picker.header().ends_with("newer"));
    assert!(picker.rows()[0].ends_with("newer.doc/"));
    assert!(picker.worker.is_none());
    assert_eq!(picker.query, "outside");
}

#[test]
fn filtered_selection_previews_and_restores_only_the_matching_version() {
    use crate::quark::{History, Picker};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (drive, mut src, folder) = setup();
    let stop = AtomicBool::new(false);
    let ino = create_file(&mut src, &drive, 1, "selected.md", b"chosen");
    apply(&mut src, &drive, UNLINK, ino, 0, b"").unwrap();
    apply(&mut src, &drive, UNLINK, 2, 0, b"").unwrap();
    let page = history(&drive, &stop, &folder, "").unwrap();
    assert_eq!(page.items[0].item.name, "data");
    let backup = page.items[1].clone();
    let mut picker = Picker {
        folder,
        history: Some(History::new(page)),
        ..Picker::default()
    };
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    for ch in "MDx".chars() {
        picker.key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &mut app,
        );
    }
    let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    picker.key(enter, &mut app);
    assert!(picker.worker.is_none());
    picker.key(
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        &mut app,
    );
    picker.key(enter, &mut app);
    assert_eq!(picker.header(), "/documents/selected.md");
    assert!(picker.worker.is_none());
    restore(&drive, &stop, &picker.folder, &backup).unwrap();
    assert_eq!(drive.bytes("selected.md").unwrap(), b"chosen");
    assert!(drive.archived(b"abc"));
}

fn archive_versions(drive: &Memory, src: &mut Source, count: usize) {
    for i in 0..count {
        let ino = create_file(src, drive, 1, "note.md", &[i as u8]);
        apply(src, drive, UNLINK, ino, 0, b"").unwrap();
    }
}

#[test]
fn batch_reserves_conflict_names_and_updates_cached_and_unloaded_versions() {
    let (drive, mut src, folder) = setup();
    let stop = AtomicBool::new(false);
    archive_versions(&drive, &mut src, 10);
    create_file(&mut src, &drive, 1, "note.md", b"new");
    let mut page = history(&drive, &stop, &folder, "").unwrap();
    let plan = page.plan(0..2);
    assert_eq!(plan[0].target_name, "note (restored).md");
    assert_eq!(plan[1].target_name, "note (restored 2).md");
    let outcome = recovery::restore_selection(&drive, &stop, &folder, &plan).unwrap();
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.restored.len(), 2);
    assert_eq!(drive.bytes("note.md").unwrap(), b"new");
    assert_eq!(drive.bytes("note (restored).md").unwrap(), [9]);
    assert_eq!(drive.bytes("note (restored 2).md").unwrap(), [8]);
    page.completed(&outcome.restored, true);
    assert_eq!(page.items.len(), 6);
    assert_eq!(page.items[0].target_name, "note (restored 3).md");
    let older = page
        .more
        .unwrap()
        .read(&drive, &stop, "", Instant::now() + Duration::from_secs(1))
        .unwrap();
    assert_eq!(older.items.len(), 2);
    assert_eq!(older.items[0].target_name, "note (restored 3).md");
    assert_eq!(older.plan(0..2)[1].target_name, "note (restored 4).md");
}

#[test]
fn batch_stops_at_changed_target_without_repeating_or_losing_successes() {
    let (drive, mut src, folder) = setup();
    let stop = AtomicBool::new(false);
    archive_versions(&drive, &mut src, 3);
    let mut page = history(&drive, &stop, &folder, "").unwrap();
    let plan = page.plan(0..3);
    create_file(&mut src, &drive, 1, &plan[1].target_name, b"concurrent");
    let outcome = recovery::restore_selection(&drive, &stop, &folder, &plan).unwrap();
    assert_eq!(outcome.error, Some(Error::Changed));
    assert_eq!(outcome.restored.len(), 1);
    assert_eq!(drive.bytes("note.md").unwrap(), [2]);
    assert_eq!(drive.bytes(&plan[1].target_name).unwrap(), b"concurrent");
    assert!(drive.archived(&[1]) && drive.archived(&[0]));
    page.completed(&outcome.restored, true);
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].item.id, plan[1].item.id);
}

#[test]
fn batch_cancellation_stops_after_current_move_and_keeps_pending_archives() {
    struct Cancel<'a>(&'a Memory, &'a AtomicBool);
    impl Drive for Cancel<'_> {
        fn browse(&self, parent: &str, stop: &AtomicBool, end: Instant) -> Result<Vec<Entry>> {
            self.0.browse(parent, stop, end)
        }
        fn download(&self, _: &Entry, _: &Path, _: &AtomicBool, _: Instant) -> Result<()> {
            panic!()
        }
        fn change(
            &self,
            parent: &str,
            op: Change<'_>,
            stop: &AtomicBool,
            end: Instant,
        ) -> Result<String> {
            self.1.store(true, Ordering::Release);
            self.0.change(parent, op, stop, end)
        }
    }
    let (drive, mut src, folder) = setup();
    let stop = AtomicBool::new(false);
    archive_versions(&drive, &mut src, 3);
    let page = history(&drive, &stop, &folder, "").unwrap();
    let plan = page.plan(0..3);
    let outcome =
        recovery::restore_selection(&Cancel(&drive, &stop), &stop, &folder, &plan).unwrap();
    assert_eq!(outcome.error, Some(Error::Interrupted));
    assert_eq!(outcome.restored.len(), 1);
    assert_eq!(drive.bytes("note.md").unwrap(), [2]);
    assert!(drive.archived(&[1]) && drive.archived(&[0]));
    assert!(
        recovery::restore_selection(&drive, &stop, &folder, &plan[1..])
            .unwrap()
            .restored
            .is_empty()
    );
}

#[test]
fn marks_preview_only_visible_backups_and_cancel_preserves_filter() {
    use crate::quark::{History, Picker};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (drive, mut src, folder) = setup();
    let stop = AtomicBool::new(false);
    archive_versions(&drive, &mut src, 10);
    let page = history(&drive, &stop, &folder, "").unwrap();
    let mut picker = Picker {
        folder,
        history: Some(History::new(page)),
        ..Picker::default()
    };
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    picker.paste("NOTE");
    for _ in 0..2 {
        picker.key(press(KeyCode::Char(' ')), &mut app);
    }
    assert_eq!(picker.cursor(), 2);
    assert_eq!(
        picker
            .rows()
            .iter()
            .filter(|r| r.starts_with("[x]"))
            .count(),
        2
    );
    picker.key(press(KeyCode::Enter), &mut app);
    assert_eq!(picker.rows().len(), 4);
    assert!(picker.rows()[2].ends_with("note.md"));
    assert!(picker.rows()[3].ends_with("note (restored).md"));
    picker.key(press(KeyCode::End), &mut app);
    assert_eq!(picker.header(), "/documents/note (restored).md");
    picker.key(press(KeyCode::Enter), &mut app);
    assert!(picker.worker.is_none());
    for _ in 0..2 {
        picker.key(press(KeyCode::Esc), &mut app);
    }
    assert!(picker.header().ends_with("NOTE"));
    picker.key(
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        &mut app,
    );
    picker.key(press(KeyCode::Enter), &mut app);
    assert_eq!(picker.rows().len(), 10);
    assert!(picker.rows()[0].ends_with("(8)"));
    picker.choose(1);
    picker.key(press(KeyCode::Enter), &mut app);
    assert!(picker.worker.is_none());
    picker.paste(".md");
    assert!(!picker.rows().iter().any(|r| r.starts_with("[x]")));
    assert!(drive.bytes("note.md").is_none());
}

#[test]
fn partial_result_leaves_the_picker_on_the_next_version_and_keeps_both_queries() {
    use crate::quark::{History, Mode, Picker, Response, Worker};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (drive, mut src, folder) = setup();
    let cancel = Arc::new(AtomicBool::new(false));
    archive_versions(&drive, &mut src, 3);
    let page = history(&drive, &cancel, &folder, "").unwrap();
    let plan = page.plan(0..2);
    let mut outcome = recovery::restore_selection(&drive, &cancel, &folder, &plan[..1]).unwrap();
    outcome.error = Some(Error::Interrupted);
    let mut view = History::new(page);
    view.paste("NOTE");
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let (tx, rx) = mpsc::channel();
    app.mode = Mode::Quark(Box::new(Picker {
        folder: folder.clone(),
        query: "outside".into(),
        history: Some(view),
        worker: Some(Worker {
            cancel: cancel.clone(),
            rx,
            title: "test",
            restore_count: 2,
        }),
        ..Picker::default()
    }));
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    app.handle_quark_key(esc);
    assert!(cancel.load(Ordering::Acquire));
    assert!(tx.send(Ok(Response::Restored(folder, outcome))).is_ok());
    assert!(app.poll_quark());
    let Mode::Quark(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.error, Some(Error::Interrupted));
    assert_eq!(state.entries[0].name, "note.md");
    assert_eq!(state.query, "outside");
    app.handle_quark_key(esc);
    let Mode::Quark(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.rows().len(), 2);
    assert!(state.header().ends_with("NOTE"));
    app.handle_quark_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let Mode::Quark(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.header(), "/documents/note (restored).md");
    assert!(state.worker.is_none());
}

fn paged_picker(drive: &Memory, folder: crate::quark::Folder) -> crate::quark::Picker {
    use crate::quark::{History, Picker};
    let stop = AtomicBool::new(false);
    let page = history(drive, &stop, &folder, "").unwrap();
    let next = page
        .more
        .clone()
        .unwrap()
        .read(drive, &stop, "", Instant::now() + Duration::from_secs(5))
        .unwrap();
    let mut view = History::new(page);
    view.append(next);
    Picker {
        folder,
        history: Some(view),
        ..Picker::default()
    }
}

#[test]
fn cross_page_selection_is_ordered_and_page_toggle_never_drops_other_marks() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (drive, _, folder) = setup();
    let stop = AtomicBool::new(false);
    let vault = drive
        .change("root", Change::Folder(RECOVERY), &stop, Instant::now())
        .unwrap();
    for n in 1..=11 {
        archive_fixture(&drive, &vault, n, Some(&format!("entry-{n}")));
    }
    let mut picker = paged_picker(&drive, folder);
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let all = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
    let mark = press(KeyCode::Char(' '));
    let enter = press(KeyCode::Enter);
    let esc = press(KeyCode::Esc);
    picker.key(mark, &mut app);
    picker.key(press(KeyCode::PageUp), &mut app);
    picker.key(enter, &mut app);
    assert!(picker.header().ends_with("/entry-3"));
    picker.key(esc, &mut app);
    picker.key(press(KeyCode::PageUp), &mut app);
    picker.key(all, &mut app);
    assert_eq!(
        app.status.as_ref().unwrap().0,
        "Select up to 8 backups across all pages."
    );
    assert!(!picker.rows().iter().any(|row| row.starts_with("[x]")));
    for _ in 0..8 {
        picker.key(mark, &mut app);
    }
    assert_eq!(
        picker
            .rows()
            .iter()
            .filter(|r| r.starts_with("[x]"))
            .count(),
        7
    );
    assert!(picker.header().ends_with("8/8"));
    picker.key(press(KeyCode::PageDown), &mut app);
    assert!(picker.rows()[0].starts_with("[x]"));
    picker.key(enter, &mut app);
    assert!(picker.rows()[2].ends_with("entry-11"));
    assert!(picker.rows()[9].ends_with("entry-3"));
    picker.key(esc, &mut app);
    picker.key(esc, &mut app);
    picker.key(all, &mut app);
    picker.key(press(KeyCode::PageUp), &mut app);
    picker.key(mark, &mut app);
    picker.key(press(KeyCode::PageDown), &mut app);
    picker.key(all, &mut app);
    assert!(picker.header().ends_with("1/8"));
    picker.key(press(KeyCode::PageUp), &mut app);
    assert!(picker.rows()[0].starts_with("[x]"));
    picker.paste("\r\n");
    assert!(picker.header().ends_with("1/8"));
    picker.paste("entry-");
    assert!(!picker.rows().iter().any(|row| row.starts_with("[x]")));
    assert!(picker.worker.is_none());
}

#[test]
fn appending_older_records_and_partial_success_keep_the_exact_pending_versions() {
    use crate::quark::{History, Picker};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (drive, mut src, folder) = setup();
    let stop = AtomicBool::new(false);
    archive_versions(&drive, &mut src, 11);
    let page = history(&drive, &stop, &folder, "").unwrap();
    let cursor = page.more.clone().unwrap();
    let first = page.plan([1].into_iter());
    let mut picker = Picker {
        folder,
        history: Some(History::new(page)),
        ..Picker::default()
    };
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
    let mark = press(KeyCode::Char(' '));
    picker.paste("note");
    picker.choose(1);
    picker.key(mark, &mut app);
    picker.choose(usize::MAX);
    assert!(picker.keys().contains(&("Enter", "load more")));
    let next = cursor
        .read(
            &drive,
            &stop,
            "note",
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    picker.history.as_mut().unwrap().append(next);
    picker.key(mark, &mut app);
    picker.choose(2);
    picker.key(mark, &mut app);
    picker.key(press(KeyCode::Enter), &mut app);
    assert_eq!(picker.rows().len(), 5);
    assert!(picker.rows()[4].ends_with("note (restored 2).md"));
    picker.key(press(KeyCode::Esc), &mut app);
    let outcome = recovery::restore_selection(&drive, &stop, &picker.folder, &first).unwrap();
    assert_eq!(drive.bytes("note.md").unwrap(), [9]);
    assert!(!picker
        .history
        .as_mut()
        .unwrap()
        .completed(&outcome.restored, true));
    assert_eq!(picker.cursor(), 7);
    assert!(picker.rows()[7].starts_with("[x]"));
    assert!(picker.header().contains("note"));
    picker.key(press(KeyCode::PageDown), &mut app);
    assert!(picker.rows()[1].starts_with("[x]"));
    picker.key(press(KeyCode::Enter), &mut app);
    assert_eq!(picker.rows().len(), 4);
    assert!(picker.rows()[2].ends_with("note (restored).md"));
    assert!(picker.rows()[3].ends_with("note (restored 2).md"));
    picker.key(press(KeyCode::Esc), &mut app);
    let refreshed = history(&drive, &stop, &picker.folder, "note").unwrap();
    picker.history.as_mut().unwrap().refresh(refreshed);
    assert!(picker.header().ends_with("note"));
    assert!(!picker.rows().iter().any(|row| row.starts_with("[x]")));
}

#[test]
fn narrow_picker_mouse_marks_scrolls_and_double_click_cannot_confirm() {
    use crate::quark::Mode;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::{backend::TestBackend, Terminal};
    let (drive, mut src, folder) = setup();
    archive_versions(&drive, &mut src, 10);
    let picker = paged_picker(&drive, folder);
    let project = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(project.path());
    app.mode = Mode::Quark(Box::new(picker));
    let mut terminal = Terminal::new(TestBackend::new(34, 10)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, &mut app))
        .unwrap();
    let event = |kind, column, modifiers| MouseEvent {
        kind,
        column,
        row: 2,
        modifiers,
    };
    let left = MouseEventKind::Down(MouseButton::Left);
    let now = Instant::now();
    app.handle_mouse_at(event(left, 2, KeyModifiers::NONE), now);
    let up = event(MouseEventKind::ScrollUp, 6, KeyModifiers::NONE);
    app.handle_mouse_at(up, now);
    app.handle_mouse_at(up, now);
    let Mode::Quark(state) = &app.mode else {
        panic!()
    };
    assert_eq!(state.cursor(), 7);
    app.handle_mouse_at(event(left, 7, KeyModifiers::CONTROL), now);
    robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
        terminal
            .draw(|frame| crate::ui::render(frame, &mut app))
            .unwrap();
        assert!(terminal.backend().to_string().contains("已选： 2/8"));
    });
    let click = event(left, 9, KeyModifiers::NONE);
    app.handle_mouse_at(click, now);
    app.handle_mouse_at(click, now + Duration::from_millis(50));
    app.handle_quark_key(KeyEvent::new_with_kind(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    let Mode::Quark(state) = &app.mode else {
        panic!()
    };
    assert!(state.previewing_restore());
    assert_eq!(state.rows().len(), 4);
    assert!(state.worker.is_none());
    assert!(drive.bytes("note.md").is_none());
}

#[test]
fn picker_delete_moves_a_whole_folder_at_root_and_restores_its_contents() {
    let (drive, _, _) = setup();
    let stop = AtomicBool::new(false);
    recovery::remove(&drive, &stop, &[], &root()).unwrap();
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
    let backup = history(&drive, &stop, &[], "").unwrap().items.remove(0);
    assert!(backup.item.dir);
    assert_eq!(backup.item.id, root().id);
    assert!(recovery::remove(&drive, &stop, &[], &root()).is_err());
    let restored = restore(&drive, &stop, &[], &backup).unwrap();
    assert_eq!(restored.id, root().id);
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
    assert!(history(&drive, &stop, &[], "").unwrap().items.is_empty());
}

#[test]
fn picker_delete_checks_snapshot_before_writes_and_recovers_lost_reply() {
    let (drive, _, path) = setup();
    let stop = AtomicBool::new(false);
    let file = drive
        .browse("root", &stop, Instant::now())
        .unwrap()
        .remove(0);
    let mut stale = file.clone();
    stale.version = "stale".into();
    assert!(recovery::remove(&drive, &stop, &path, &stale).is_err());
    assert!(recovery::remove(&drive, &stop, &[], &file).is_err());
    assert_eq!(drive.items.lock().unwrap().len(), 2);
    drive.lost_move_reply.store(true, Ordering::SeqCst);
    recovery::remove(&drive, &stop, &path, &file).unwrap();
    assert!(drive.archived(b"abc"));
    let protected = drive
        .browse("root", &stop, Instant::now())
        .unwrap()
        .remove(0);
    assert_eq!(protected.name, RECOVERY);
    assert!(!recovery::deletable(&path, &protected));
    assert!(recovery::remove(&drive, &stop, &path, &protected).is_err());
    let backup = history(&drive, &stop, &path, "").unwrap().items.remove(0);
    restore(&drive, &stop, &path, &backup).unwrap();
    assert_eq!(drive.bytes("data").unwrap(), b"abc");
}

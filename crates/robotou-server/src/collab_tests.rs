use std::sync::{Arc, Barrier};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::collab::{Request, Snapshot, Version, MAX_TEXT};
use crate::daemon::{serve, ServeError};
use crate::{Client, Place};

struct TestServer {
    place: Place,
    thread: Option<JoinHandle<Result<(), ServeError>>>,
    _dir: tempfile::TempDir,
}

impl TestServer {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::at(dir.path().join("run"));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = {
            let place = place.clone();
            std::thread::spawn(move || {
                serve(&place, Duration::from_secs(600), move || {
                    let _ = ready_tx.send(());
                })
            })
        };
        ready_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("collaboration test daemon started");
        Self {
            place,
            thread: Some(thread),
            _dir: dir,
        }
    }

    fn client(&self) -> Client {
        Client::connect(&self.place).unwrap()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = Client::connect(&self.place).and_then(|client| client.stop_server(true));
        if let Some(thread) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if thread.is_finished() {
                let _ = thread.join();
            }
        }
    }
}

fn root(dir: &tempfile::TempDir) -> String {
    // macOS places temporary files below /var, a symlink to /private/var.
    // Resolve the fixture root as the local client does, never its children.
    #[cfg(unix)]
    let path = dir.path().canonicalize().unwrap();
    #[cfg(not(unix))]
    let path = dir.path();
    path.to_string_lossy().into_owned()
}

fn request(root: &str, session: &str, path: &str, device: &str, known: Option<Version>) -> Request {
    Request {
        root: root.to_owned(),
        session: session.to_owned(),
        path: path.to_owned(),
        device: device.to_owned(),
        known,
        cursor: None,
        edit: None,
        save: false,
    }
}

fn join(client: &Client, root: &str, session: &str, path: &str, device: &str) -> Snapshot {
    client
        .collaborate(request(root, session, path, device, None))
        .unwrap()
}

#[test]
fn queued_restart_protects_unsaved_drafts_after_every_client_leaves() {
    let server = TestServer::start();
    let files = tempfile::tempdir().unwrap();
    let root = root(&files);
    std::fs::write(files.path().join("notes"), "saved").unwrap();
    let client = server.client();
    let opened = join(&client, &root, "work", "notes", "desktop");
    let mut edit = request(&root, "work", "notes", "desktop", Some(opened.version));
    edit.edit = Some("unsaved".into());
    assert!(client.collaborate(edit).unwrap().dirty);
    assert!(client.lifecycle(true).unwrap().dirty);
    drop(client);
    std::thread::sleep(Duration::from_millis(600));
    let next = server.client();
    assert!(next.lifecycle(false).unwrap().restarting);
    let reopened = join(&next, &root, "work", "notes", "other");
    assert_eq!(reopened.text.as_deref(), Some("unsaved"));
}

#[test]
fn clients_share_unicode_drafts_after_the_first_client_exits() {
    let server = TestServer::start();
    let files = tempfile::tempdir().unwrap();
    let root = root(&files);
    let path = "文档/notes-🦀.txt";
    std::fs::create_dir(files.path().join("文档")).unwrap();
    std::fs::write(files.path().join(path), "start λ\n").unwrap();

    let first = server.client();
    let second = server.client();
    let opened = join(&first, &root, "unicode-session", path, "desktop-1");
    assert_eq!(opened.text.as_deref(), Some("start λ\n"));
    assert!(!opened.dirty);
    assert!(!opened.conflict);
    assert_eq!(opened.devices, 1);
    assert_eq!(opened.labels, ["desktop-1"]);

    let observed = join(
        &second,
        &format!("{root}/./"),
        "unicode-session",
        path,
        "phone_2",
    );
    assert_eq!(observed.version, opened.version);
    assert_eq!(observed.text.as_deref(), Some("start λ\n"));
    assert_eq!(observed.devices, 2);
    assert_eq!(observed.labels, ["desktop-1", "phone_2"]);

    let edited_text = "你好, collaborators 🦀\n";
    let mut edit = request(
        &root,
        "unicode-session",
        path,
        "desktop-1",
        Some(opened.version),
    );
    edit.edit = Some(edited_text.to_owned());
    let edited = first.collaborate(edit).unwrap();
    assert_eq!(edited.version.generation, opened.version.generation);
    assert_eq!(edited.version.epoch, opened.version.epoch + 1);
    assert_eq!(edited.text, None);
    assert!(edited.dirty);
    assert!(!edited.conflict);
    assert_eq!(edited.devices, 2);

    let polled = second
        .collaborate(request(
            &root,
            "unicode-session",
            path,
            "phone_2",
            Some(edited.version),
        ))
        .unwrap();
    assert_eq!(polled.text, None);
    assert_eq!(polled.version, edited.version);

    let mut unchanged = request(
        &root,
        "unicode-session",
        path,
        "phone_2",
        Some(edited.version),
    );
    unchanged.edit = Some(edited_text.to_owned());
    let unchanged = second.collaborate(unchanged).unwrap();
    assert_eq!(unchanged.version, edited.version);
    assert_eq!(unchanged.text, None);

    drop(first);
    // An automatic upgrade issues an ordinary Stop even when no terminal is open.
    assert!(second.stop().is_err());
    drop(second);
    let rejoined = join(&server.client(), &root, "unicode-session", path, "rejoin-3");
    assert_eq!(rejoined.version, edited.version);
    assert_eq!(rejoined.text.as_deref(), Some(edited_text));
    assert!(rejoined.dirty);
    assert!(rejoined.devices >= 3);
    assert_eq!(rejoined.labels, ["desktop-1", "phone_2", "rejoin-3"]);
    assert_eq!(
        std::fs::read_to_string(files.path().join(path)).unwrap(),
        "start λ\n"
    );

    let mut save = request(
        &root,
        "unicode-session",
        path,
        "rejoin-3",
        Some(rejoined.version),
    );
    save.save = true;
    let saved = server.client().collaborate(save).unwrap();
    assert_eq!(saved.version, rejoined.version);
    assert_eq!(saved.text, None);
    assert!(!saved.dirty);
    assert!(!saved.conflict);
    assert_eq!(
        std::fs::read_to_string(files.path().join(path)).unwrap(),
        edited_text
    );
}

#[test]
fn labels_are_isolated_by_document_and_deduplicated_for_real_clients() {
    let server = TestServer::start();
    let files = tempfile::tempdir().unwrap();
    let root = root(&files);
    std::fs::write(files.path().join("one.txt"), "one").unwrap();
    std::fs::write(files.path().join("two.txt"), "two").unwrap();

    let first = server.client();
    let second = server.client();
    let one = join(&first, &root, "shared", "one.txt", "zeta");
    let one = second
        .collaborate(request(
            &root,
            "shared",
            "one.txt",
            "alpha",
            Some(one.version),
        ))
        .unwrap();
    assert_eq!(one.devices, 2);
    assert_eq!(one.labels, ["alpha", "zeta"]);

    let repeated = first
        .collaborate(request(
            &root,
            "shared",
            "one.txt",
            "zeta",
            Some(one.version),
        ))
        .unwrap();
    assert_eq!(repeated.devices, 2);
    assert_eq!(repeated.labels, ["alpha", "zeta"]);

    let other_path = join(&second, &root, "shared", "two.txt", "middle");
    assert_eq!(other_path.devices, 1);
    assert_eq!(other_path.labels, ["middle"]);

    let other_session = join(&first, &root, "separate", "one.txt", "solo");
    assert_eq!(other_session.devices, 1);
    assert_eq!(other_session.labels, ["solo"]);
}

#[cfg(windows)]
#[test]
fn windows_aliases_rejoin_the_same_draft_without_folding_distinct_files() {
    let server = TestServer::start();
    let files = tempfile::tempdir().unwrap();
    let project = files.path().join("Project");
    std::fs::create_dir_all(project.join("Docs")).unwrap();
    std::fs::write(project.join("Docs/Notes.txt"), "disk").unwrap();
    let root = project.to_str().unwrap();
    let first = server.client();
    let base = join(&first, root, "work", "Docs/Notes.txt", "first");
    let mut edit = request(root, "work", "Docs/Notes.txt", "first", Some(base.version));
    edit.edit = Some("draft".into());
    let edited = first.collaborate(edit).unwrap();
    drop(first);
    let alias = files.path().join("project");
    if alias.join("docs/notes.TXT").is_file() {
        let other = join(
            &server.client(),
            &alias.to_string_lossy().replace('\\', "/"),
            "work",
            "docs/notes.TXT",
            "other",
        );
        assert_eq!(edited.version, other.version);
        assert_eq!(other.text.as_deref(), Some("draft"));
    } else {
        std::fs::write(project.join("Docs/notes.txt"), "distinct").unwrap();
        let other = join(&server.client(), root, "work", "Docs/notes.txt", "other");
        assert_ne!(edited.version, other.version);
        assert_eq!(other.text.as_deref(), Some("distinct"));
    }
}

#[test]
fn concurrent_edit_and_save_rejects_the_stale_writer() {
    let server = TestServer::start();
    let files = tempfile::tempdir().unwrap();
    let root = root(&files);
    std::fs::write(files.path().join("race.txt"), "base").unwrap();

    let left = server.client();
    let right = server.client();
    let initial = join(&left, &root, "race", "race.txt", "left");
    let right_initial = join(&right, &root, "race", "race.txt", "right");
    assert_eq!(right_initial.version, initial.version);

    let barrier = Arc::new(Barrier::new(3));
    let run = |client: Client, device: &'static str, text: &'static str, barrier: Arc<Barrier>| {
        let root = root.clone();
        std::thread::spawn(move || {
            let mut req = request(&root, "race", "race.txt", device, Some(initial.version));
            req.edit = Some(text.to_owned());
            req.save = true;
            barrier.wait();
            client.collaborate(req).unwrap()
        })
    };
    let left_thread = run(left, "left", "left won", Arc::clone(&barrier));
    let right_thread = run(right, "right", "right won", Arc::clone(&barrier));
    barrier.wait();
    let left_reply = left_thread.join().unwrap();
    let right_reply = right_thread.join().unwrap();

    let (winner, loser, winning_text) = match (&left_reply.text, &right_reply.text) {
        (None, Some(text)) => {
            assert_eq!(text, "left won");
            (&left_reply, &right_reply, "left won")
        }
        (Some(text), None) => {
            assert_eq!(text, "right won");
            (&right_reply, &left_reply, "right won")
        }
        replies => panic!("exactly one racing write must be stale: {replies:?}"),
    };
    assert_eq!(loser.text.as_deref(), Some(winning_text));
    assert_eq!(winner.version, loser.version);
    assert_eq!(winner.version.epoch, initial.version.epoch + 1);
    assert!(!winner.dirty);
    assert!(!winner.conflict);
    assert!(!loser.conflict);
    assert_eq!(
        std::fs::read_to_string(files.path().join("race.txt")).unwrap(),
        winning_text
    );
}

#[test]
fn an_outside_change_conflicts_without_losing_the_draft() {
    let server = TestServer::start();
    let files = tempfile::tempdir().unwrap();
    let root = root(&files);
    let disk_path = files.path().join("conflict.txt");
    std::fs::write(&disk_path, "original").unwrap();

    let editor = server.client();
    let initial = join(&editor, &root, "conflict", "conflict.txt", "editor");
    std::fs::write(&disk_path, "outside replacement with another size").unwrap();

    let mut save = request(
        &root,
        "conflict",
        "conflict.txt",
        "editor",
        Some(initial.version),
    );
    save.edit = Some("valuable draft".to_owned());
    save.save = true;
    let conflicted = editor.collaborate(save).unwrap();
    assert_eq!(conflicted.version.generation, initial.version.generation);
    assert_eq!(conflicted.version.epoch, initial.version.epoch + 1);
    assert!(conflicted.dirty);
    assert!(conflicted.conflict);
    assert_eq!(
        std::fs::read_to_string(&disk_path).unwrap(),
        "outside replacement with another size"
    );

    let observer = join(
        &server.client(),
        &root,
        "conflict",
        "conflict.txt",
        "observer",
    );
    assert_eq!(observer.version, conflicted.version);
    assert_eq!(observer.text.as_deref(), Some("valuable draft"));
    assert!(observer.dirty && observer.conflict);
    // Only exact, deliberate outside reconciliation can make this draft clean.
    std::fs::write(&disk_path, "valuable draft").unwrap();
    let resolved = join(&editor, &root, "conflict", "conflict.txt", "editor");
    assert!(!resolved.dirty && !resolved.conflict);
    assert_eq!(resolved.text.as_deref(), Some("valuable draft"));
}

#[test]
fn rejected_clean_save_does_not_pin_an_obsolete_snapshot() {
    let server = TestServer::start();
    let files = tempfile::tempdir().unwrap();
    let root = root(&files);
    let path = files.path().join("clean.txt");
    std::fs::write(&path, "before").unwrap();
    let client = server.client();
    let initial = join(&client, &root, "work", "clean.txt", "a");
    std::fs::write(&path, "external").unwrap();
    let mut save = request(&root, "work", "clean.txt", "a", Some(initial.version));
    save.save = true;
    let rejected = client.collaborate(save).unwrap();
    assert!(rejected.conflict && !rejected.dirty);
    let fresh = join(&server.client(), &root, "work", "clean.txt", "b");
    assert_eq!(fresh.text.as_deref(), Some("external"));
    assert_ne!(fresh.version.generation, initial.version.generation);
    assert!(!fresh.dirty);
}

#[test]
fn unsafe_paths_links_devices_and_non_utf8_or_large_files_are_refused() {
    let server = TestServer::start();
    let files = tempfile::tempdir().unwrap();
    let root = root(&files);
    std::fs::write(files.path().join("ok.txt"), "ok").unwrap();
    std::fs::create_dir(files.path().join("directory")).unwrap();

    for path in ["", "../ok.txt", "a/../ok.txt", "/etc/passwd", "a//b"] {
        assert!(
            server
                .client()
                .collaborate(request(&root, "bad-path", path, "device", None))
                .is_err(),
            "unsafe path was accepted: {path:?}"
        );
    }
    assert!(server
        .client()
        .collaborate(request(
            "relative-root",
            "bad-root",
            "ok.txt",
            "device",
            None
        ))
        .is_err());
    assert!(server
        .client()
        .collaborate(request(&root, "directory", "directory", "device", None,))
        .is_err());

    let invalid_devices = [
        String::new(),
        "has space".to_owned(),
        "slash/name".to_owned(),
        "é".to_owned(),
        "x".repeat(65),
    ];
    for device in invalid_devices {
        assert!(
            server
                .client()
                .collaborate(request(&root, "bad-device", "ok.txt", &device, None))
                .is_err(),
            "invalid device was accepted: {device:?}"
        );
    }
    assert!(
        join(&server.client(), &root, "valid-device", "ok.txt", "-_A9")
            .text
            .is_some()
    );

    std::fs::write(files.path().join("non-utf8.txt"), [0xff, 0xfe]).unwrap();
    assert!(server
        .client()
        .collaborate(request(&root, "non-utf8", "non-utf8.txt", "device", None,))
        .is_err());

    let maximum = "x".repeat(MAX_TEXT);
    std::fs::write(files.path().join("maximum.txt"), &maximum).unwrap();
    let max_opened = join(&server.client(), &root, "maximum", "maximum.txt", "device");
    assert_eq!(max_opened.text.as_deref(), Some(maximum.as_str()));

    let mut too_large_edit = request(
        &root,
        "maximum",
        "maximum.txt",
        "device",
        Some(max_opened.version),
    );
    too_large_edit.edit = Some("y".repeat(MAX_TEXT + 1));
    assert!(server.client().collaborate(too_large_edit).is_err());
    let still_maximum = join(
        &server.client(),
        &root,
        "maximum",
        "maximum.txt",
        "observer",
    );
    assert_eq!(still_maximum.version, max_opened.version);
    assert_eq!(still_maximum.text.as_deref(), Some(maximum.as_str()));

    std::fs::write(files.path().join("too-large.txt"), vec![b'z'; MAX_TEXT + 1]).unwrap();
    assert!(server
        .client()
        .collaborate(request(&root, "too-large", "too-large.txt", "device", None,))
        .is_err());

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(files.path().join("ok.txt"), files.path().join("link.txt"))
            .unwrap();
        assert!(server
            .client()
            .collaborate(request(&root, "link", "link.txt", "device", None))
            .is_err());
    }
}

#[test]
fn unknown_and_previous_daemon_generations_cannot_edit() {
    let files = tempfile::tempdir().unwrap();
    let root = root(&files);
    let disk_path = files.path().join("generation.txt");
    std::fs::write(&disk_path, "generation zero").unwrap();

    let old_version = {
        let server = TestServer::start();
        let opened = join(
            &server.client(),
            &root,
            "generation",
            "generation.txt",
            "old-client",
        );
        let mut unknown = opened.version;
        unknown.generation[0] ^= 0xff;
        let mut req = request(
            &root,
            "generation",
            "generation.txt",
            "old-client",
            Some(unknown),
        );
        req.edit = Some("must not be accepted".to_owned());
        req.save = true;
        assert!(server.client().collaborate(req).is_err());
        assert_eq!(
            std::fs::read_to_string(&disk_path).unwrap(),
            "generation zero"
        );
        opened.version
    };

    let replacement = TestServer::start();
    let current = join(
        &replacement.client(),
        &root,
        "generation",
        "generation.txt",
        "new-client",
    );
    assert_ne!(current.version.generation, old_version.generation);

    let mut obsolete = request(
        &root,
        "generation",
        "generation.txt",
        "old-client",
        Some(old_version),
    );
    obsolete.edit = Some("old daemon edit".to_owned());
    obsolete.save = true;
    assert!(replacement.client().collaborate(obsolete).is_err());
    assert_eq!(
        std::fs::read_to_string(&disk_path).unwrap(),
        "generation zero"
    );
    let after_rejection = join(
        &replacement.client(),
        &root,
        "generation",
        "generation.txt",
        "observer",
    );
    assert_eq!(after_rejection.version, current.version);
    assert_eq!(after_rejection.text.as_deref(), Some("generation zero"));
}

#[test]
fn receipts_acknowledge_only_the_original_write_even_after_another_device_edits() {
    use crate::collab::Tracking::{Apply, Lookup};
    let server = TestServer::start();
    let files = tempfile::tempdir().unwrap();
    let root = root(&files);
    let path = files.path().join("notes");
    std::fs::write(&path, "base").unwrap();
    std::fs::write(files.path().join("other"), "base").unwrap();
    let desk = server.client();
    let base = join(&desk, &root, "session", "notes", "desk").version;
    let query = request(&root, "session", "notes", "desk", Some(base));
    let mut edit = query.clone();
    edit.edit = Some("文稿".into());
    edit.save = true;
    let written = desk
        .collaborate_tracked(edit.clone(), Apply([1; 16]))
        .unwrap();
    assert!(!written.dirty && written.text.is_none());
    drop(desk);
    let laptop = server.client();
    let mut later = request(&root, "session", "notes", "laptop", Some(written.version));
    later.edit = Some("文稿 + 另一端".into());
    let newer = laptop.collaborate(later).unwrap();
    let desk = server.client();
    let ack = desk
        .collaborate_tracked(query.clone(), Lookup([1; 16]))
        .unwrap();
    assert_eq!(ack.version, written.version);
    assert!(!ack.dirty && ack.text.is_none());
    assert!(desk
        .collaborate_tracked(edit.clone(), Lookup([1; 16]))
        .is_err());
    assert!(desk.collaborate_tracked(edit, Apply([1; 16])).is_err());
    assert!(desk
        .collaborate_tracked(query.clone(), Apply([2; 16]))
        .is_err());
    for wrong in [
        Request {
            known: None,
            ..query.clone()
        },
        Request {
            device: "laptop".into(),
            ..query.clone()
        },
        Request {
            path: "other".into(),
            ..query.clone()
        },
        Request {
            session: "other".into(),
            ..query.clone()
        },
        Request {
            known: Some(written.version),
            ..query.clone()
        },
        Request {
            known: Some(Version {
                generation: [0; 16],
                ..base
            }),
            ..query.clone()
        },
        Request {
            save: true,
            ..query.clone()
        },
    ] {
        assert!(desk.collaborate_tracked(wrong, Lookup([1; 16])).is_err());
    }
    assert!(desk
        .collaborate_tracked(query.clone(), Lookup([7; 16]))
        .is_err());
    let current = desk.collaborate(query).unwrap();
    assert_eq!(current.version, newer.version);
    assert_eq!(current.text.as_deref(), Some("文稿 + 另一端"));
    assert!(current.dirty);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "文稿");
}

#[test]
fn receipts_never_confirm_failed_saves_stale_edits_or_evicted_ids() {
    use crate::collab::Tracking::{Apply, Lookup};
    let server = TestServer::start();
    let files = tempfile::tempdir().unwrap();
    let root = root(&files);
    let path = files.path().join("notes");
    std::fs::write(&path, "start").unwrap();
    let client = server.client();
    let mut version = join(&client, &root, "session", "notes", "desk").version;
    let initial = request(&root, "session", "notes", "desk", Some(version));
    for i in 0u8..=128 {
        let mut edit = initial.clone();
        edit.known = Some(version);
        edit.edit = Some(format!("change {i}"));
        version = client
            .collaborate_tracked(edit, Apply([i; 16]))
            .unwrap()
            .version;
    }
    assert!(client
        .collaborate_tracked(initial.clone(), Lookup([0; 16]))
        .is_err());
    let stale = Request {
        edit: Some("stale".to_owned()),
        ..initial.clone()
    };
    assert!(client
        .collaborate_tracked(stale, Apply([201; 16]))
        .unwrap()
        .text
        .is_some());
    assert!(client
        .collaborate_tracked(initial.clone(), Lookup([201; 16]))
        .is_err());
    let latest = Request {
        known: Some(version),
        ..initial
    };
    std::fs::write(&path, "external").unwrap();
    let save = Request {
        save: true,
        ..latest.clone()
    };
    assert!(
        client
            .collaborate_tracked(save, Apply([202; 16]))
            .unwrap()
            .conflict
    );
    assert!(client
        .collaborate_tracked(latest, Lookup([202; 16]))
        .is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "external");
}

#[test]
fn project_progress_follows_only_accepted_edits_across_devices() {
    let server = TestServer::start();
    let dir = tempfile::tempdir().unwrap();
    let root = root(&dir);
    for file in ["a", "b"] {
        std::fs::write(dir.path().join(file), "start").unwrap();
    }
    let desk = server.client();
    let laptop = server.client();
    let first = join(&desk, &root, "work", "a", "desk");
    let second = join(&laptop, &root, "work", "b", "laptop");
    let recent = || laptop.collab_progress(&root, "work").unwrap();
    assert_eq!(recent(), None);
    let mut edit = request(&root, "work", "a", "desk", Some(first.version));
    edit.edit = Some("中文🙂".into());
    edit.cursor = Some(4);
    assert!(desk.collaborate(edit.clone()).is_err());
    assert_eq!(recent(), None);
    edit.cursor = Some(2);
    let accepted = desk.collaborate(edit.clone()).unwrap();
    drop(desk);
    let p = recent().unwrap();
    assert_eq!(p.path, "a");
    assert_eq!(p.cursor, Some(2));
    assert_eq!(p.version, accepted.version);
    assert!(laptop.collab_progress(&root, "other").unwrap().is_none());
    let other = std::path::Path::new(&root).join("other");
    std::fs::create_dir(&other).unwrap();
    assert!(laptop
        .collab_progress(other.to_str().unwrap(), "work")
        .unwrap()
        .is_none());
    let mut update = request(&root, "work", "b", "laptop", Some(second.version));
    update.edit = Some("next".into());
    update.cursor = Some(4);
    let latest = laptop.collaborate(update).unwrap();
    assert_eq!(laptop.collaborate(edit).unwrap().version, accepted.version);
    let current = join(&laptop, &root, "work", "a", "laptop");
    assert_eq!(current.text.as_deref(), Some("中文🙂"));
    let mut save = request(&root, "work", "a", "laptop", Some(current.version));
    save.save = true;
    laptop.collaborate(save).unwrap();
    let p = recent().unwrap();
    assert_eq!(p.path, "b");
    assert_eq!(p.version, latest.version);
    assert_eq!(p.cursor, Some(4));
    assert!(laptop.collab_progress("relative", "work").is_err());
    assert!(laptop.collab_progress(&root, "../work").is_err());
}

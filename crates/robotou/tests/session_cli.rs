use std::fs::OpenOptions;
use std::process::{Command, Output};

use robotou_core::session::{save_session, PaneRecord, SessionFile};
use robotou_core::{PaneKind, Workspace};

fn robotou(home: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_robotou"))
        .env("ROBOTOU_HOME", home)
        .args(args)
        .output()
        .unwrap()
}

fn session(root: &std::path::Path) -> SessionFile {
    let ws = Workspace::default_tabs();
    let id = ws.tabs[0].layout.pane_ids()[0];
    SessionFile::capture(
        &ws,
        vec![PaneRecord::new(
            id,
            PaneKind::Files,
            serde_json::json!({ "root": root.to_string_lossy() }),
        )],
    )
}

#[test]
fn session_cli_lists_renames_deletes_and_prunes() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data");
    let sessions = data.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let root = home.path().join("project");
    std::fs::create_dir(&root).unwrap();
    save_session(&sessions.join("work.json"), &session(&root)).unwrap();
    let legacy = std::fs::read(sessions.join("work.json")).unwrap();

    let reserved_start = robotou(home.path(), &["--session", "folder-reserved"]);
    assert!(!reserved_start.status.success());
    assert!(String::from_utf8_lossy(&reserved_start.stderr).contains("folder-"));
    let invalid_start = robotou(home.path(), &["--session", "NUL"]);
    assert!(!invalid_start.status.success());
    assert!(String::from_utf8_lossy(&invalid_start.stderr).contains("invalid session name"));

    let listed = robotou(home.path(), &["session", "list", "--json"]);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let rows: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(rows[0]["name"], "work");
    assert_eq!(rows[0]["pane_count"], 1);
    assert_eq!(rows[0]["missing_local_root"], false);
    assert!(rows[0].get("session_id").is_none());
    assert_eq!(std::fs::read(sessions.join("work.json")).unwrap(), legacy);

    std::fs::write(data.join("last-session"), "work").unwrap();
    let renamed = robotou(home.path(), &["session", "rename", "work", "desk"]);
    assert!(renamed.status.success());
    assert!(!sessions.join("work.json").exists());
    assert!(sessions.join("desk.json").exists());
    let id = robotou_core::session::load_session(&sessions.join("desk.json"))
        .unwrap()
        .session_id
        .unwrap();
    let listed = robotou(home.path(), &["session", "list", "--json"]);
    let rows: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(rows[0]["session_id"], id.as_str());
    assert_eq!(
        std::fs::read_to_string(data.join("last-session")).unwrap(),
        "desk"
    );

    let case_renamed = robotou(home.path(), &["session", "rename", "desk", "DESK"]);
    assert!(case_renamed.status.success());
    assert!(sessions.join("DESK.json").exists());
    assert_eq!(
        robotou_core::session::load_session(&sessions.join("DESK.json"))
            .unwrap()
            .session_id
            .unwrap(),
        id
    );
    assert!(std::fs::read_dir(&sessions)
        .unwrap()
        .flatten()
        .any(|entry| { entry.file_name().to_string_lossy() == "DESK.json" }));
    assert_eq!(
        std::fs::read_to_string(data.join("last-session")).unwrap(),
        "DESK"
    );

    let reserved = robotou(
        home.path(),
        &["session", "rename", "DESK", "FOLDER-reserved"],
    );
    assert_eq!(reserved.status.code(), Some(2));
    assert!(sessions.join("DESK.json").exists());

    let deleted = robotou(home.path(), &["session", "delete", "DESK"]);
    assert!(deleted.status.success());
    assert!(!sessions.join("DESK.json").exists());
    assert!(!data.join("last-session").exists());

    let missing = home.path().join("missing");
    std::fs::create_dir(&missing).unwrap();
    let orphan = session(&missing);
    std::fs::remove_dir(&missing).unwrap();
    save_session(&sessions.join("folder-gone-1234.json"), &orphan).unwrap();
    std::fs::write(
        data.join("recent.json"),
        serde_json::json!([{"place":{"local":missing},"used":1}]).to_string(),
    )
    .unwrap();
    let preview = robotou(home.path(), &["session", "prune", "--json"]);
    assert!(preview.status.success());
    let plan: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(plan["recent"].as_array().unwrap().len(), 1);
    assert_eq!(plan["sessions"].as_array().unwrap().len(), 1);
    assert!(orphan_path_exists(&sessions));

    let pruned = robotou(home.path(), &["session", "prune", "--json", "--yes"]);
    assert!(pruned.status.success());
    let result: serde_json::Value = serde_json::from_slice(&pruned.stdout).unwrap();
    assert_eq!(result["recent_removed"], 1);
    assert_eq!(result["sessions_removed"], 1);
}

fn orphan_path_exists(sessions: &std::path::Path) -> bool {
    sessions.join("folder-gone-1234.json").exists()
}

#[test]
fn locked_sessions_cannot_be_renamed_deleted_or_pruned() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let root = home.path().join("project");
    std::fs::create_dir(&root).unwrap();
    save_session(&sessions.join("work.json"), &session(&root)).unwrap();
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sessions.join("work.lock"))
        .unwrap();
    lock.try_lock().unwrap();

    for args in [
        &["session", "rename", "work", "desk"][..],
        &["session", "delete", "work"][..],
    ] {
        let output = robotou(home.path(), args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("open in a running robotou"));
    }
    let aliased = robotou(home.path(), &["session", "delete", "WORK"]);
    assert!(!aliased.status.success());
    assert!(String::from_utf8_lossy(&aliased.stderr).contains("open in a running robotou"));

    let reserved = robotou(home.path(), &["--session", "WoRk"]);
    assert!(!reserved.status.success());
    assert!(String::from_utf8_lossy(&reserved.stderr).contains("open in a running robotou"));

    let new_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sessions.join("new.lock"))
        .unwrap();
    new_lock.try_lock().unwrap();
    let new_alias = robotou(home.path(), &["--session", "New"]);
    assert!(!new_alias.status.success());
    assert!(String::from_utf8_lossy(&new_alias.stderr).contains("open in a running robotou"));
    assert!(!sessions.join("New.json").exists());

    let missing = home.path().join("missing-locked");
    std::fs::create_dir(&missing).unwrap();
    let folder_name = "folder-locked-1234";
    save_session(
        &sessions.join(format!("{folder_name}.json")),
        &session(&missing),
    )
    .unwrap();
    std::fs::remove_dir(&missing).unwrap();
    let folder_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sessions.join(format!("{folder_name}.lock")))
        .unwrap();
    folder_lock.try_lock().unwrap();
    let pruned = robotou(home.path(), &["session", "prune", "--yes"]);
    assert!(!pruned.status.success());
    assert!(String::from_utf8_lossy(&pruned.stderr).contains("open in a running robotou"));
    assert!(sessions.join(format!("{folder_name}.json")).exists());

    assert!(sessions.join("work.json").exists());
    assert!(!sessions.join("desk.json").exists());
}

#[test]
fn case_identity_is_portable_and_ambiguous_files_are_refused() {
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("data/sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let root = home.path().join("project");
    std::fs::create_dir(&root).unwrap();
    save_session(&sessions.join("Work.json"), &session(&root)).unwrap();

    let case_only = robotou(home.path(), &["session", "rename", "work", "WORK"]);
    assert!(
        case_only.status.success(),
        "{}",
        String::from_utf8_lossy(&case_only.stderr)
    );
    assert!(sessions.join("WORK.json").exists());
    let lock_names: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name())
        .filter(|name| name.to_string_lossy().ends_with(".lock"))
        .collect();
    assert_eq!(lock_names, [std::ffi::OsString::from("work.lock")]);

    let second = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(sessions.join("work.json"));
    let Ok(mut second) = second else {
        // This filesystem already enforces the portable identity.
        return;
    };
    use std::io::Write as _;
    second
        .write_all(
            serde_json::to_string_pretty(&session(&root))
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
    drop(second);

    let ambiguous = robotou(home.path(), &["session", "rename", "WORK", "desk"]);
    assert!(!ambiguous.status.success());
    assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("ambiguous"));
    assert!(sessions.join("WORK.json").exists());
    assert!(sessions.join("work.json").exists());
}

#[test]
fn marker_failures_are_reported_without_claiming_or_completing_mutations() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data");
    let sessions = data.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let root = home.path().join("project");
    std::fs::create_dir(&root).unwrap();
    save_session(&sessions.join("work.json"), &session(&root)).unwrap();
    std::fs::create_dir(data.join("last-session")).unwrap();

    let renamed = robotou(home.path(), &["session", "rename", "work", "desk"]);
    assert!(!renamed.status.success());
    assert!(renamed.stdout.is_empty());
    assert!(sessions.join("work.json").exists());
    assert!(!sessions.join("desk.json").exists());

    let deleted = robotou(home.path(), &["session", "delete", "work"]);
    assert!(!deleted.status.success());
    assert!(deleted.stdout.is_empty());
    assert!(sessions.join("work.json").exists());
}

#[test]
fn prune_preserves_remote_backing_and_clears_an_orphan_marker() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data");
    let sessions = data.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let missing = home.path().join("missing");
    std::fs::create_dir(&missing).unwrap();
    let mut remote = session(&missing);
    remote.reopen = Some(robotou_core::session::RemoteReopen {
        target: "dev".into(),
        root: "/srv/project".into(),
        terminals: Vec::new(),
    });
    let remote_path = sessions.join("folder-remote-1234.json");
    save_session(&remote_path, &remote).unwrap();
    let orphan_path = sessions.join("folder-orphan-1234.json");
    save_session(&orphan_path, &session(&missing)).unwrap();
    std::fs::remove_dir(&missing).unwrap();
    std::fs::write(data.join("last-session"), "folder-orphan-1234").unwrap();

    let output = robotou(home.path(), &["session", "prune", "--yes", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(remote_path.exists());
    assert!(!orphan_path.exists());
    assert!(!data.join("last-session").exists());
}

use super::*;
use crate::desk::Desk;
use std::time::{Duration, Instant};

fn launch(session: &str, folder: Option<PathBuf>) -> Switch {
    Switch {
        session: session.into(),
        lock: None,
        folder,
        fresh: false,
        follow_named: false,
        recent_remote: None,
        select: None,
    }
}

fn route(desk: &mut Desk, app: &mut App, next: Switch) -> Result<()> {
    let client = std::thread::spawn(move || -> Result<()> {
        let named = next.folder.is_none();
        assert!(Instance::claim(&next, named, None, false)?.is_none());
        Ok(())
    });
    let deadline = Instant::now() + Duration::from_secs(8);
    while !client.is_finished() {
        assert!(Instant::now() < deadline, "routing stalled");
        desk.poll(app);
        std::thread::sleep(Duration::from_millis(2));
    }
    client.join().unwrap()
}

#[test]
fn routed_launches_use_the_callers_folder_and_keep_the_original_slot() {
    const CHILD: &str = "ROBOTOU_TEST_INSTANCE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("instance::tests::routed_launches_use_the_callers_folder_and_keep_the_original_slot")
            .args(["--exact", "--nocapture"])
            .env(CHILD,"1").env(robotou_core::config::HOME_ENV,home.path())
            .env_remove("ROBOTOU_SINGLE_INSTANCE").env_remove("ROBOTOU_DRAFT_KEY_FILE")
            .status().unwrap();
        assert!(status.success());
        return;
    }
    assert!(enabled());
    let config = robotou_core::config::config_path().unwrap();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "[workspace]\nsingle_instance = false\n").unwrap();
    assert!(!enabled());
    std::fs::write(&config, "[workspace]\nsingle_instance = true\n").unwrap();
    assert!(enabled());
    let data = robotou_core::config::data_dir().unwrap();
    let _data = workspaces::test_data_dir(&data);
    let root = tempfile::tempdir().unwrap();
    let other = root.path().join("other 目录");
    std::fs::create_dir(&other).unwrap();
    let name = launch("Original", None);
    let mut desk = Desk::default();
    desk.instance = Instance::claim(&name, true, None, false).unwrap();
    assert!(desk.instance.is_some());
    let mut app = App::new_with_root(root.path());
    app.execute("session.save", vec![name.session.clone()])
        .unwrap();
    desk.sync(&mut app);
    let original = app.desk.id;
    let mut reset = launch("Original", None);
    reset.fresh = true;
    assert!(Instance::claim(&reset, true, None, false).is_err());
    assert!(Instance::claim(&name, true, None, true).is_err());
    let host = ("example".into(), "/project".into());
    assert!(Instance::claim(&name, true, Some(&host), false).is_err());
    route(&mut desk, &mut app, launch("unused", Some(other.clone()))).unwrap();
    let second = app.desk.id;
    assert_ne!(second, original);
    assert_eq!(
        app.files_root().canonicalize().unwrap(),
        other.canonicalize().unwrap()
    );
    route(&mut desk, &mut app, launch("ORIGINAL", None)).unwrap();
    assert_eq!(app.desk.id, original);
    assert_eq!(app.session_name, "Original");
    app.execute("app.quit", vec![]).unwrap();
    assert!(route(&mut desk, &mut app, launch("Blocked", None)).is_err());
    app.answer_confirm(false);
    app.desk.display = Attachment::Detached;
    assert!(route(&mut desk, &mut app, launch("Hidden", None)).is_err());
    assert_eq!(app.desk.id, original);
    assert_eq!(app.desk.tabs.len(), 2);
    for name in ["Blocked", "Hidden"] {
        assert!(!data.join(format!("sessions/{name}.json")).exists());
    }
    app.desk.display = Attachment::Connected;
    route(&mut desk, &mut app, launch("unused", Some(other))).unwrap();
    assert_eq!(app.desk.id, second);
    assert_eq!(app.desk.tabs.len(), 2);
}

#[test]
fn late_request_cannot_cross_a_display_or_workspace_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut owner = Instance {
        socket: ipc::listen(dir.path(), ENDPOINT).unwrap(),
        pending: None,
    };
    let mut app = App::new_default();
    Desk::default().sync(&mut app);
    let intent = Intent::Named {
        name: app.session_name.clone(),
        cwd: dir.path().to_owned(),
    };
    for detached in [true, false] {
        let mut client = ipc::connect(dir.path(), ENDPOINT).unwrap();
        app.desk.display = if detached {
            Attachment::Detached
        } else {
            Attachment::Connected
        };
        assert!(!owner.poll(&mut app));
        assert!(owner.pending.is_some());
        app.desk.display = Attachment::Connected;
        if !detached {
            app.workspace_generation += 1;
        }
        ipc::send(&mut client, &intent).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !owner.poll(&mut app) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        let reason = ipc::recv::<Reply>(&mut client).unwrap().unwrap_err();
        assert!(
            reason.contains(if detached { "detached" } else { "changed" }),
            "{reason}"
        );
        assert!(app.desk.request.is_none());
    }
}

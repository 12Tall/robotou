//! End-to-end gate for the disposable alpha and beta hosts in ci/sshd/workspaces.sh.

use super::{message, press, wait_for, App, Arc, KeyCode, KeyEvent, KeyModifiers};
use robotou_lsp::{CatalogState, LspConfig, LspManager};
use robotou_remote::{lsp_install, HostLink, OpenSsh, SshOptions};
use std::path::Path;

fn open(base: &Path, slot: u64, host: &str, project: &str) -> (App, Arc<HostLink>) {
    let local = base.join(project);
    std::fs::create_dir(&local).unwrap();
    let ssh = OpenSsh::new(SshOptions {
        config_file: Some(std::env::var_os("ROBOTOU_TEST_SSHD_CONFIG").unwrap().into()),
        ..Default::default()
    });
    let mut app = App::new_with_root(&local);
    app.desk.id = slot;
    app.lsp = LspManager::with_spawner(
        LspConfig::defaults(),
        local,
        Box::new(|_, _, _, _| panic!("a remote language server must not start on the client")),
    );
    app.remote.ssh = ssh.clone();
    app.remote.transport = Arc::new(ssh);
    app.remote.open_files = crate::remote::open_on_server;
    app.remote.linker = None;
    app.remote.cache_base = Some(base.join("cache"));
    app.remote.hosts = robotou_remote::hosts::profiles_from_toml(&format!(
        "[[remote.hosts]]\nid = '{project}'\ndestination = '{host}'\nroot = '/home/robotou/ci-workspace/{project}'\n"
    )).unwrap();
    app.execute("remote.open", vec![project.into()]).unwrap();
    wait_for(&mut app, 30, "SSH workspace did not open", |app| {
        app.remote.workspace.is_some()
    });
    let workspace = app.remote.workspace.as_ref().unwrap();
    assert_eq!(workspace.destination, host);
    let link = workspace.host_link().unwrap();
    (app, link)
}

fn select_folder(app: &mut App, name: &str) {
    app.execute("panel.toggle_files", vec![]).unwrap();
    wait_for(app, 15, "missing remote folder", |app| {
        crate::tests::screen(app).contains(name)
    });
    press(app, KeyCode::End);
    assert_eq!(
        app.panes[&app.docks.files].file_selection(),
        [app.files_root().join(name)]
    );
}

#[test]
#[ignore = "needs the two disposable SSH containers prepared by ci/sshd/workspaces.sh"]
fn shared_language_tools_and_cross_host_copy() {
    let base = tempfile::tempdir().unwrap();
    let (mut source, alpha) = open(base.path(), 1, "alpha", "source");
    let (mut peer, other_alpha) = open(base.path(), 2, "alpha", "peer");
    let (mut target, beta) = open(base.path(), 3, "beta", "target");
    let available = |host: &HostLink| lsp_install::available_on_host(host, "go", "gopls").unwrap();
    assert!(!available(&alpha));
    assert!(!available(&beta));
    // Both projects request the same pinned package through independent SSH connections.
    // The fixture also checks the invocation count directly inside the container.
    source.run_cmdline("lsp install go");
    peer.run_cmdline("lsp install go");
    for app in [&mut source, &mut peer] {
        wait_for(app, 30, "shared gopls install failed", |app| {
            app.lsp
                .catalog()
                .iter()
                .any(|(lang, _, state)| lang == "go" && *state == CatalogState::Installed)
        });
    }
    assert!(available(&alpha) && available(&other_alpha));
    assert!(!available(&beta));
    let resolved = |app: &App, link: &HostLink| {
        let root = &app.remote.workspace.as_ref().unwrap().root;
        lsp_install::resolve_on_host(link, root, "go", "gopls", true)
            .unwrap()
            .unwrap()
    };
    let executable = resolved(&source, &alpha);
    assert_eq!(resolved(&peer, &other_alpha), executable);
    assert!(
        executable.starts_with("/home/robotou/.local/share/robotou/lsp/gopls/"),
        "{executable}"
    );
    assert!(!robotou_core::config::data_dir()
        .unwrap()
        .join("lsp")
        .exists());

    select_folder(&mut source, "package");
    select_folder(&mut target, "inbox");
    source.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    target.desk.clipboard = source.desk.clipboard.take();
    source.desk.parked = true;
    target.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
    let review = crate::confirm::asked(&target);
    for label in [
        "alpha:/home/robotou/ci-workspace/source/package",
        "beta:/home/robotou/ci-workspace/target/inbox",
    ] {
        assert!(review.contains(label), "{review}");
    }
    target.answer_confirm(true);
    assert!(target.transfer_running(), "{}", message(&target));
    wait_for(&mut target, 30, "SSH copy did not finish", |target| {
        source.tick();
        !target.transfer_running()
    });
    let result = target.last_transfer_status().unwrap();
    assert_eq!(result.counts.copied, 2, "{result:?}");
    assert!(!target
        .files_root()
        .join("inbox/package/first file.txt")
        .exists());
}

//! Opt-in acceptance: set ROBOTOU_PSES_ZIP to the pinned release and put pwsh on PATH.
use robotou_core::{DocSync, LspCall, LspCallKind, LspPos, LspReply};
use robotou_lsp::{install, LspConfig, LspManager};
use std::{
    fs,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires the official PowerShellEditorServices.zip and PowerShell 7"]
fn managed_powershell_finds_a_local_function() {
    let zip = fs::read(std::env::var_os("ROBOTOU_PSES_ZIP").expect("ROBOTOU_PSES_ZIP")).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("powershell with spaces ")
        .tempdir()
        .unwrap();
    // This integration-test binary runs one test with a disposable profile.
    std::env::set_var("ROBOTOU_HOME", dir.path());
    let root = install::host_root().unwrap();
    assert!(root.starts_with(dir.path()));
    install::install_release_bytes(
        &root,
        install::spec("powershell").unwrap(),
        &install::Platform::current(),
        &zip,
        &AtomicBool::new(false),
    )
    .unwrap();
    let project = dir.path().join("project");
    fs::create_dir(&project).unwrap();
    let path = project.join("sample.ps1");
    let text = "function Get-RobotouSample { 'sample' }\nGet-RobotouSample\n";
    fs::write(&path, text).unwrap();
    let mut manager = LspManager::new(LspConfig::defaults(), project);
    manager.sync(DocSync::Open {
        path: path.clone(),
        version: 1,
        text: text.into(),
        language: String::new(),
    });
    assert_eq!(manager.language_for_path(&path), Some("powershell"));
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut next = Instant::now();
    let mut found = false;
    while Instant::now() < deadline && !found {
        if Instant::now() >= next {
            manager.call(LspCall {
                path: path.clone(),
                version: 1,
                kind: LspCallKind::Definition {
                    pos: LspPos::new(1, 5),
                },
            });
            next = Instant::now() + Duration::from_secs(1);
        }
        for reply in manager.poll() {
            if let LspReply::Locations { items, .. } = reply {
                found |= items
                    .iter()
                    .any(|item| item.path == path && item.range.start.line == 0);
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let status = manager.status();
    manager.shutdown_all();
    assert!(
        found,
        "PowerShell did not return the definition: {status:?}"
    );
}

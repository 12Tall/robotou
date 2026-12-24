//! Opt-in browser tests use the production control and content listeners. Only
//! editor storage and the remote acknowledgement are simulated.
use super::*;
use robotou_core::i18n::{with_lang, Lang};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

struct Driver(Child);

impl Drop for Driver {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires Node, playwright-core and local Chromium; see docs/testing/file-web.md"]
fn isolated_browser() {
    let _guard = preview_guard();
    let cases =
        std::env::var("ROBOTOU_BROWSER_CASES").unwrap_or_else(|_| "local,remote,html,pdf".into());
    for case in cases.split(',') {
        assert!(matches!(case, "local" | "remote" | "html" | "pdf"));
        for lang in Lang::ALL {
            with_lang(lang, || run(case, lang));
        }
    }
}

fn run(case: &str, lang: Lang) {
    let root = tempfile::tempdir().unwrap();
    let mut driver = Driver(
        Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/file_web.cjs"))
            .arg(case)
            .arg(lang.code())
            .env_remove("DEBUG")
            .env_remove("PWDEBUG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = driver.0.stdin.take().unwrap();
    let output = driver.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let port: u16 = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("browser driver did not start")
        .parse()
        .unwrap();
    let (_, mut coordinator, mut bridge, _, identity) = fixture();
    let document = identity.document;
    let control_origin = coordinator.control_origin().unwrap();
    let (kind, source_kind, name, source) = match case {
        "html" => (
            DocumentKind::Html,
            AssetKind::Html,
            "demo.html",
            format!(
                r#"<!doctype html>
<body><script>
let isolated = false;
try {{ void parent.document.body }} catch {{ isolated = true }}
document.body.id = isolated && !document.referrer && !location.hash ? 'isolated' : 'exposed';
fetch('{control_origin}/api/document', {{method:'POST', body:'blocked'}})
.then(() => document.body.dataset.access='readable')
.catch(() => document.body.dataset.access='denied');
</script><script src="http://127.0.0.1:{port}/resource.js"></script></body>"#
            )
            .into_bytes(),
        ),
        "pdf" => (DocumentKind::Pdf, AssetKind::Pdf, "demo.pdf", pdf()),
        _ => (
            DocumentKind::Markdown,
            AssetKind::Markdown,
            "notes.md",
            b"# Original".to_vec(),
        ),
    };
    let path = root.path().join(name);
    std::fs::write(&path, &source).unwrap();
    if case != "pdf" {
        bridge.snapshots.get_mut(&document).unwrap().text =
            String::from_utf8(source.clone()).unwrap();
    }
    let profile = if case == "pdf" {
        OriginProfile::PdfOnly
    } else {
        OriginProfile::ActiveContent
    };
    let prepared = super::super::wiring::asset_wiring::prepare_local_preview(
        root.path(),
        &path,
        &source,
        source_kind,
        &control_origin,
        profile,
    )
    .unwrap();
    let remote = case == "remote";
    let registered = RegisteredDocument {
        identity,
        kind,
        title: name.into(),
        display_path: name.into(),
        workspace_label: "fixture".into(),
        location_label: if remote { "Test host" } else { "This machine" }.into(),
        preview_url: Some(prepared.viewer_url),
        preview_generation: 1,
        resources: Default::default(),
        remote,
    };
    let (_, url) = coordinator
        .open_session(registered, prepared.grant)
        .unwrap();
    coordinator.register_local_preview(
        document,
        LocalPreview {
            workspace_root: root.path().to_owned(),
            path: path.clone(),
            source_kind,
            profile,
            control_origin,
            rendered_epoch: 1,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lease: prepared.lease,
        },
    );
    // Keep the launch fragment off the command line, logs and filesystem.
    writeln!(input, "{url}").unwrap();
    let mut ctx = Ctx::new();
    let deadline = Instant::now() + Duration::from_secs(85);
    let mut stopped = false;
    loop {
        assert!(
            Instant::now() < deadline,
            "browser timeout: {case} {lang:?}"
        );
        coordinator.poll(&mut bridge, &mut ctx);
        if let Ok(command) = rx.recv_timeout(Duration::from_millis(5)) {
            match command.as_str() {
                "edit" => {
                    let snapshot = bridge.snapshots.get_mut(&document).unwrap();
                    snapshot.epoch.0 += 1;
                    snapshot.text = "# Outside edit".into();
                    snapshot.dirty = true;
                }
                "ack" if remote => {
                    let epoch = bridge.snapshots[&document].epoch;
                    coordinator.update_remote_save_state(
                        &path,
                        "sending",
                        false,
                        Some(1),
                        Some(epoch),
                    );
                    coordinator.update_remote_save_state(&path, "saved_host", true, Some(1), None);
                }
                "stop" => {
                    coordinator.close_all_sessions();
                    stopped = true;
                }
                _ => panic!("unexpected browser command"),
            }
            writeln!(input, "ok").unwrap();
        } else if let Some(status) = driver.0.try_wait().unwrap() {
            assert!(
                status.success() && stopped,
                "browser failed: {case} {lang:?}"
            );
            break;
        }
    }
    if matches!(case, "html" | "pdf") {
        assert!(bridge.saved.is_empty());
        assert_eq!(bridge.snapshots[&document].epoch, EditEpoch(1));
    } else {
        assert_eq!(bridge.saved.len(), 1);
        assert!(bridge.saved[0].contains("Browser edit"));
    }
}

// A real two-page PDF with different solid colors and a valid cross-reference table.
fn pdf() -> Vec<u8> {
    use std::fmt::Write as _;
    let mut bytes = String::from("%PDF-1.4\n");
    let mut xref = String::from("xref\n0 7\n0000000000 65535 f \n");
    for (index, obj) in [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 600] /Resources <<>> /Contents 5 0 R >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 600] /Resources <<>> /Contents 6 0 R >>",
        "<< /Length 25 >>\nstream\n1 0 0 rg 0 0 400 600 re f\nendstream",
        "<< /Length 25 >>\nstream\n0 0 1 rg 0 0 400 600 re f\nendstream",
    ]
    .iter()
    .enumerate()
    {
        writeln!(xref, "{:010} 00000 n ", bytes.len()).unwrap();
        writeln!(bytes, "{} 0 obj\n{obj}\nendobj", index + 1).unwrap();
    }
    let pos = bytes.len();
    write!(
        bytes,
        "{xref}trailer\n<< /Size 7 /Root 1 0 R >>\nstartxref\n{pos}\n%%EOF\n"
    )
    .unwrap();
    bytes.into_bytes()
}

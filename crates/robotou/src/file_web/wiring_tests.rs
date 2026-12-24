use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};
use robotou_core::web_edit::{
    DocumentApply, DocumentApplyResult, DocumentGeneration, DocumentId, DocumentRef, DocumentSave,
    DocumentSaveResult, DocumentSnapshot, EditEpoch, SaveLocation,
};
use robotou_core::Ctx;

use super::app::{channel, AppCommand, AppReply, DocumentKind, OperationId};
use super::assets::{AssetError, AssetKind, FrozenAssetSource};
use super::content::OriginProfile;
use super::session::{DocumentIdentity, SessionContext, SessionId, WorkspaceGeneration};
use super::wiring::{
    CloseRisk, DocumentBridge, FileWebCoordinator, LocalPreview, RegisteredDocument,
};

struct FakeBridge {
    snapshots: HashMap<DocumentRef, DocumentSnapshot>,
    saved: Vec<String>,
}

impl FakeBridge {
    fn with(document: DocumentRef, text: &str) -> Self {
        Self {
            snapshots: HashMap::from([(
                document,
                DocumentSnapshot {
                    document,
                    epoch: EditEpoch(1),
                    text: text.into(),
                    dirty: false,
                },
            )]),
            saved: Vec::new(),
        }
    }
}

impl DocumentBridge for FakeBridge {
    fn snapshot(&mut self, document: DocumentRef) -> Option<DocumentSnapshot> {
        self.snapshots.get(&document).cloned()
    }

    fn is_open(&self, document: DocumentRef) -> bool {
        self.snapshots.contains_key(&document)
    }

    fn apply(&mut self, apply: DocumentApply, _ctx: &mut Ctx) -> Option<DocumentApplyResult> {
        let snapshot = self.snapshots.get_mut(&apply.document)?;
        if snapshot.epoch != apply.expected_epoch {
            return Some(DocumentApplyResult::Stale {
                current: snapshot.clone(),
            });
        }
        snapshot.epoch = EditEpoch(snapshot.epoch.0 + 1);
        snapshot.text = apply.text;
        snapshot.dirty = true;
        Some(DocumentApplyResult::Applied(snapshot.clone()))
    }

    fn save(&mut self, save: DocumentSave, _ctx: &mut Ctx) -> Option<DocumentSaveResult> {
        let snapshot = self.snapshots.get(&save.document)?;
        if snapshot.epoch != save.expected_epoch {
            return Some(DocumentSaveResult::Stale {
                expected: save.expected_epoch,
                actual: snapshot.epoch,
            });
        }
        let epoch = snapshot.epoch;
        self.saved.push(snapshot.text.clone());
        self.snapshots.get_mut(&save.document).unwrap().dirty = false;
        Some(DocumentSaveResult::Saved {
            epoch,
            location: SaveLocation::Local,
        })
    }
}

fn fixture() -> (
    super::app::AppClient,
    FileWebCoordinator,
    FakeBridge,
    SessionContext,
    DocumentIdentity,
) {
    let document = DocumentRef {
        id: DocumentId(7),
        generation: DocumentGeneration(9),
    };
    let identity = DocumentIdentity {
        document,
        workspace: WorkspaceGeneration(3),
    };
    let context = SessionContext {
        session: SessionId(2),
        identity,
    };
    let (client, endpoint) = channel(8);
    let mut coordinator = FileWebCoordinator::new(endpoint, identity.workspace);
    coordinator.register_document(RegisteredDocument {
        identity,
        kind: DocumentKind::Markdown,
        title: "notes.md".into(),
        display_path: "notes.md".into(),
        workspace_label: "local".into(),
        location_label: "This machine".into(),
        preview_url: Some("http://127.0.0.1:41000/content".into()),
        preview_generation: 1,
        resources: Default::default(),
        remote: false,
    });
    (
        client,
        coordinator,
        FakeBridge::with(document, "old"),
        context,
        identity,
    )
}

fn dispatch_and_poll(
    client: super::app::AppClient,
    coordinator: &mut FileWebCoordinator,
    bridge: &mut FakeBridge,
    context: SessionContext,
    identity: DocumentIdentity,
    operation: Option<OperationId>,
    command: AppCommand,
) -> AppReply {
    let worker = thread::spawn(move || {
        client
            .dispatch(
                context,
                identity,
                operation,
                command,
                Duration::from_secs(1),
            )
            .unwrap()
    });
    let mut ctx = Ctx::new();
    for _ in 0..100 {
        let _ = coordinator.poll(bridge, &mut ctx);
        if worker.is_finished() {
            return worker.join().unwrap();
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!("request did not reach coordinator")
}

// These fixtures share the process-wide preview budget. Keep the guard
// until the coordinator and its leases have been dropped.
fn preview_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

fn remote_preview_fixture() -> (
    tempfile::TempDir,
    PathBuf,
    super::app::AppClient,
    FileWebCoordinator,
    FakeBridge,
    SessionContext,
    DocumentIdentity,
) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("notes.md");
    std::fs::write(&path, "old").unwrap();
    let (client, mut coordinator, bridge, context, identity) = fixture();
    coordinator.register_document(RegisteredDocument {
        identity,
        kind: DocumentKind::Markdown,
        title: "notes.md".into(),
        display_path: path.display().to_string(),
        workspace_label: "host".into(),
        location_label: "SSH host".into(),
        preview_url: Some("http://127.0.0.1:41000/content".into()),
        preview_generation: 1,
        resources: Default::default(),
        remote: true,
    });
    let prepared = super::wiring::asset_wiring::prepare_local_preview(
        root.path(),
        &path,
        b"old",
        AssetKind::Markdown,
        "http://127.0.0.1:42000",
        OriginProfile::ActiveContent,
    )
    .unwrap();
    coordinator.register_local_preview(
        identity.document,
        LocalPreview {
            workspace_root: root.path().to_path_buf(),
            path: path.clone(),
            source_kind: AssetKind::Markdown,
            profile: OriginProfile::ActiveContent,
            control_origin: "http://127.0.0.1:42000".into(),
            rendered_epoch: 1,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lease: prepared.lease,
        },
    );
    (root, path, client, coordinator, bridge, context, identity)
}

fn document_state(
    client: super::app::AppClient,
    coordinator: &mut FileWebCoordinator,
    bridge: &mut FakeBridge,
    context: SessionContext,
    identity: DocumentIdentity,
) -> super::app::DocumentModel {
    let reply = dispatch_and_poll(
        client,
        coordinator,
        bridge,
        context,
        identity,
        None,
        AppCommand::State,
    );
    let AppReply::Document(model) = reply else {
        panic!("expected document state")
    };
    model
}

#[test]
fn remote_upload_confirmation_tracks_the_saved_editor_epoch() {
    let _preview = preview_guard();
    let (_root, path, client, mut coordinator, mut bridge, context, identity) =
        remote_preview_fixture();
    let snapshot = bridge.snapshots.get_mut(&identity.document).unwrap();
    snapshot.epoch = EditEpoch(2);
    snapshot.text = "saved in editor".into();
    snapshot.dirty = false;

    coordinator.update_remote_save_state(&path, "sending", false, Some(1), Some(EditEpoch(2)));
    coordinator.update_remote_save_state(&path, "saved_host", true, Some(1), None);

    let state = document_state(client, &mut coordinator, &mut bridge, context, identity);
    assert_eq!(state.save_state, "saved_host");
    assert_eq!(state.local_saved_epoch, Some(2));
    assert_eq!(state.host_confirmed_epoch, Some(2));
}

#[test]
fn queued_remote_saves_and_conflict_resolutions_end_in_terminal_host_state() {
    let _preview = preview_guard();
    let (_root, path, client, mut coordinator, mut bridge, context, identity) =
        remote_preview_fixture();
    {
        let snapshot = bridge.snapshots.get_mut(&identity.document).unwrap();
        snapshot.epoch = EditEpoch(3);
        snapshot.text = "second save".into();
        snapshot.dirty = false;
    }

    coordinator.update_remote_save_state(&path, "sending", false, Some(1), Some(EditEpoch(2)));
    coordinator.update_remote_save_state(&path, "sending", false, Some(2), Some(EditEpoch(3)));
    coordinator.update_remote_save_state(&path, "saved_host", true, Some(1), None);
    let first = document_state(
        client.clone(),
        &mut coordinator,
        &mut bridge,
        context,
        identity,
    );
    assert_eq!(first.save_state, "sending");
    assert_eq!(first.host_confirmed_epoch, Some(2));

    coordinator.update_remote_save_state(&path, "failed", false, Some(2), None);
    coordinator.update_remote_save_state(&path, "sending", false, Some(3), Some(EditEpoch(3)));
    coordinator.update_remote_save_state(&path, "saved_host", true, Some(3), None);
    let second = document_state(
        client.clone(),
        &mut coordinator,
        &mut bridge,
        context,
        identity,
    );
    assert_eq!(second.save_state, "saved_host");
    assert_eq!(second.host_confirmed_epoch, Some(3));

    {
        let snapshot = bridge.snapshots.get_mut(&identity.document).unwrap();
        snapshot.epoch = EditEpoch(4);
        snapshot.text = "overwrite".into();
    }
    coordinator.update_remote_save_state(&path, "sending", false, Some(4), Some(EditEpoch(4)));
    coordinator.update_remote_save_state(&path, "saved_host", true, Some(4), None);
    let overwritten = document_state(
        client.clone(),
        &mut coordinator,
        &mut bridge,
        context,
        identity,
    );
    assert_eq!(overwritten.save_state, "saved_host");
    assert_eq!(overwritten.host_confirmed_epoch, Some(4));

    {
        let snapshot = bridge.snapshots.get_mut(&identity.document).unwrap();
        snapshot.epoch = EditEpoch(5);
        snapshot.text = "reverted host text".into();
    }
    coordinator.update_remote_save_state(&path, "saved_host", true, None, Some(EditEpoch(5)));
    let reverted = document_state(client, &mut coordinator, &mut bridge, context, identity);
    assert_eq!(reverted.save_state, "saved_host");
    assert_eq!(reverted.host_confirmed_epoch, Some(5));
}

#[test]
fn local_markdown_edit_flows_through_editor_then_explicit_save() {
    let (client, mut coordinator, mut bridge, context, identity) = fixture();
    let applied = dispatch_and_poll(
        client.clone(),
        &mut coordinator,
        &mut bridge,
        context,
        identity,
        Some(OperationId("apply-1".into())),
        AppCommand::Apply {
            expected_epoch: 1,
            text: "new text".into(),
        },
    );
    assert!(
        matches!(applied, AppReply::Applied(result) if result.accepted && result.current_epoch == 2)
    );
    assert_eq!(coordinator.lifecycle().pending_web_edits, 1);

    let saved = dispatch_and_poll(
        client,
        &mut coordinator,
        &mut bridge,
        context,
        identity,
        Some(OperationId("save-1".into())),
        AppCommand::Save { expected_epoch: 2 },
    );
    assert!(matches!(saved, AppReply::Saved(result) if result.state == "saved_local"));
    assert_eq!(bridge.saved, ["new text"]);
    assert_eq!(coordinator.lifecycle().pending_web_edits, 0);
}

#[test]
fn closing_the_owning_editor_document_revokes_its_browser_resources() {
    let (client, mut coordinator, mut bridge, context, identity) = fixture();
    let _ = dispatch_and_poll(
        client,
        &mut coordinator,
        &mut bridge,
        context,
        identity,
        None,
        AppCommand::State,
    );
    assert_eq!(coordinator.lifecycle().sessions, 1);
    bridge.snapshots.remove(&identity.document);
    assert!(coordinator.poll(&mut bridge, &mut Ctx::new()));
    assert_eq!(coordinator.lifecycle().sessions, 0);
}

#[test]
fn stale_workspace_cannot_route_to_editor() {
    let (client, mut coordinator, mut bridge, context, identity) = fixture();
    coordinator.switch_workspace(WorkspaceGeneration(4));
    let reply = dispatch_and_poll(
        client,
        &mut coordinator,
        &mut bridge,
        context,
        identity,
        None,
        AppCommand::Snapshot,
    );
    assert!(matches!(reply, AppReply::Rejected { .. }));
}

#[test]
fn close_all_cancels_pending_open_admission_and_removes_its_binding() {
    let (_, mut coordinator, _, _, identity) = fixture();
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    coordinator.insert_pending_open_for_test(identity.document, Arc::clone(&cancelled));
    coordinator.close_all_sessions();
    assert!(cancelled.load(std::sync::atomic::Ordering::Acquire));
    assert!(coordinator.document_refs().is_empty());
}

#[test]
fn session_close_revokes_browser_lifecycle_state() {
    let (client, mut coordinator, mut bridge, context, identity) = fixture();
    let _ = dispatch_and_poll(
        client.clone(),
        &mut coordinator,
        &mut bridge,
        context,
        identity,
        None,
        AppCommand::Snapshot,
    );
    assert_eq!(coordinator.lifecycle().sessions, 1);
    let reply = dispatch_and_poll(
        client,
        &mut coordinator,
        &mut bridge,
        context,
        identity,
        None,
        AppCommand::SessionClosed,
    );
    assert_eq!(reply, AppReply::Closed);
    assert_eq!(coordinator.lifecycle().sessions, 0);
    assert_eq!(coordinator.lifecycle().risk(), CloseRisk::Safe);
}

struct NoAssets;

impl FrozenAssetSource for NoAssets {
    fn read_frozen(&self, _path: &ScopedPath, _limit: usize) -> Result<Vec<u8>, AssetError> {
        Err(AssetError::Source("no linked assets".into()))
    }
}

#[test]
fn isolated_content_origin_has_no_control_api() {
    let _preview = preview_guard();
    let prepared =
        super::wiring::asset_wiring::prepare_preview(super::wiring::asset_wiring::PreviewInput {
            source_reader: std::sync::Arc::new(NoAssets),
            platform: EndpointPlatform::Unix,
            approved_parent: ScopedPath::root(),
            name: "index.html",
            source: b"<script>document.body.textContent='ok'</script>",
            source_kind: AssetKind::Html,
            control_origin: "http://127.0.0.1:42000",
            profile: OriginProfile::ActiveContent,
        })
        .unwrap();
    let viewer_url = prepared.viewer_url;
    let authority = viewer_url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let mut stream = TcpStream::connect(authority).unwrap();
    write!(
        stream,
        "GET /api/document HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 404"));
    assert!(!response.contains("Access-Control-Allow-Credentials"));
}

#[test]
fn asset_references_are_rewritten_to_document_scoped_capabilities() {
    let _preview = preview_guard();
    let root = tempfile::tempdir().unwrap();
    let page = root.path().join("index.html");
    std::fs::write(
        &page,
        "<link rel=\"stylesheet\" href=\"styles/site%2Ecss?v=1\"><img src=\"images/pixel%2Epng?size=1\"><img src=\"./images/pixel%2Epng#alias\">",
    )
    .unwrap();
    std::fs::create_dir(root.path().join("images")).unwrap();
    std::fs::create_dir(root.path().join("styles")).unwrap();
    std::fs::write(root.path().join("images/pixel.png"), b"png").unwrap();
    std::fs::write(
        root.path().join("styles/site.css"),
        "body { background: url('../images/pixel%2Epng?from=css') }",
    )
    .unwrap();
    let prepared = super::wiring::asset_wiring::prepare_local_preview(
        root.path(),
        &page,
        &std::fs::read(&page).unwrap(),
        AssetKind::Html,
        "http://127.0.0.1:42000",
        OriginProfile::ActiveContent,
    )
    .unwrap();
    assert!(prepared.blocked.is_empty());
    let authority = prepared
        .viewer_url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let target = prepared.viewer_url.split_once(authority).unwrap().1;
    let response = http_get(authority, target);
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.contains("/content/"));
    assert!(!response.contains("pixel%2Epng"));
    assert!(!response.contains("site%2Ecss"));
    let body = response.split_once("\r\n\r\n").unwrap().1;
    let stylesheet_path = body
        .split("href=\"")
        .nth(1)
        .and_then(|value| value.split('"').next())
        .unwrap();
    let stylesheet = http_get(authority, stylesheet_path);
    assert!(stylesheet.starts_with("HTTP/1.1 200"));
    assert!(stylesheet.contains("/content/"), "{stylesheet}");
    assert!(!stylesheet.contains("pixel%2Epng"));
}

fn viewer_body(url: &str) -> String {
    let authority = url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let target = url.split_once(authority).unwrap().1;
    http_get(authority, target)
        .split_once("\r\n\r\n")
        .unwrap()
        .1
        .to_string()
}

#[test]
fn preview_job_generations_are_never_reused_after_completion() {
    let (_, endpoint) = channel(2);
    let mut coordinator = FileWebCoordinator::new(endpoint, WorkspaceGeneration(1));
    let document = DocumentRef {
        id: DocumentId(43),
        generation: DocumentGeneration(1),
    };
    let old = coordinator.preview_job_generation_for_test(document, 1);
    let newer = coordinator.preview_job_generation_for_test(document, 2);
    coordinator.complete_preview_job_for_test(document);
    let third = coordinator.preview_job_generation_for_test(document, 3);
    assert_eq!((old, newer, third), (1, 2, 3));
}

#[test]
fn apply_tui_edit_and_refresh_publish_current_editor_text() {
    let _preview = preview_guard();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("notes.md");
    std::fs::write(&path, "opening").unwrap();
    let document = DocumentRef {
        id: DocumentId(44),
        generation: DocumentGeneration(1),
    };
    let identity = DocumentIdentity {
        document,
        workspace: WorkspaceGeneration(8),
    };
    let (_, endpoint) = channel(8);
    let mut coordinator = FileWebCoordinator::new(endpoint, identity.workspace);
    let control_origin = coordinator.control_origin().unwrap();
    let prepared = super::wiring::asset_wiring::prepare_local_preview(
        root.path(),
        &path,
        b"opening",
        AssetKind::Markdown,
        &control_origin,
        OriginProfile::ActiveContent,
    )
    .unwrap();
    let initial_url = prepared.viewer_url.clone();
    let registered = RegisteredDocument {
        identity,
        kind: DocumentKind::Markdown,
        title: "notes.md".into(),
        display_path: path.display().to_string(),
        workspace_label: "local".into(),
        location_label: "This machine".into(),
        preview_url: Some(initial_url.clone()),
        preview_generation: 1,
        resources: Default::default(),
        remote: false,
    };
    let (bootstrap, _) = coordinator
        .open_session(registered, prepared.grant)
        .unwrap();
    coordinator.register_local_preview(
        document,
        LocalPreview {
            workspace_root: root.path().to_path_buf(),
            path,
            source_kind: AssetKind::Markdown,
            profile: OriginProfile::ActiveContent,
            control_origin,
            rendered_epoch: 1,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lease: prepared.lease,
        },
    );
    let context = SessionContext {
        session: bootstrap.session,
        identity,
    };
    let (client, endpoint) = channel(8);
    coordinator.set_endpoint(endpoint);
    let mut bridge = FakeBridge::with(document, "opening");
    let applied = dispatch_and_poll(
        client.clone(),
        &mut coordinator,
        &mut bridge,
        context,
        identity,
        Some(OperationId("live-apply".into())),
        AppCommand::Apply {
            expected_epoch: 1,
            text: "from browser".into(),
        },
    );
    assert!(matches!(applied, AppReply::Applied(result) if result.accepted));
    let (applied_url, applied_generation) = (0..100)
        .find_map(|_| {
            let state = dispatch_and_poll(
                client.clone(),
                &mut coordinator,
                &mut bridge,
                context,
                identity,
                None,
                AppCommand::State,
            );
            let AppReply::Document(state) = state else {
                panic!("expected document state")
            };
            let url = state.preview_url?;
            (url != initial_url).then_some((url, state.preview_generation))
        })
        .expect("applied preview was published");
    assert!(viewer_body(&applied_url).contains("from browser"));

    let snapshot = bridge.snapshots.get_mut(&document).unwrap();
    snapshot.epoch = EditEpoch(3);
    snapshot.text = "from tui".into();
    snapshot.dirty = true;
    let _ = dispatch_and_poll(
        client.clone(),
        &mut coordinator,
        &mut bridge,
        context,
        identity,
        Some(OperationId("refresh-current".into())),
        AppCommand::Refresh {
            preview_generation: applied_generation,
        },
    );
    let refreshed = (0..100)
        .find_map(|_| {
            thread::sleep(Duration::from_millis(5));
            let _ = coordinator.poll(&mut bridge, &mut Ctx::new());
            let reply = dispatch_and_poll(
                client.clone(),
                &mut coordinator,
                &mut bridge,
                context,
                identity,
                None,
                AppCommand::State,
            );
            let AppReply::Document(document) = reply else {
                return None;
            };
            (document.preview_generation > applied_generation).then_some(document)
        })
        .expect("asynchronous refresh completed");
    assert!(viewer_body(refreshed.preview_url.as_deref().unwrap()).contains("from tui"));
}

#[test]
fn binary_refresh_reacquires_changed_image_bytes_before_advancing_generation() {
    let _preview = preview_guard();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("picture.png");
    std::fs::write(&path, b"old-image").unwrap();
    let document = DocumentRef {
        id: DocumentId(45),
        generation: DocumentGeneration(1),
    };
    let identity = DocumentIdentity {
        document,
        workspace: WorkspaceGeneration(9),
    };
    let (_, endpoint) = channel(8);
    let mut coordinator = FileWebCoordinator::new(endpoint, identity.workspace);
    let control_origin = coordinator.control_origin().unwrap();
    let prepared = super::wiring::asset_wiring::prepare_local_preview(
        root.path(),
        &path,
        b"old-image",
        AssetKind::Image,
        &control_origin,
        OriginProfile::ActiveContent,
    )
    .unwrap();
    let initial_url = prepared.viewer_url.clone();
    let registered = RegisteredDocument {
        identity,
        kind: DocumentKind::Image,
        title: "picture.png".into(),
        display_path: path.display().to_string(),
        workspace_label: "local".into(),
        location_label: "This machine".into(),
        preview_url: Some(initial_url.clone()),
        preview_generation: 1,
        resources: Default::default(),
        remote: false,
    };
    let (bootstrap, _) = coordinator
        .open_session(registered, prepared.grant)
        .unwrap();
    coordinator.register_local_preview(
        document,
        LocalPreview {
            workspace_root: root.path().to_path_buf(),
            path: path.clone(),
            source_kind: AssetKind::Image,
            profile: OriginProfile::ActiveContent,
            control_origin,
            rendered_epoch: 0,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lease: prepared.lease,
        },
    );
    std::fs::write(&path, b"new-image").unwrap();
    let context = SessionContext {
        session: bootstrap.session,
        identity,
    };
    let (client, endpoint) = channel(8);
    coordinator.set_endpoint(endpoint);
    let mut bridge = FakeBridge {
        snapshots: HashMap::new(),
        saved: Vec::new(),
    };
    let immediate = dispatch_and_poll(
        client.clone(),
        &mut coordinator,
        &mut bridge,
        context,
        identity,
        Some(OperationId("refresh-image".into())),
        AppCommand::Refresh {
            preview_generation: 1,
        },
    );
    assert!(matches!(immediate, AppReply::Document(model) if model.preview_generation == 1));
    let refreshed = (0..100)
        .find_map(|_| {
            thread::sleep(Duration::from_millis(5));
            let _ = coordinator.poll(&mut bridge, &mut Ctx::new());
            let reply = dispatch_and_poll(
                client.clone(),
                &mut coordinator,
                &mut bridge,
                context,
                identity,
                None,
                AppCommand::State,
            );
            let AppReply::Document(document) = reply else {
                return None;
            };
            (document.preview_generation > 1).then_some(document)
        })
        .expect("image refresh completed");
    assert_ne!(refreshed.preview_url.as_deref(), Some(initial_url.as_str()));
    assert_eq!(
        viewer_body(refreshed.preview_url.as_deref().unwrap()),
        "new-image"
    );
}

#[test]
fn revoked_session_rejects_an_already_queued_apply() {
    let (_, mut coordinator, mut bridge, _, identity) = fixture();
    let registered = RegisteredDocument {
        identity,
        kind: DocumentKind::Markdown,
        title: "notes.md".into(),
        display_path: "notes.md".into(),
        workspace_label: "local".into(),
        location_label: "This machine".into(),
        preview_url: Some("http://127.0.0.1:9/content".into()),
        preview_generation: 1,
        resources: Default::default(),
        remote: false,
    };
    let grant = super::session::ContentGrant::new(
        "http://127.0.0.1:9",
        Arc::new(super::session::NoopPreviewResources),
    );
    let (bootstrap, _) = coordinator.open_session(registered, grant).unwrap();
    let context = SessionContext {
        session: bootstrap.session,
        identity,
    };
    let (client, endpoint) = channel(2);
    coordinator.set_endpoint(endpoint);
    let reply = client
        .begin_dispatch(
            context,
            identity,
            Some(OperationId("queued-after-close".into())),
            AppCommand::Apply {
                expected_epoch: 1,
                text: "must not apply".into(),
            },
        )
        .unwrap();
    coordinator.revoke_session_for_test(context.session);
    let mut ctx = Ctx::new();
    coordinator.poll(&mut bridge, &mut ctx);
    assert_eq!(
        reply.recv_timeout(Duration::from_secs(1)).unwrap(),
        AppReply::Closed
    );
    assert_eq!(bridge.snapshots[&identity.document].text, "old");
}

fn http_get(authority: &str, target: &str) -> String {
    let mut stream = TcpStream::connect(authority).unwrap();
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[path = "browser_fixture.rs"]
mod browser_fixture;

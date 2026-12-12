//! Isolated loopback control plane for file preview and editing.
//!
//! FileWeb never shares a listener, token, route registry, or content capability with Mail. The
//! trusted shell is served from the control listener; every active document uses an already-created
//! separate content origin. Browser requests contain opaque document handles only, never paths.

#[path = "file_web/api.rs"]
pub mod api;
#[path = "file_web/app.rs"]
pub mod app;
#[path = "file_web/assets.rs"]
pub mod assets;
#[path = "file_web/content.rs"]
pub mod content;
#[path = "file_web/html_entities.rs"]
mod html_entities;
#[path = "file_web/i18n.rs"]
pub mod i18n;
#[path = "file_web/markdown.rs"]
pub mod markdown;
#[path = "file_web/session.rs"]
pub mod session;
#[path = "file_web/wiring.rs"]
pub mod wiring;

use std::sync::Arc;

use api::{ApiConfig, ControlApi};
use app::{channel, AppEndpoint};
use session::{ContentGrant, DocumentIdentity, SessionBootstrap, SessionError, SessionRegistry};

use crate::web_local::{ConnectionLimits, LoopbackServer};

pub struct FileWebService {
    api: ControlApi,
    server: LoopbackServer,
}

impl FileWebService {
    pub fn start(
        limits: ConnectionLimits,
        api_config: ApiConfig,
    ) -> std::io::Result<(Self, AppEndpoint)> {
        let (app, endpoint) = channel(limits.max_connections.max(1));
        let api = ControlApi::new(SessionRegistry::standard(), app, api_config);
        let admission = api.clone();
        let dispatcher = api.clone();
        let server = LoopbackServer::start(
            limits,
            Arc::new(move |request| admission.admit_headers(request)),
            Arc::new(move |request| dispatcher.handle(request)),
        )?;
        api.set_control_addr(server.addr());
        Ok((Self { api, server }, endpoint))
    }

    pub fn open_document(
        &self,
        identity: DocumentIdentity,
        content: ContentGrant,
    ) -> Result<SessionBootstrap, SessionError> {
        self.api.open_document(identity, content)
    }

    pub fn launch_url(&self, bootstrap: &SessionBootstrap) -> String {
        format!(
            "http://{}/app#token={}",
            self.server.addr(),
            bootstrap.token.as_str()
        )
    }

    pub fn control_addr(&self) -> std::net::SocketAddr {
        self.server.addr()
    }

    pub fn api(&self) -> &ControlApi {
        &self.api
    }

    pub fn shutdown(&mut self) {
        self.api.shutdown();
        self.server.shutdown();
    }
}

impl Drop for FileWebService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
#[path = "file_web/wiring_tests.rs"]
mod wiring_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use robotou_core::{DocumentGeneration, DocumentId, DocumentRef};

    use super::*;
    use crate::file_web::session::{NoopPreviewResources, WorkspaceGeneration};

    #[test]
    fn trusted_shell_contains_conflict_ime_recovery_and_i18n_guards() {
        let javascript = include_str!("file_web/ui.js");
        let html = include_str!("file_web/app.html");
        for guard in [
            "this.draftBaseEpoch ?? this.epoch",
            "if (this.composing || this.conflict) return false",
            "Draft acknowledgement had no accepted epoch.",
            "this.currentViewer.key === viewerKey",
            "this.elements.fatalDraft.select()",
            "outcomeIsUncertain(error)",
            "operation.epoch === this.epoch",
            "this.applySaveResult(result, conflict.operation)",
            "epoch: conflict.operation ? conflict.operation.epoch : this.epoch",
            "const submittedApply = this.applyUnknown || this.applyInFlight",
            "const matchesSubmittedApply = submittedApply && serverText === submittedApply.text",
        ] {
            assert!(javascript.contains(guard), "missing UI guard: {guard}");
        }
        assert!(html.contains("__ROBOTOU_I18N_JSON__"));
        assert!(html.contains("rel=\"icon\" href=\"/favicon.ico\""));
        assert!(html.contains("id=\"epoch-reapply-button\""));
        assert!(html.contains("id=\"fatal-draft\""));
    }

    #[test]
    fn bootstrap_uses_fragment_and_separate_content_origin() {
        let (mut service, _endpoint) =
            FileWebService::start(ConnectionLimits::default(), ApiConfig::default()).unwrap();
        let bootstrap = service
            .open_document(
                DocumentIdentity {
                    document: DocumentRef {
                        id: DocumentId(1),
                        generation: DocumentGeneration(2),
                    },
                    workspace: WorkspaceGeneration(3),
                },
                ContentGrant::new("http://127.0.0.1:49999", Arc::new(NoopPreviewResources)),
            )
            .unwrap();
        let url = service.launch_url(&bootstrap);
        assert!(url.contains("/app#token="));
        assert!(!url.contains("?token="));
        assert!(!bootstrap.content_origin.contains(bootstrap.token.as_str()));
        assert_ne!(
            bootstrap.content_origin,
            format!("http://{}", service.control_addr())
        );
        service.shutdown();
    }
}

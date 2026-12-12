use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use robotou_core::i18n::Lang;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::app::{AppClient, AppCommand, AppReply, DispatchError, DocumentModel, OperationId};
use super::session::{
    constant_time_eq, ContentGrant, DocumentIdentity, RevokeReason, SessionBootstrap,
    SessionContext, SessionError, SessionId, SessionRegistry,
};
use crate::web_local::{HttpRequest, HttpResponse, ResponsePolicy};

pub const TOKEN_HEADER: &str = "x-robotou-token";
pub const OPERATION_HEADER: &str = "x-robotou-operation-id";
pub const EPOCH_HEADER: &str = "x-robotou-expected-epoch";
pub const MAX_TEXT_BODY: usize = 16 * 1024 * 1024;
const MAX_OPERATION_ID: usize = 128;
const MAX_CACHED_OPERATIONS: usize = 1024;
const MAX_CACHED_OPERATION_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ApiConfig {
    pub app_timeout: Duration,
    pub language: Lang,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            app_timeout: Duration::from_secs(15),
            language: robotou_core::i18n::current(),
        }
    }
}

#[derive(Clone)]
pub struct ControlApi {
    inner: Arc<Inner>,
}

struct Inner {
    expected_host: RwLock<Option<String>>,
    control_origin: RwLock<Option<String>>,
    sessions: Mutex<SessionRegistry>,
    operations: Mutex<HashMap<MutationKey, MutationRecord>>,
    app: AppClient,
    config: ApiConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MutationKey {
    session: SessionId,
    operation: OperationId,
}

#[derive(Clone)]
struct MutationRecord {
    fingerprint: [u8; 32],
    state: MutationState,
}

#[derive(Clone)]
enum MutationState {
    Pending,
    Complete(HttpResponse),
    Evicted,
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SaveBody {
    operation_id: String,
    epoch: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConflictBody {
    operation_id: String,
    epoch: u64,
    action: String,
    observed_version: String,
}

impl ControlApi {
    pub fn new(registry: SessionRegistry, app: AppClient, config: ApiConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                expected_host: RwLock::new(None),
                control_origin: RwLock::new(None),
                sessions: Mutex::new(registry),
                operations: Mutex::new(HashMap::new()),
                app,
                config,
            }),
        }
    }

    /// Installs the exact loopback authority after the listener has bound its ephemeral port.
    pub fn set_control_addr(&self, address: SocketAddr) {
        let host = format!("{}:{}", address.ip(), address.port());
        *self
            .inner
            .expected_host
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(host.clone());
        *self
            .inner
            .control_origin
            .write()
            .unwrap_or_else(|error| error.into_inner()) = Some(format!("http://{host}"));
    }

    pub fn open_document(
        &self,
        identity: DocumentIdentity,
        content: ContentGrant,
    ) -> Result<SessionBootstrap, SessionError> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .open(identity, content, Instant::now())
    }

    pub(crate) fn replace_document_content(
        &self,
        identity: DocumentIdentity,
        content: ContentGrant,
    ) {
        let replaced = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace_content(identity, content);
        for resources in replaced {
            resources.release();
        }
    }

    pub fn is_current(&self, context: SessionContext) -> bool {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_current(context)
    }

    pub fn revoke_session(&self, session: SessionId, reason: RevokeReason) -> bool {
        let resources = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .detach_revoke(session, reason);
        self.remove_operations(session);
        if let Some(resources) = resources {
            resources.release();
            true
        } else {
            false
        }
    }

    pub fn launcher_exited(&self, session: SessionId) {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .launcher_exited(session);
    }

    pub fn revoke_workspace(&self, workspace: super::session::WorkspaceGeneration) -> usize {
        let resources = {
            let mut sessions = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let resources = sessions.detach_workspace(workspace, RevokeReason::WorkspaceSwitch);
            self.inner
                .operations
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|key, _| sessions.contains_session(key.session));
            resources
        };
        let count = resources.len();
        for resource in resources {
            resource.release();
        }
        count
    }

    pub fn expire_sessions(&self) -> usize {
        let resources = {
            let mut sessions = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let resources = sessions.detach_expired(Instant::now());
            self.inner
                .operations
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .retain(|key, _| sessions.contains_session(key.session));
            resources
        };
        let count = resources.len();
        for resource in resources {
            resource.release();
        }
        count
    }

    pub fn shutdown(&self) {
        let resources = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .detach_all();
        for resource in resources {
            resource.release();
        }
        self.inner
            .operations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    /// Header-only admission run by the shared parser before it allocates a request body.
    pub fn admit_headers(&self, request: &HttpRequest) -> Result<(), HttpResponse> {
        self.check_authority(request)?;
        if request.target.contains('?') {
            return Err(error(400, "query parameters are not accepted"));
        }
        if matches!(
            request.target.as_str(),
            "/app" | "/ui.js" | "/ui.css" | "/favicon.ico"
        ) {
            if request.method != "GET" {
                return Err(error(405, "shell assets are read-only"));
            }
            return declared_body_within(request, 0);
        }
        let maximum = route_body_limit(&request.method, &request.target)
            .ok_or_else(|| error(404, "route not found"))?;
        if request.header("cookie").is_some() {
            return Err(error(400, "cookies are not accepted"));
        }
        self.check_origin(request)?;
        let token = request
            .header(TOKEN_HEADER)
            .ok_or_else(|| error(401, "missing FileWeb token"))?;
        if token.is_empty() || token.len() > 256 {
            return Err(error(401, "invalid FileWeb token"));
        }
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .authenticate(token, Instant::now(), false)
            .map_err(|session_error| match session_error {
                SessionError::Expired => error(410, "FileWeb session expired"),
                _ => error(401, "invalid FileWeb token"),
            })?;
        declared_body_within(request, maximum)
    }

    pub fn handle(&self, request: &HttpRequest) -> HttpResponse {
        match self.handle_checked(request) {
            Ok(response) => response,
            Err(response) => response,
        }
    }

    fn handle_checked(&self, request: &HttpRequest) -> Result<HttpResponse, HttpResponse> {
        self.check_authority(request)?;
        let path = request.target.as_str();
        if path.contains('?') {
            return Err(error(400, "query parameters are not accepted"));
        }
        if matches!(path, "/app" | "/ui.js" | "/ui.css" | "/favicon.ico") {
            return self.serve_shell_asset(request);
        }
        if !path.starts_with("/api/") {
            return Err(error(404, "route not found"));
        }
        if request.header("cookie").is_some() {
            return Err(error(400, "cookies are not accepted"));
        }
        let token = request
            .header(TOKEN_HEADER)
            .ok_or_else(|| error(401, "missing FileWeb token"))?;
        if token.is_empty() || token.len() > 256 {
            return Err(error(401, "invalid FileWeb token"));
        }
        self.check_origin(request)?;
        let context = self.authenticate(token)?;
        self.route_authenticated(request, context)
    }

    fn check_authority(&self, request: &HttpRequest) -> Result<(), HttpResponse> {
        let expected = self
            .inner
            .expected_host
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| error(503, "FileWeb listener is not ready"))?;
        let host = request.header("host").unwrap_or_default();
        if !constant_time_eq(host.as_bytes(), expected.as_bytes()) {
            return Err(error(403, "wrong loopback authority"));
        }
        if request
            .header("sec-fetch-site")
            .is_some_and(|value| !matches!(value, "same-origin" | "none"))
        {
            return Err(error(403, "cross-site request rejected"));
        }
        Ok(())
    }

    fn check_origin(&self, request: &HttpRequest) -> Result<(), HttpResponse> {
        let origin = request.header("origin");
        let expected = self
            .inner
            .control_origin
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| error(503, "FileWeb listener is not ready"))?;
        let mutation = !matches!(request.method.as_str(), "GET" | "HEAD");
        if mutation {
            if origin != Some(expected.as_str()) {
                return Err(error(403, "mutation Origin does not match FileWeb"));
            }
        } else if origin.is_some_and(|value| value != expected) {
            return Err(error(403, "read Origin does not match FileWeb"));
        }
        Ok(())
    }

    fn authenticate(&self, token: &str) -> Result<SessionContext, HttpResponse> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .authenticate(token, Instant::now(), true)
            .map_err(|session_error| match session_error {
                SessionError::Expired => error(410, "FileWeb session expired"),
                _ => error(401, "invalid FileWeb token"),
            })
    }

    fn serve_shell_asset(&self, request: &HttpRequest) -> Result<HttpResponse, HttpResponse> {
        if request.method != "GET" {
            return Err(error(405, "shell assets are read-only"));
        }
        let response = match request.target.as_str() {
            "/app" => {
                let nonce = robotou_core::capability::random_text(18);
                let dictionary = super::i18n::dictionary(self.inner.config.language);
                let bootstrap = serde_json::to_string(&json!({
                    "language": self.inner.config.language.code(),
                    "strings": dictionary,
                }))
                .unwrap()
                .replace('<', "\\u003c");
                let body = include_str!("app.html")
                    .replace("__ROBOTOU_SCRIPT_NONCE__", &nonce)
                    .replace("__ROBOTOU_LANGUAGE__", self.inner.config.language.code())
                    .replace("__ROBOTOU_I18N_JSON__", &bootstrap)
                    .into_bytes();
                HttpResponse::new(200, "text/html; charset=utf-8", body, ResponsePolicy::TRUSTED)
                    .with_header(
                        "Content-Security-Policy",
                        format!(
                            "default-src 'none'; script-src 'nonce-{nonce}' 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-src http://127.0.0.1:*; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
                        ),
                    )
            }
            "/ui.js" => HttpResponse::new(
                200,
                "text/javascript; charset=utf-8",
                include_bytes!("ui.js").to_vec(),
                ResponsePolicy::TRUSTED,
            ),
            "/ui.css" => HttpResponse::new(
                200,
                "text/css; charset=utf-8",
                include_bytes!("ui.css").to_vec(),
                ResponsePolicy::TRUSTED,
            ),
            "/favicon.ico" => HttpResponse::new(
                200,
                "image/x-icon",
                include_bytes!("../../../robotou-core/assets/robotou.ico").to_vec(),
                ResponsePolicy::TRUSTED,
            ),
            _ => unreachable!(),
        };
        Ok(response)
    }

    fn route_authenticated(
        &self,
        request: &HttpRequest,
        context: SessionContext,
    ) -> Result<HttpResponse, HttpResponse> {
        match (request.method.as_str(), request.target.as_str()) {
            ("GET", "/api/document") => self.dispatch_read(context, AppCommand::Snapshot, None),
            ("GET", "/api/document/state") => self.dispatch_read(context, AppCommand::State, None),
            ("POST", "/api/heartbeat") => {
                require_empty(request)?;
                Ok(json_response(200, json!({"state": "alive"})))
            }
            _ => self.route_document(request, context),
        }
    }

    fn route_document(
        &self,
        request: &HttpRequest,
        context: SessionContext,
    ) -> Result<HttpResponse, HttpResponse> {
        let segments: Vec<_> = request.target.split('/').collect();
        if segments.len() < 5 || segments[1] != "api" || segments[2] != "documents" {
            return Err(error(404, "route not found"));
        }
        let handle = segments[3];
        let identity = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .validate_document(context, handle)
            .map_err(|_| error(404, "document not found"))?;
        match (request.method.as_str(), segments.as_slice()) {
            ("PUT", ["", "api", "documents", _, "draft"]) => self.apply(request, context, identity),
            ("POST", ["", "api", "documents", _, "save"]) => self.save(request, context, identity),
            ("POST", ["", "api", "documents", _, "refresh"]) => {
                self.refresh(request, context, identity)
            }
            ("POST", ["", "api", "documents", _, "conflicts", decision]) => {
                self.resolve_conflict(request, context, identity, decision)
            }
            ("GET", ["", "api", "documents", _, "operations", operation]) => {
                require_empty(request)?;
                self.operation_status(context, operation)
            }
            ("POST", ["", "api", "documents", _, "close"]) => {
                require_small_json(request, 2 * 1024)?;
                self.inner.app.notify_closed(context, identity);
                let resources = self
                    .inner
                    .sessions
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .detach_revoke(context.session, RevokeReason::AuthenticatedClose);
                if let Some(resources) = resources {
                    resources.release();
                }
                self.remove_operations(context.session);
                Ok(json_response(200, json!({"state": "closed"})))
            }
            _ => Err(error(404, "route not found")),
        }
    }

    fn apply(
        &self,
        request: &HttpRequest,
        context: SessionContext,
        identity: DocumentIdentity,
    ) -> Result<HttpResponse, HttpResponse> {
        if request.body.len() > MAX_TEXT_BODY {
            return Err(error(413, "draft exceeds the text limit"));
        }
        if !request.header("content-type").is_some_and(|value| {
            value.eq_ignore_ascii_case("text/plain; charset=utf-8")
                || value.eq_ignore_ascii_case("text/plain")
        }) {
            return Err(error(400, "draft must be UTF-8 text/plain"));
        }
        let text = String::from_utf8(request.body.clone())
            .map_err(|_| error(400, "draft is not valid UTF-8"))?;
        let operation = operation_header(request)?;
        let epoch = integer_header(request, EPOCH_HEADER)?;
        self.dispatch_mutation(
            context,
            identity,
            operation,
            fingerprint(request),
            AppCommand::Apply {
                expected_epoch: epoch,
                text,
            },
        )
    }

    fn save(
        &self,
        request: &HttpRequest,
        context: SessionContext,
        identity: DocumentIdentity,
    ) -> Result<HttpResponse, HttpResponse> {
        require_small_json(request, 4 * 1024)?;
        let body: SaveBody = serde_json::from_slice(&request.body)
            .map_err(|_| error(400, "invalid save request"))?;
        let operation = validate_operation(body.operation_id)?;
        self.dispatch_mutation(
            context,
            identity,
            operation,
            fingerprint(request),
            AppCommand::Save {
                expected_epoch: body.epoch,
            },
        )
    }

    fn resolve_conflict(
        &self,
        request: &HttpRequest,
        context: SessionContext,
        identity: DocumentIdentity,
        raw_decision: &str,
    ) -> Result<HttpResponse, HttpResponse> {
        require_small_json(request, 4 * 1024)?;
        let body: ConflictBody = serde_json::from_slice(&request.body)
            .map_err(|_| error(400, "invalid conflict request"))?;
        if !matches!(body.action.as_str(), "overwrite" | "skip" | "cancel") {
            return Err(error(400, "invalid conflict action"));
        }
        let decision = raw_decision
            .parse::<u64>()
            .map_err(|_| error(400, "invalid conflict decision"))?;
        let operation = validate_operation(body.operation_id)?;
        self.dispatch_mutation(
            context,
            identity,
            operation,
            fingerprint(request),
            AppCommand::ResolveConflict {
                expected_epoch: body.epoch,
                decision,
                observed_version: body.observed_version,
                action: body.action,
            },
        )
    }

    fn refresh(
        &self,
        request: &HttpRequest,
        context: SessionContext,
        identity: DocumentIdentity,
    ) -> Result<HttpResponse, HttpResponse> {
        require_small_json(request, 4 * 1024)?;
        let body: Value = serde_json::from_slice(&request.body)
            .map_err(|_| error(400, "invalid refresh request"))?;
        let operation = validate_operation(
            body.get("operationId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        )?;
        let generation = body
            .get("generation")
            .and_then(Value::as_u64)
            .ok_or_else(|| error(400, "missing preview generation"))?;
        self.dispatch_mutation(
            context,
            identity,
            operation,
            fingerprint(request),
            AppCommand::Refresh {
                preview_generation: generation,
            },
        )
    }

    fn dispatch_read(
        &self,
        context: SessionContext,
        command: AppCommand,
        operation: Option<OperationId>,
    ) -> Result<HttpResponse, HttpResponse> {
        let reply = self
            .inner
            .app
            .dispatch(
                context,
                context.identity,
                operation,
                command,
                self.inner.config.app_timeout,
            )
            .map_err(dispatch_error)?;
        if !self.is_current(context) {
            return Err(error(410, "FileWeb session is no longer current"));
        }
        app_response(reply, self.document_handle(context))
    }

    fn dispatch_mutation(
        &self,
        context: SessionContext,
        identity: DocumentIdentity,
        operation: OperationId,
        request_fingerprint: [u8; 32],
        command: AppCommand,
    ) -> Result<HttpResponse, HttpResponse> {
        let key = MutationKey {
            session: context.session,
            operation: operation.clone(),
        };
        {
            let mut operations = self
                .inner
                .operations
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(existing) = operations.get(&key) {
                if existing.fingerprint != request_fingerprint {
                    return Err(error(409, "operation ID was reused for another request"));
                }
                return match &existing.state {
                    MutationState::Pending => Ok(json_response(
                        202,
                        json!({"operationId": operation.0, "state": "pending"}),
                    )),
                    MutationState::Complete(response) => Ok(response.clone()),
                    MutationState::Evicted => Ok(json_response(
                        409,
                        json!({
                            "operationId": operation.0,
                            "state": "complete_evicted",
                            "error": "operation completed but its cached response expired; it will not be replayed"
                        }),
                    )),
                    MutationState::Unknown => Ok(json_response(
                        409,
                        json!({
                            "operationId": operation.0,
                            "state": "unknown",
                            "error": "outcome unknown; query state before retrying"
                        }),
                    )),
                };
            }
            if operations.len() >= MAX_CACHED_OPERATIONS {
                return Err(error(
                    503,
                    "operation identity cache is full; reopen the preview session",
                ));
            }
            operations.insert(
                key.clone(),
                MutationRecord {
                    fingerprint: request_fingerprint,
                    state: MutationState::Pending,
                },
            );
        }

        let reply =
            match self
                .inner
                .app
                .begin_dispatch(context, identity, Some(operation.clone()), command)
            {
                Ok(reply) => reply,
                Err(error_kind) => {
                    let response = attach_operation(dispatch_error(error_kind), &operation);
                    self.complete_operation(&key, response.clone());
                    return Err(response);
                }
            };
        match reply.recv_timeout(self.inner.config.app_timeout) {
            Ok(reply) => {
                let response = if self.is_current(context) {
                    match app_response(reply, self.document_handle(context)) {
                        Ok(response) | Err(response) => attach_operation(response, &operation),
                    }
                } else {
                    attach_operation(
                        error(410, "FileWeb session is no longer current"),
                        &operation,
                    )
                };
                self.complete_operation(&key, response.clone());
                if response.status >= 400 {
                    Err(response)
                } else {
                    Ok(response)
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if let Some(record) = self
                    .inner
                    .operations
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get_mut(&key)
                {
                    record.state = MutationState::Unknown;
                }
                let api = self.clone();
                let late_key = key.clone();
                let late_operation = operation.clone();
                std::thread::spawn(move || {
                    if let Ok(reply) = reply.recv() {
                        let response = match app_response(reply, api.document_handle(context)) {
                            Ok(response) | Err(response) => {
                                attach_operation(response, &late_operation)
                            }
                        };
                        api.complete_operation(&late_key, response);
                    }
                });
                Ok(json_response(
                    409,
                    json!({
                        "operationId": operation.0,
                        "state": "unknown",
                        "error": "outcome unknown; query operation status"
                    }),
                ))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let response =
                    attach_operation(dispatch_error(DispatchError::AppDisconnected), &operation);
                self.complete_operation(&key, response.clone());
                Err(response)
            }
        }
    }

    fn operation_status(
        &self,
        context: SessionContext,
        raw_operation: &str,
    ) -> Result<HttpResponse, HttpResponse> {
        let operation = validate_operation(raw_operation.to_string())?;
        let key = MutationKey {
            session: context.session,
            operation: operation.clone(),
        };
        let operations = self
            .inner
            .operations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(record) = operations.get(&key) else {
            return Ok(json_response(
                404,
                json!({"operationId": operation.0, "state": "not_found"}),
            ));
        };
        Ok(match &record.state {
            MutationState::Pending => {
                json_response(200, json!({"operationId": operation.0, "state": "pending"}))
            }
            MutationState::Unknown => {
                json_response(200, json!({"operationId": operation.0, "state": "unknown"}))
            }
            MutationState::Complete(response) if response.status < 400 => response.clone(),
            MutationState::Complete(response) => {
                let value: Value =
                    serde_json::from_slice(&response.body).unwrap_or_else(|_| json!({}));
                json_response(
                    200,
                    json!({
                        "operationId": operation.0,
                        "state": "rejected",
                        "error": value.get("error").and_then(Value::as_str).unwrap_or("operation rejected")
                    }),
                )
            }
            MutationState::Evicted => json_response(
                409,
                json!({
                    "operationId": operation.0,
                    "state": "complete_evicted",
                    "error": "operation completed but its cached response expired; it will not be replayed"
                }),
            ),
        })
    }

    fn complete_operation(&self, key: &MutationKey, response: HttpResponse) {
        let mut operations = self
            .inner
            .operations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(record) = operations.get_mut(key) {
            record.state = MutationState::Complete(response);
        }
        while cached_operation_bytes(&operations) > MAX_CACHED_OPERATION_BYTES {
            let removable = operations.iter().find_map(|(candidate, record)| {
                matches!(record.state, MutationState::Complete(_)).then_some(candidate.clone())
            });
            let Some(removable) = removable else {
                break;
            };
            if let Some(record) = operations.get_mut(&removable) {
                record.state = MutationState::Evicted;
            }
        }
    }

    fn document_handle(&self, context: SessionContext) -> String {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .document_handle(context)
            .unwrap_or_default()
            .to_string()
    }

    fn remove_operations(&self, session: SessionId) {
        self.inner
            .operations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|key, _| key.session != session);
    }
}

fn cached_operation_bytes(operations: &HashMap<MutationKey, MutationRecord>) -> usize {
    operations
        .values()
        .map(|record| match &record.state {
            MutationState::Complete(response) => response.body.len(),
            MutationState::Pending | MutationState::Evicted | MutationState::Unknown => 0,
        })
        .sum()
}

fn app_response(reply: AppReply, document_handle: String) -> Result<HttpResponse, HttpResponse> {
    match reply {
        AppReply::Document(model) => Ok(document_response(document_handle, model)),
        AppReply::Applied(result) => Ok(json_response(
            200,
            json!({
                "state": if result.accepted { "accepted" } else { "stale" },
                "accepted": result.accepted,
                "epoch": result.current_epoch,
                "currentEpoch": result.current_epoch,
                "currentText": result.current_text,
            }),
        )),
        AppReply::ApplyRefused { message, retryable } => Err(json_response(
            409,
            json!({"error": message, "state": "refused", "retryable": retryable}),
        )),
        AppReply::Saved(result) => Ok(json_response(200, serde_json::to_value(result).unwrap())),
        AppReply::Closed => Err(error(410, "document is closed")),
        AppReply::Rejected { message } => Err(error(409, message)),
    }
}

fn document_response(handle: String, model: DocumentModel) -> HttpResponse {
    let kind = serde_json::to_value(&model.kind).unwrap();
    json_response(
        200,
        json!({
            "document": {
                "id": handle,
                "kind": kind,
                "name": model.title,
                "path": model.display_path,
                "workspaceLabel": model.workspace,
                "locationLabel": model.location,
                "editable": model.text.is_some(),
            },
            "epoch": model.epoch,
            "previewGeneration": model.preview_generation,
            "source": model.text,
            "save": {
                "state": model.save_state,
                "dirty": model.dirty,
                "localSavedEpoch": model.local_saved_epoch,
                "hostConfirmedEpoch": model.host_confirmed_epoch,
            },
            "resources": model.resources,
            "viewer": model.preview_url.map(|url| json!({
                "url": url,
                "type": kind.clone(),
            })),
        }),
    )
}

fn attach_operation(response: HttpResponse, operation: &OperationId) -> HttpResponse {
    if !response.content_type.starts_with("application/json") {
        return response;
    }
    let mut value: Value = serde_json::from_slice(&response.body).unwrap_or_else(|_| json!({}));
    if let Some(object) = value.as_object_mut() {
        object.insert("operationId".into(), Value::String(operation.0.clone()));
    }
    json_response(response.status, value)
}

fn operation_header(request: &HttpRequest) -> Result<OperationId, HttpResponse> {
    validate_operation(
        request
            .header(OPERATION_HEADER)
            .unwrap_or_default()
            .to_string(),
    )
}

fn validate_operation(value: String) -> Result<OperationId, HttpResponse> {
    if value.is_empty()
        || value.len() > MAX_OPERATION_ID
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(error(400, "invalid operation ID"));
    }
    Ok(OperationId(value))
}

fn integer_header(request: &HttpRequest, name: &str) -> Result<u64, HttpResponse> {
    request
        .header(name)
        .ok_or_else(|| error(400, format!("missing {name}")))?
        .parse()
        .map_err(|_| error(400, format!("invalid {name}")))
}

fn require_empty(request: &HttpRequest) -> Result<(), HttpResponse> {
    if request.body.is_empty() {
        Ok(())
    } else {
        Err(error(413, "request body must be empty"))
    }
}

fn require_small_json(request: &HttpRequest, maximum: usize) -> Result<(), HttpResponse> {
    if request.body.len() > maximum {
        return Err(error(413, "request body is too large"));
    }
    if !request
        .header("content-type")
        .is_some_and(|value| value.eq_ignore_ascii_case("application/json"))
    {
        return Err(error(400, "request must use application/json"));
    }
    Ok(())
}

fn fingerprint(request: &HttpRequest) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(request.method.as_bytes());
    hash.update([0]);
    hash.update(request.target.as_bytes());
    hash.update([0]);
    hash.update(request.header(EPOCH_HEADER).unwrap_or_default().as_bytes());
    hash.update([0]);
    hash.update(&request.body);
    hash.finalize().into()
}

fn route_body_limit(method: &str, target: &str) -> Option<usize> {
    if matches!(
        (method, target),
        ("GET", "/api/document") | ("GET", "/api/document/state")
    ) {
        return Some(0);
    }
    if method == "POST" && target == "/api/heartbeat" {
        return Some(0);
    }
    let segments: Vec<_> = target.split('/').collect();
    match (method, segments.as_slice()) {
        ("PUT", ["", "api", "documents", _, "draft"]) => Some(MAX_TEXT_BODY),
        ("POST", ["", "api", "documents", _, "save" | "refresh"]) => Some(4 * 1024),
        ("POST", ["", "api", "documents", _, "conflicts", _]) => Some(4 * 1024),
        ("POST", ["", "api", "documents", _, "close"]) => Some(2 * 1024),
        ("GET", ["", "api", "documents", _, "operations", _]) => Some(0),
        _ => None,
    }
}

fn declared_body_within(request: &HttpRequest, maximum: usize) -> Result<(), HttpResponse> {
    let length = request
        .header("content-length")
        .unwrap_or("0")
        .parse::<usize>()
        .map_err(|_| error(400, "invalid Content-Length"))?;
    if length > maximum {
        Err(error(413, "request body is too large"))
    } else {
        Ok(())
    }
}

fn dispatch_error(error_kind: DispatchError) -> HttpResponse {
    match error_kind {
        DispatchError::Busy => error(503, "FileWeb app queue is busy"),
        DispatchError::AppDisconnected => error(503, "FileWeb app channel is closed"),
        DispatchError::TimedOut => error(504, "FileWeb app request timed out"),
    }
}

fn json_response(status: u16, value: Value) -> HttpResponse {
    HttpResponse::new(
        status,
        "application/json; charset=utf-8",
        serde_json::to_vec(&value).unwrap(),
        ResponsePolicy::TRUSTED,
    )
}

fn error(status: u16, message: impl Into<String>) -> HttpResponse {
    json_response(status, json!({"error": message.into()}))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use robotou_core::{DocumentGeneration, DocumentId, DocumentRef};

    use super::*;
    use crate::file_web::app::{channel, AppEndpoint, ApplyResult, DocumentKind};
    use crate::file_web::session::{NoopPreviewResources, WorkspaceGeneration};
    use crate::web_local::{ConnectionLimits, LoopbackServer};

    fn harness_request(address: SocketAddr, raw: &str) -> String {
        let mut stream = TcpStream::connect(address).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut bytes = Vec::new();
        match stream.read_to_end(&mut bytes) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            Err(error) => panic!("could not read test response: {error}"),
        }
        String::from_utf8(bytes).unwrap()
    }

    struct Harness {
        api: ControlApi,
        server: LoopbackServer,
        bootstrap: SessionBootstrap,
        dispatches: Arc<AtomicUsize>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl Harness {
        fn new(timeout: Duration) -> Self {
            let (client, endpoint) = channel(8);
            let dispatches = Arc::new(AtomicUsize::new(0));
            let worker_dispatches = dispatches.clone();
            let worker = thread::spawn(move || run_app(endpoint, worker_dispatches));
            let api = ControlApi::new(
                SessionRegistry::default(),
                client,
                ApiConfig {
                    app_timeout: timeout,
                    ..ApiConfig::default()
                },
            );
            let admission_api = api.clone();
            let dispatch_api = api.clone();
            let server = LoopbackServer::start(
                ConnectionLimits::default(),
                Arc::new(move |request| admission_api.admit_headers(request)),
                Arc::new(move |request| dispatch_api.handle(request)),
            )
            .unwrap();
            api.set_control_addr(server.addr());
            let bootstrap = api
                .open_document(
                    DocumentIdentity {
                        document: DocumentRef {
                            id: DocumentId(4),
                            generation: DocumentGeneration(8),
                        },
                        workspace: WorkspaceGeneration(12),
                    },
                    ContentGrant::new("http://127.0.0.1:49001", Arc::new(NoopPreviewResources)),
                )
                .unwrap();
            Self {
                api,
                server,
                bootstrap,
                dispatches,
                worker: Some(worker),
            }
        }

        fn origin(&self) -> String {
            format!("http://{}", self.server.addr())
        }

        fn request(&self, raw: String) -> String {
            harness_request(self.server.addr(), &raw)
        }

        fn get(&self, path: &str, extra: &str) -> String {
            self.request(format!(
                "GET {path} HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: {}\r\n{extra}\r\n",
                self.server.addr(),
                self.bootstrap.token.as_str()
            ))
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.api.shutdown();
            if let Some(worker) = self.worker.take() {
                // Closing the server/API does not close the app channel while `api` is alive;
                // the synthetic worker exits after observing a close notification or timeout.
                let _ = worker.join();
            }
        }
    }

    fn run_app(endpoint: AppEndpoint, dispatches: Arc<AtomicUsize>) {
        while let Ok(request) = endpoint.recv_timeout(Duration::from_millis(100)) {
            dispatches.fetch_add(1, Ordering::SeqCst);
            let reply = match request.command {
                AppCommand::Snapshot | AppCommand::State | AppCommand::Refresh { .. } => {
                    AppReply::Document(DocumentModel {
                        epoch: 3,
                        preview_generation: 1,
                        kind: DocumentKind::Markdown,
                        title: "safe.md".into(),
                        display_path: "docs/safe.md".into(),
                        workspace: "fixture".into(),
                        location: "This machine".into(),
                        text: Some("hello".into()),
                        preview_url: Some("http://127.0.0.1:49001/content".into()),
                        dirty: false,
                        save_state: "confirmed".into(),
                        local_saved_epoch: Some(3),
                        host_confirmed_epoch: None,
                        resources: Default::default(),
                    })
                }
                AppCommand::Apply { expected_epoch, .. } => AppReply::Applied(ApplyResult {
                    accepted: true,
                    current_epoch: expected_epoch + 1,
                    current_text: None,
                }),
                AppCommand::Save { expected_epoch } => {
                    AppReply::Saved(super::super::app::SaveResult {
                        state: "confirmed".into(),
                        epoch: expected_epoch,
                        message: None,
                        outcome_unknown: false,
                        conflict: None,
                    })
                }
                AppCommand::ResolveConflict { .. } => AppReply::Rejected {
                    message: "not used by this fixture".into(),
                },
                AppCommand::SessionClosed => break,
            };
            let _ = request.respond(reply);
        }
    }

    #[test]
    fn favicon_is_an_embedded_public_shell_asset() {
        let harness = Harness::new(Duration::from_secs(1));
        let mut stream = TcpStream::connect(harness.server.addr()).unwrap();
        write!(
            stream,
            "GET /favicon.ico HTTP/1.1\r\nHost: {}\r\n\r\n",
            harness.server.addr()
        )
        .unwrap();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        let split = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let headers = String::from_utf8(response[..split].to_vec()).unwrap();
        assert!(headers.starts_with("HTTP/1.1 200"));
        assert!(headers.contains("Content-Type: image/x-icon"));
        assert_eq!(
            &response[split..],
            include_bytes!("../../../robotou-core/assets/robotou.ico")
        );
    }

    #[test]
    fn policy_rejects_token_host_origin_and_other_port_before_dispatch() {
        let harness = Harness::new(Duration::from_secs(1));
        let wrong_host = harness.request(format!(
            "GET /api/document HTTP/1.1\r\nHost: 127.0.0.1:1\r\nX-Robotou-Token: {}\r\n\r\n",
            harness.bootstrap.token.as_str()
        ));
        assert!(wrong_host.starts_with("HTTP/1.1 403"));
        let wrong_token = harness.request(format!(
            "GET /api/document HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: wrong\r\n\r\n",
            harness.server.addr()
        ));
        assert!(wrong_token.starts_with("HTTP/1.1 401"));
        for origin in ["null", "http://evil.invalid", "http://127.0.0.1:9"] {
            let body = "{\"operationId\":\"save-1\",\"epoch\":3}";
            let response = harness.request(format!(
                "POST /api/documents/{}/save HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: {}\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                harness.bootstrap.document_handle,
                harness.server.addr(),
                harness.bootstrap.token.as_str(),
                body.len()
            ));
            assert!(response.starts_with("HTTP/1.1 403"), "{origin}: {response}");
        }
        let rejected_before_body = harness.request(format!(
            "PUT /api/documents/{}/draft HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: wrong\r\nOrigin: {}\r\nContent-Type: text/plain\r\nX-Robotou-Operation-Id: denied\r\nX-Robotou-Expected-Epoch: 3\r\nContent-Length: {}\r\n\r\n",
            harness.bootstrap.document_handle,
            harness.server.addr(),
            harness.origin(),
            MAX_TEXT_BODY
        ));
        assert!(rejected_before_body.starts_with("HTTP/1.1 401"));
        assert_eq!(harness.dispatches.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn public_shell_has_no_document_or_token_and_api_read_allows_missing_origin() {
        let harness = Harness::new(Duration::from_secs(1));
        let shell = harness.request(format!(
            "GET /app HTTP/1.1\r\nHost: {}\r\n\r\n",
            harness.server.addr()
        ));
        assert!(shell.starts_with("HTTP/1.1 200"));
        assert!(!shell.contains("safe.md"));
        assert!(!shell.contains(harness.bootstrap.token.as_str()));
        assert!(!shell.contains(&harness.bootstrap.document_handle));

        let snapshot = harness.get("/api/document", "");
        assert!(snapshot.starts_with("HTTP/1.1 200"));
        assert!(snapshot.contains("safe.md"));
        let foreign = harness.get("/api/document", "Origin: http://127.0.0.1:9\r\n");
        assert!(foreign.starts_with("HTTP/1.1 403"));
    }

    #[test]
    fn opaque_routes_body_limits_and_operation_deduplication_hold() {
        let harness = Harness::new(Duration::from_secs(1));
        let arbitrary = harness.get("/api/open?path=/tmp/secret", "");
        assert!(arbitrary.starts_with("HTTP/1.1 400"));
        let wrong_doc = harness.get("/api/documents/%2Ftmp%2Fsecret/operations/x", "");
        assert!(wrong_doc.starts_with("HTTP/1.1 404"));

        let text = "draft";
        let request = || {
            harness.request(format!(
                "PUT /api/documents/{}/draft HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: {}\r\nOrigin: {}\r\nContent-Type: text/plain; charset=utf-8\r\nX-Robotou-Operation-Id: apply-1\r\nX-Robotou-Expected-Epoch: 3\r\nContent-Length: {}\r\n\r\n{text}",
                harness.bootstrap.document_handle,
                harness.server.addr(),
                harness.bootstrap.token.as_str(),
                harness.origin(),
                text.len()
            ))
        };
        let accepted = request();
        assert!(accepted.starts_with("HTTP/1.1 200"));
        assert!(accepted.contains("\"epoch\":4"), "{accepted}");
        assert!(request().starts_with("HTTP/1.1 200"));
        assert_eq!(harness.dispatches.load(Ordering::SeqCst), 1);

        let second = "newer draft";
        let second_apply = harness.request(format!(
            "PUT /api/documents/{}/draft HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: {}\r\nOrigin: {}\r\nContent-Type: text/plain; charset=utf-8\r\nX-Robotou-Operation-Id: apply-2\r\nX-Robotou-Expected-Epoch: 4\r\nContent-Length: {}\r\n\r\n{second}",
            harness.bootstrap.document_handle,
            harness.server.addr(),
            harness.bootstrap.token.as_str(),
            harness.origin(),
            second.len()
        ));
        assert!(second_apply.contains("\"epoch\":5"), "{second_apply}");
        let save_body = "{\"operationId\":\"save-after-apply\",\"epoch\":5}";
        let save = harness.request(format!(
            "POST /api/documents/{}/save HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: {}\r\nOrigin: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{save_body}",
            harness.bootstrap.document_handle,
            harness.server.addr(),
            harness.bootstrap.token.as_str(),
            harness.origin(),
            save_body.len()
        ));
        assert!(save.starts_with("HTTP/1.1 200"), "{save}");
        assert!(save.contains("\"epoch\":5"), "{save}");
        assert_eq!(harness.dispatches.load(Ordering::SeqCst), 3);

        let oversized = "x".repeat(4097);
        let response = harness.request(format!(
            "POST /api/documents/{}/save HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: {}\r\nOrigin: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{oversized}",
            harness.bootstrap.document_handle,
            harness.server.addr(),
            harness.bootstrap.token.as_str(),
            harness.origin(),
            oversized.len()
        ));
        assert!(response.starts_with("HTTP/1.1 413"));
        assert_eq!(harness.dispatches.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn unknown_save_is_not_replayed_and_its_late_reply_is_reconciled() {
        let (client, endpoint) = channel(4);
        let dispatches = Arc::new(AtomicUsize::new(0));
        let observed = dispatches.clone();
        let worker = thread::spawn(move || {
            let request = endpoint.recv_timeout(Duration::from_secs(1)).unwrap();
            observed.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(60));
            assert!(request
                .respond(AppReply::Saved(super::super::app::SaveResult {
                    state: "confirmed".into(),
                    epoch: 3,
                    message: None,
                    outcome_unknown: false,
                    conflict: None,
                }))
                .is_ok());
            assert!(matches!(
                endpoint.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
        });
        let api = ControlApi::new(
            SessionRegistry::default(),
            client,
            ApiConfig {
                app_timeout: Duration::from_millis(10),
                ..ApiConfig::default()
            },
        );
        let dispatch_api = api.clone();
        let server = LoopbackServer::start(
            ConnectionLimits::default(),
            Arc::new(|_| Ok(())),
            Arc::new(move |request| dispatch_api.handle(request)),
        )
        .unwrap();
        api.set_control_addr(server.addr());
        let bootstrap = api
            .open_document(
                DocumentIdentity {
                    document: DocumentRef {
                        id: DocumentId(9),
                        generation: DocumentGeneration(2),
                    },
                    workspace: WorkspaceGeneration(3),
                },
                ContentGrant::new("http://127.0.0.1:49002", Arc::new(NoopPreviewResources)),
            )
            .unwrap();
        let body = "{\"operationId\":\"save-unknown\",\"epoch\":3}";
        let raw = format!(
            "POST /api/documents/{}/save HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: {}\r\nOrigin: http://{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            bootstrap.document_handle,
            server.addr(),
            bootstrap.token.as_str(),
            server.addr(),
            body.len()
        );
        let send = || {
            let mut stream = TcpStream::connect(server.addr()).unwrap();
            stream.write_all(raw.as_bytes()).unwrap();
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
        };
        let first = send();
        assert!(first.starts_with("HTTP/1.1 409"));
        assert!(first.contains("unknown"));
        let duplicate = send();
        assert!(duplicate.starts_with("HTTP/1.1 409"));
        assert!(duplicate.contains("unknown"));
        worker.join().unwrap();
        thread::sleep(Duration::from_millis(10));
        let status = harness_request(
            server.addr(),
            &format!(
                "GET /api/documents/{}/operations/save-unknown HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: {}\r\n\r\n",
                bootstrap.document_handle,
                server.addr(),
                bootstrap.token.as_str()
            ),
        );
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        assert!(status.contains("confirmed"), "{status}");
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn authenticated_close_revokes_the_document() {
        let harness = Harness::new(Duration::from_secs(1));
        let body = "{}";
        let close = harness.request(format!(
            "POST /api/documents/{}/close HTTP/1.1\r\nHost: {}\r\nX-Robotou-Token: {}\r\nOrigin: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            harness.bootstrap.document_handle,
            harness.server.addr(),
            harness.bootstrap.token.as_str(),
            harness.origin(),
            body.len()
        ));
        assert!(close.starts_with("HTTP/1.1 200"));
        assert!(harness.get("/api/document", "").starts_with("HTTP/1.1 401"));
    }
}

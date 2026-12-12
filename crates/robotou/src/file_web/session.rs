use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use robotou_core::capability::random_text;
use robotou_core::DocumentRef;

/// Workspace incarnation pinned by a preview. A workspace switch issues a new value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WorkspaceGeneration(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

/// Opaque authority sent only in the trusted shell URL fragment and token header.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SessionToken(String);

impl SessionToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SessionToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SessionToken([redacted])")
    }
}

/// Opaque read-only authority for the separately hosted document content origin.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ContentCapability(String);

impl ContentCapability {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ContentCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ContentCapability([redacted])")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DocumentIdentity {
    pub document: DocumentRef,
    pub workspace: WorkspaceGeneration,
}

/// Cleanup owned by the content-serving leaf (listener, immutable cache, or both).
pub trait PreviewResources: Send + Sync + 'static {
    fn release(&self);
    fn promote_replacement(&self) {}
}

#[derive(Default)]
pub struct NoopPreviewResources;

impl PreviewResources for NoopPreviewResources {
    fn release(&self) {}
}

/// An already-created, path-free content authority. FileWeb never accepts a path over HTTP.
#[derive(Clone)]
pub struct ContentGrant {
    pub origin: String,
    capability: ContentCapability,
    resources: Arc<dyn PreviewResources>,
}

impl ContentGrant {
    pub fn new(origin: impl Into<String>, resources: Arc<dyn PreviewResources>) -> Self {
        Self {
            origin: origin.into(),
            capability: ContentCapability(random_text(32)),
            resources,
        }
    }

    /// Capability to install in the read-only content listener before exposing its origin.
    pub fn capability(&self) -> &ContentCapability {
        &self.capability
    }
}

#[derive(Debug, Clone)]
pub struct SessionBootstrap {
    pub session: SessionId,
    pub token: SessionToken,
    pub document_handle: String,
    pub content_origin: String,
    pub content_capability: ContentCapability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeReason {
    AuthenticatedClose,
    LaunchFailed,
    DocumentClosed,
    WorkspaceSwitch,
    Shutdown,
    LeaseExpired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    Capacity { maximum: usize },
    Unknown,
    Expired,
    WrongWorkspace,
    WrongDocument,
    AuthorityCollision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionContext {
    pub session: SessionId,
    pub identity: DocumentIdentity,
}

struct Session {
    id: SessionId,
    token: SessionToken,
    document_handle: String,
    identity: DocumentIdentity,
    content_origin: String,
    content_capability: ContentCapability,
    resources: Arc<dyn PreviewResources>,
    last_heartbeat: Instant,
}

/// App-owned registry. It deliberately stores no source text, dirty buffer, or filesystem path,
/// so revocation cannot discard editor work.
pub struct SessionRegistry {
    maximum_documents: usize,
    heartbeat_lease: Duration,
    next_session: u64,
    sessions: HashMap<SessionId, Session>,
    by_token: HashMap<String, SessionId>,
}

impl SessionRegistry {
    pub fn new(maximum_documents: usize, heartbeat_lease: Duration) -> Self {
        Self {
            maximum_documents,
            heartbeat_lease,
            next_session: 0,
            sessions: HashMap::new(),
            by_token: HashMap::new(),
        }
    }

    pub fn standard() -> Self {
        Self::new(4, Duration::from_secs(5 * 60))
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    pub fn open(
        &mut self,
        identity: DocumentIdentity,
        content: ContentGrant,
        now: Instant,
    ) -> Result<SessionBootstrap, SessionError> {
        if self.sessions.len() >= self.maximum_documents {
            content.resources.release();
            return Err(SessionError::Capacity {
                maximum: self.maximum_documents,
            });
        }
        self.next_session = self.next_session.wrapping_add(1).max(1);
        let id = SessionId(self.next_session);
        let token = self.unique_secret();
        let document_handle = self.unique_handle();
        let content_capability = content.capability.clone();
        if token.as_str() == content_capability.as_str()
            || content.origin.contains(token.as_str())
            || content.origin.contains(content_capability.as_str())
            || self.sessions.values().any(|session| {
                session.content_capability == content_capability
                    || session.content_origin == content.origin
            })
        {
            content.resources.release();
            return Err(SessionError::AuthorityCollision);
        }
        let session = Session {
            id,
            token: token.clone(),
            document_handle: document_handle.clone(),
            identity,
            content_origin: content.origin.clone(),
            content_capability: content_capability.clone(),
            resources: content.resources,
            last_heartbeat: now,
        };
        self.by_token.insert(token.0.clone(), id);
        self.sessions.insert(id, session);
        Ok(SessionBootstrap {
            session: id,
            token,
            document_handle,
            content_origin: content.origin,
            content_capability,
        })
    }

    fn unique_secret(&self) -> SessionToken {
        loop {
            let candidate = SessionToken(random_text(32));
            if !self.by_token.contains_key(candidate.as_str()) {
                return candidate;
            }
        }
    }

    fn unique_handle(&self) -> String {
        loop {
            let candidate = random_text(18);
            if self
                .sessions
                .values()
                .all(|session| session.document_handle != candidate)
            {
                return candidate;
            }
        }
    }

    pub fn authenticate(
        &mut self,
        token: &str,
        now: Instant,
        refresh_lease: bool,
    ) -> Result<SessionContext, SessionError> {
        let Some(id) = self.sessions.values().find_map(|session| {
            constant_time_eq(session.token.as_str().as_bytes(), token.as_bytes())
                .then_some(session.id)
        }) else {
            return Err(SessionError::Unknown);
        };
        let expired = self.sessions.get(&id).is_none_or(|session| {
            now.duration_since(session.last_heartbeat) >= self.heartbeat_lease
        });
        if expired {
            self.revoke(id, RevokeReason::LeaseExpired);
            return Err(SessionError::Expired);
        }
        let session = self.sessions.get_mut(&id).ok_or(SessionError::Unknown)?;
        if refresh_lease {
            session.last_heartbeat = now;
        }
        Ok(SessionContext {
            session: session.id,
            identity: session.identity,
        })
    }

    pub fn validate_document(
        &self,
        context: SessionContext,
        handle: &str,
    ) -> Result<DocumentIdentity, SessionError> {
        let session = self
            .sessions
            .get(&context.session)
            .ok_or(SessionError::Unknown)?;
        if session.identity != context.identity {
            return Err(SessionError::WrongWorkspace);
        }
        if !constant_time_eq(session.document_handle.as_bytes(), handle.as_bytes()) {
            return Err(SessionError::WrongDocument);
        }
        Ok(session.identity)
    }

    pub(crate) fn replace_content(
        &mut self,
        identity: DocumentIdentity,
        content: ContentGrant,
    ) -> Vec<Arc<dyn PreviewResources>> {
        let mut replaced = Vec::new();
        for session in self
            .sessions
            .values_mut()
            .filter(|session| session.identity == identity)
        {
            session.content_origin = content.origin.clone();
            session.content_capability = content.capability.clone();
            replaced.push(std::mem::replace(
                &mut session.resources,
                Arc::clone(&content.resources),
            ));
        }
        replaced
    }

    pub fn content_authority(&self, context: SessionContext) -> Option<(&str, &ContentCapability)> {
        let session = self.sessions.get(&context.session)?;
        (session.identity == context.identity)
            .then_some((session.content_origin.as_str(), &session.content_capability))
    }

    pub fn document_handle(&self, context: SessionContext) -> Option<&str> {
        let session = self.sessions.get(&context.session)?;
        (session.identity == context.identity).then_some(session.document_handle.as_str())
    }

    pub fn contains_session(&self, id: SessionId) -> bool {
        self.sessions.contains_key(&id)
    }

    pub fn is_current(&self, context: SessionContext) -> bool {
        self.sessions
            .get(&context.session)
            .is_some_and(|session| session.identity == context.identity)
    }

    pub(crate) fn detach_revoke(
        &mut self,
        id: SessionId,
        _reason: RevokeReason,
    ) -> Option<Arc<dyn PreviewResources>> {
        let session = self.sessions.remove(&id)?;
        self.by_token.remove(session.token.as_str());
        Some(session.resources)
    }

    pub fn revoke(&mut self, id: SessionId, reason: RevokeReason) -> bool {
        let Some(resources) = self.detach_revoke(id, reason) else {
            return false;
        };
        resources.release();
        true
    }

    pub(crate) fn detach_workspace(
        &mut self,
        workspace: WorkspaceGeneration,
        reason: RevokeReason,
    ) -> Vec<Arc<dyn PreviewResources>> {
        let ids: Vec<_> = self
            .sessions
            .values()
            .filter_map(|session| (session.identity.workspace == workspace).then_some(session.id))
            .collect();
        ids.into_iter()
            .filter_map(|id| self.detach_revoke(id, reason))
            .collect()
    }

    pub fn revoke_workspace(
        &mut self,
        workspace: WorkspaceGeneration,
        reason: RevokeReason,
    ) -> usize {
        let resources = self.detach_workspace(workspace, reason);
        let count = resources.len();
        for resource in resources {
            resource.release();
        }
        count
    }

    pub(crate) fn detach_expired(&mut self, now: Instant) -> Vec<Arc<dyn PreviewResources>> {
        let ids: Vec<_> = self
            .sessions
            .values()
            .filter_map(|session| {
                (now.duration_since(session.last_heartbeat) >= self.heartbeat_lease)
                    .then_some(session.id)
            })
            .collect();
        ids.into_iter()
            .filter_map(|id| self.detach_revoke(id, RevokeReason::LeaseExpired))
            .collect()
    }

    pub fn expire(&mut self, now: Instant) -> usize {
        let resources = self.detach_expired(now);
        let count = resources.len();
        for resource in resources {
            resource.release();
        }
        count
    }

    /// Browser launcher process exit is not evidence that a browser tab closed.
    pub fn launcher_exited(&mut self, _id: SessionId) {}

    pub(crate) fn detach_all(&mut self) -> Vec<Arc<dyn PreviewResources>> {
        let ids: Vec<_> = self.sessions.keys().copied().collect();
        ids.into_iter()
            .filter_map(|id| self.detach_revoke(id, RevokeReason::Shutdown))
            .collect()
    }

    pub fn shutdown(&mut self) {
        for resource in self.detach_all() {
            resource.release();
        }
    }
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::standard()
    }
}

impl Drop for SessionRegistry {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut difference = left.len() ^ right.len();
    let maximum = left.len().max(right.len());
    for index in 0..maximum {
        let a = left.get(index).copied().unwrap_or_default();
        let b = right.get(index).copied().unwrap_or_default();
        difference |= usize::from(a ^ b);
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use robotou_core::{DocumentGeneration, DocumentId};

    use super::*;

    #[derive(Default)]
    struct ReleaseCounter(AtomicUsize);

    impl PreviewResources for ReleaseCounter {
        fn release(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn identity(id: u64, workspace: u64) -> DocumentIdentity {
        DocumentIdentity {
            document: DocumentRef {
                id: DocumentId(id),
                generation: DocumentGeneration(9),
            },
            workspace: WorkspaceGeneration(workspace),
        }
    }

    #[test]
    fn authority_spaces_are_unique_and_document_count_is_capped() {
        let now = Instant::now();
        let mut registry = SessionRegistry::new(2, Duration::from_secs(300));
        let first = registry
            .open(
                identity(1, 1),
                ContentGrant::new("http://127.0.0.1:41001", Arc::new(NoopPreviewResources)),
                now,
            )
            .unwrap();
        let second = registry
            .open(
                identity(2, 1),
                ContentGrant::new("http://127.0.0.1:41002", Arc::new(NoopPreviewResources)),
                now,
            )
            .unwrap();
        let mail_token = random_text(32);
        assert_ne!(first.token.as_str(), mail_token);
        assert_ne!(first.token, second.token);
        assert_ne!(first.content_capability, second.content_capability);
        assert_ne!(first.token.as_str(), first.content_capability.as_str());
        assert_ne!(first.content_origin, second.content_origin);
        assert!(matches!(
            registry.open(
                identity(3, 1),
                ContentGrant::new("http://127.0.0.1:41003", Arc::new(NoopPreviewResources)),
                now
            ),
            Err(SessionError::Capacity { maximum: 2 })
        ));
    }

    #[test]
    fn close_switch_shutdown_and_expiry_release_only_preview_resources() {
        let now = Instant::now();
        let counter = Arc::new(ReleaseCounter::default());
        let mut registry = SessionRegistry::new(4, Duration::from_secs(300));
        let one = registry
            .open(
                identity(1, 1),
                ContentGrant::new("http://127.0.0.1:42001", counter.clone()),
                now,
            )
            .unwrap();
        let _two = registry
            .open(
                identity(2, 2),
                ContentGrant::new("http://127.0.0.1:42002", counter.clone()),
                now,
            )
            .unwrap();
        registry.launcher_exited(one.session);
        assert_eq!(registry.len(), 2, "launcher exit must not revoke a tab");
        assert!(registry.revoke(one.session, RevokeReason::AuthenticatedClose));
        assert_eq!(
            registry.revoke_workspace(WorkspaceGeneration(2), RevokeReason::WorkspaceSwitch),
            1
        );
        assert_eq!(counter.0.load(Ordering::SeqCst), 2);

        let three = registry
            .open(
                identity(3, 3),
                ContentGrant::new("http://127.0.0.1:42003", counter.clone()),
                now,
            )
            .unwrap();
        assert!(registry
            .authenticate(three.token.as_str(), now + Duration::from_secs(299), true)
            .is_ok());
        assert_eq!(registry.expire(now + Duration::from_secs(590)), 0);
        assert_eq!(registry.expire(now + Duration::from_secs(600)), 1);
        assert_eq!(counter.0.load(Ordering::SeqCst), 3);

        registry
            .open(
                identity(4, 4),
                ContentGrant::new("http://127.0.0.1:42004", counter.clone()),
                now,
            )
            .unwrap();
        registry.shutdown();
        assert_eq!(counter.0.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn refreshed_content_replaces_the_resources_owned_by_the_session() {
        let now = Instant::now();
        let old = Arc::new(ReleaseCounter::default());
        let current = Arc::new(ReleaseCounter::default());
        let mut registry = SessionRegistry::default();
        let identity = identity(6, 10);
        let session = registry
            .open(
                identity,
                ContentGrant::new("http://127.0.0.1:42501", old.clone()),
                now,
            )
            .unwrap();
        let replaced = registry.replace_content(
            identity,
            ContentGrant::new("http://127.0.0.1:42502", current.clone()),
        );
        assert_eq!(replaced.len(), 1);
        for resource in replaced {
            resource.release();
        }
        assert_eq!(old.0.load(Ordering::SeqCst), 1);
        assert_eq!(current.0.load(Ordering::SeqCst), 0);
        assert!(registry.revoke(session.session, RevokeReason::AuthenticatedClose));
        assert_eq!(current.0.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn document_handles_are_opaque_and_generation_pinned() {
        let now = Instant::now();
        let mut registry = SessionRegistry::default();
        let bootstrap = registry
            .open(
                identity(7, 11),
                ContentGrant::new("http://127.0.0.1:43001", Arc::new(NoopPreviewResources)),
                now,
            )
            .unwrap();
        assert!(!bootstrap.document_handle.contains('/'));
        let context = registry
            .authenticate(bootstrap.token.as_str(), now, false)
            .unwrap();
        assert_eq!(
            registry.validate_document(context, &bootstrap.document_handle),
            Ok(identity(7, 11))
        );
        assert_eq!(
            registry.validate_document(context, "/tmp/anything"),
            Err(SessionError::WrongDocument)
        );
    }
}

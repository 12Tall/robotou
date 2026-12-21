//! Shared primitives for loopback web surfaces.
//!
//! This module deliberately contains no route registry, session token, or application state.
//! Callers provide authentication and dispatch policies, and active-content services must use a
//! listener and capability space separate from trusted robotou APIs.

#[path = "web_local/http.rs"]
mod http;
#[path = "web_local/launcher.rs"]
mod launcher;
pub(crate) use launcher::snapshot_browser;

#[allow(unused_imports)]
pub use http::{
    try_reserve_response_memory, Authenticator, ConnectionLimits, CorsPolicy, Dispatcher,
    FramePolicy, HttpRequest, HttpResponse, LoopbackServer, ResponseMemoryPermit, ResponsePolicy,
    StreamingBody,
};
#[allow(unused_imports)]
pub use launcher::{
    detect_gui_available, detect_gui_available_with, detect_gui_available_with_overrides,
    launch_app_window, launch_app_window_with, BinaryLookup, CommandLauncher, EnvOverrides,
    LaunchMode, Platform,
};

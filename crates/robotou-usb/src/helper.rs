pub use crate::protocol::HelperCapabilities;
#[cfg(target_os = "linux")]
use crate::{linux::resolve_system_tool, linux::SystemTool, HelperRole};
use crate::{HelperReply, JournalId, UsbError, UsbErrorKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InternalRequest {
    Probe,
    Export,
    RecoverInspect,
    RecoverLease(JournalId),
    Import,
}

/// Parse only reserved internal argv. A reserved prefix always returns `Some`, including errors,
/// so malformed helper invocations cannot fall through to normal application startup.
pub fn parse_internal_request(args: &[String]) -> Option<Result<InternalRequest, UsbError>> {
    let first = args.first()?;
    match first.as_str() {
        "__usb-probe" => Some(if args.len() == 1 {
            Ok(InternalRequest::Probe)
        } else {
            Err(invalid_internal("__usb-probe takes no arguments"))
        }),
        "__usb-helper" => Some(parse_helper_args(&args[1..])),
        value if value.starts_with("__usb-") => {
            Some(Err(invalid_internal("unknown internal USB entry point")))
        }
        _ => None,
    }
}

fn parse_helper_args(args: &[String]) -> Result<InternalRequest, UsbError> {
    match args {
        [role] if role == "export" => Ok(InternalRequest::Export),
        [role] if role == "import" => Ok(InternalRequest::Import),
        [role, inspect] if role == "recover" && inspect == "--inspect" => {
            Ok(InternalRequest::RecoverInspect)
        }
        [role, lease, journal] if role == "recover" && lease == "--lease" => {
            JournalId::parse(journal).map(InternalRequest::RecoverLease)
        }
        _ => Err(invalid_internal("malformed __usb-helper arguments")),
    }
}

pub fn dispatch_internal(args: &[String]) -> Option<Result<HelperReply, UsbError>> {
    parse_internal_request(args).map(|request| request.and_then(dispatch_request))
}

fn dispatch_request(request: InternalRequest) -> Result<HelperReply, UsbError> {
    match request {
        InternalRequest::Probe => probe_capabilities().map(HelperReply::Capabilities),
        InternalRequest::Export
        | InternalRequest::RecoverInspect
        | InternalRequest::RecoverLease(_)
        | InternalRequest::Import => dispatch_privileged_stub(),
    }
}

#[cfg(target_os = "linux")]
fn probe_capabilities() -> Result<HelperCapabilities, UsbError> {
    let mut capabilities = HelperCapabilities::current(vec![
        HelperRole::Export,
        HelperRole::Import,
        HelperRole::Recover,
    ]);
    capabilities.sudo_available = resolve_system_tool(SystemTool::Sudo).is_ok();
    capabilities.usbip_available = resolve_system_tool(SystemTool::Usbip).is_ok();
    capabilities.modprobe_available = resolve_system_tool(SystemTool::Modprobe).is_ok();
    Ok(capabilities)
}

#[cfg(not(target_os = "linux"))]
fn probe_capabilities() -> Result<HelperCapabilities, UsbError> {
    Err(UsbError::unsupported())
}

#[cfg(target_os = "linux")]
fn dispatch_privileged_stub() -> Result<HelperReply, UsbError> {
    // SAFETY: geteuid has no preconditions and no side effects.
    if unsafe { libc::geteuid() } != 0 {
        Err(UsbError::new(
            UsbErrorKind::SudoRequired,
            "USB helper role requires effective UID 0",
        ))
    } else {
        Err(UsbError::new(
            UsbErrorKind::Unsupported,
            "USB helper role is not implemented in this pass",
        ))
    }
}

#[cfg(not(target_os = "linux"))]
fn dispatch_privileged_stub() -> Result<HelperReply, UsbError> {
    Err(UsbError::unsupported())
}

fn invalid_internal(message: impl Into<String>) -> UsbError {
    UsbError::new(UsbErrorKind::InvalidTransition, message)
}

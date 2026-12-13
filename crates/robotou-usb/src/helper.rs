pub use crate::protocol::HelperCapabilities;
#[cfg(target_os = "linux")]
use crate::HelperRole;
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
    capabilities.sudo_available = any_tool(&["/usr/bin/sudo", "/bin/sudo"]);
    capabilities.usbip_available = any_tool(&[
        "/usr/bin/usbip",
        "/usr/sbin/usbip",
        "/bin/usbip",
        "/sbin/usbip",
    ]);
    capabilities.modprobe_available =
        any_tool(&["/usr/sbin/modprobe", "/sbin/modprobe", "/usr/bin/modprobe"]);
    Ok(capabilities)
}

#[cfg(not(target_os = "linux"))]
fn probe_capabilities() -> Result<HelperCapabilities, UsbError> {
    Err(UsbError::unsupported())
}

#[cfg(target_os = "linux")]
fn any_tool(paths: &[&str]) -> bool {
    paths
        .iter()
        .any(|path| std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()))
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

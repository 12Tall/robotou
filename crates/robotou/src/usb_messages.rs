use robotou_core::i18n::tr;
use robotou_usb::{FailureReason, JournalId, UsbFailureDetail};

pub(crate) const USB_MESSAGE_KEYS: [&str; 30] = [
    "USB forwarding is available only from Linux to Linux",
    "USB forwarding on {endpoint} requires Linux 5.4 or newer for safe pidfd supervision",
    "USB forwarding needs usbip on {endpoint}; install the matching linux-tools/usbip package",
    "USB forwarding needs sudo on {endpoint}",
    "Cannot load {module} on {endpoint}; install kernel USB/IP support and check sudo permissions",
    "USB/IP driver support is missing on {endpoint}",
    "USB sudo password: {endpoint}",
    "Kept in memory only; never saved with SSH credentials",
    "Sudo on {endpoint} refused that password; type it again",
    "Sudo on {endpoint} requires a terminal or an unsupported authentication method",
    "Sudo policy on {endpoint} does not allow the USB helper",
    "USB forwarding cancelled; restoring the device",
    "USB device {device} is busy; close its applications and try again",
    "USB device {device} is unavailable: storage, input or network safety protection",
    "Cannot verify that USB device {device} is safe to forward",
    "Another USB exporter is active; stop it yourself before using robotou USB forwarding",
    "USB device {device} belongs to another owner; it was not changed",
    "Another robotou instance owns USB export on this machine",
    "USB device {device} was unplugged; checking export cleanup",
    "USB device {device} changed; its old driver settings will not be applied",
    "Cannot verify the USB recovery journal; no driver changes were made",
    "USB helper protocol is incompatible on {endpoint}; update robotou",
    "USB forwarding failed on {endpoint}: {reason}",
    "Operation failed",
    "Device is unavailable",
    "Authentication failed",
    "USB device {device} was restored to its original drivers",
    "USB recovery is required for {device}; inspect with {command}",
    "USB recovery is required for {device}; ask an administrator to run robotou recovery",
    "USB cleanup is still running; do not attach this device again yet",
];

fn format_once(source: &str, args: &[(&str, &str)]) -> String {
    let template = tr(source);
    let mut output = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        output.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            output.push_str(&rest[open..]);
            return output;
        };
        let name = &after_open[..close];
        if let Some((_, value)) = args.iter().find(|(candidate, _)| *candidate == name) {
            output.push_str(value);
        } else {
            output.push_str(&rest[open..open + close + 2]);
        }
        rest = &after_open[close + 1..];
    }
    output.push_str(rest);
    output
}

fn localized_reason(reason: FailureReason) -> &'static str {
    tr(match reason {
        FailureReason::OperationFailed => "Operation failed",
        FailureReason::DeviceUnavailable => "Device is unavailable",
        FailureReason::AuthenticationFailed => "Authentication failed",
    })
}

fn recovery_command_for(executable: &std::path::Path, journal: &JournalId) -> Option<String> {
    if !executable.is_absolute() {
        return None;
    }
    let executable = executable.to_str()?;
    if executable.chars().any(char::is_control) {
        return None;
    }
    let quoted = format!("'{}'", executable.replace('\'', "'\\''"));
    Some(format!(
        "sudo -- {quoted} __usb-helper recover --lease {}",
        journal.as_str()
    ))
}

fn recovery_command(journal: &JournalId) -> Option<String> {
    recovery_command_for(&std::env::current_exe().ok()?, journal)
}

pub(crate) fn format_usb_failure(detail: &UsbFailureDetail) -> String {
    match detail {
        UsbFailureDetail::Unsupported => tr("USB forwarding is available only from Linux to Linux").to_owned(),
        UsbFailureDetail::PidfdUnsupported { endpoint } => format_once("USB forwarding on {endpoint} requires Linux 5.4 or newer for safe pidfd supervision", &[("endpoint", endpoint)]),
        UsbFailureDetail::MissingUsbip { endpoint } => format_once("USB forwarding needs usbip on {endpoint}; install the matching linux-tools/usbip package", &[("endpoint", endpoint)]),
        UsbFailureDetail::MissingSudo { endpoint } => format_once("USB forwarding needs sudo on {endpoint}", &[("endpoint", endpoint)]),
        UsbFailureDetail::CannotLoadModule { module, endpoint } => format_once("Cannot load {module} on {endpoint}; install kernel USB/IP support and check sudo permissions", &[("module", module), ("endpoint", endpoint)]),
        UsbFailureDetail::MissingDriver { endpoint } => format_once("USB/IP driver support is missing on {endpoint}", &[("endpoint", endpoint)]),
        UsbFailureDetail::SudoPrompt { endpoint } => format_once("USB sudo password: {endpoint}", &[("endpoint", endpoint)]),
        UsbFailureDetail::SudoMemoryNotice => tr("Kept in memory only; never saved with SSH credentials").to_owned(),
        UsbFailureDetail::WrongPassword { endpoint } => format_once("Sudo on {endpoint} refused that password; type it again", &[("endpoint", endpoint)]),
        UsbFailureDetail::UnsupportedSudoAuth { endpoint } => format_once("Sudo on {endpoint} requires a terminal or an unsupported authentication method", &[("endpoint", endpoint)]),
        UsbFailureDetail::SudoPolicy { endpoint } => format_once("Sudo policy on {endpoint} does not allow the USB helper", &[("endpoint", endpoint)]),
        UsbFailureDetail::CancelledRestoring => tr("USB forwarding cancelled; restoring the device").to_owned(),
        UsbFailureDetail::DeviceBusy { device } => format_once("USB device {device} is busy; close its applications and try again", &[("device", device)]),
        UsbFailureDetail::DeviceSafetyBlocked { device } => format_once("USB device {device} is unavailable: storage, input or network safety protection", &[("device", device)]),
        UsbFailureDetail::DeviceSafetyUnknown { device } => format_once("Cannot verify that USB device {device} is safe to forward", &[("device", device)]),
        UsbFailureDetail::ForeignExporter => tr("Another USB exporter is active; stop it yourself before using robotou USB forwarding").to_owned(),
        UsbFailureDetail::ForeignOwner { device } => format_once("USB device {device} belongs to another owner; it was not changed", &[("device", device)]),
        UsbFailureDetail::InstanceBusy => tr("Another robotou instance owns USB export on this machine").to_owned(),
        UsbFailureDetail::DeviceUnplugged { device } => format_once("USB device {device} was unplugged; checking export cleanup", &[("device", device)]),
        UsbFailureDetail::DeviceChanged { device } => format_once("USB device {device} changed; its old driver settings will not be applied", &[("device", device)]),
        UsbFailureDetail::InvalidJournalNoChanges => tr("Cannot verify the USB recovery journal; no driver changes were made").to_owned(),
        UsbFailureDetail::IncompatibleProtocol { endpoint } => format_once("USB helper protocol is incompatible on {endpoint}; update robotou", &[("endpoint", endpoint)]),
        UsbFailureDetail::OperationFailed { endpoint, reason } => format_once("USB forwarding failed on {endpoint}: {reason}", &[("endpoint", endpoint), ("reason", localized_reason(*reason))]),
        UsbFailureDetail::Restored { device } => format_once("USB device {device} was restored to its original drivers", &[("device", device)]),
        UsbFailureDetail::RecoveryRequired { device, journal } => {
            if let Some(command) = recovery_command(journal) {
                format_once("USB recovery is required for {device}; inspect with {command}", &[("device", device), ("command", &command)])
            } else {
                format_once("USB recovery is required for {device}; ask an administrator to run robotou recovery", &[("device", device)])
            }
        }
        UsbFailureDetail::CleanupRunning => tr("USB cleanup is still running; do not attach this device again yet").to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::i18n::{catalog, with_lang, Lang};
    use robotou_usb::{SafeLabel, SudoSecret, MAX_FAILURE_LABEL_BYTES};
    use std::collections::BTreeSet;

    fn label(value: &str) -> SafeLabel {
        SafeLabel::new(value)
    }
    fn every_detail() -> Vec<UsbFailureDetail> {
        let endpoint = label("local {reason}");
        let device = label("camera\n{command}");
        vec![
            UsbFailureDetail::Unsupported,
            UsbFailureDetail::PidfdUnsupported {
                endpoint: endpoint.clone(),
            },
            UsbFailureDetail::MissingUsbip {
                endpoint: endpoint.clone(),
            },
            UsbFailureDetail::MissingSudo {
                endpoint: endpoint.clone(),
            },
            UsbFailureDetail::CannotLoadModule {
                module: label("usbip-host"),
                endpoint: endpoint.clone(),
            },
            UsbFailureDetail::MissingDriver {
                endpoint: endpoint.clone(),
            },
            UsbFailureDetail::SudoPrompt {
                endpoint: endpoint.clone(),
            },
            UsbFailureDetail::SudoMemoryNotice,
            UsbFailureDetail::WrongPassword {
                endpoint: endpoint.clone(),
            },
            UsbFailureDetail::UnsupportedSudoAuth {
                endpoint: endpoint.clone(),
            },
            UsbFailureDetail::SudoPolicy {
                endpoint: endpoint.clone(),
            },
            UsbFailureDetail::CancelledRestoring,
            UsbFailureDetail::DeviceBusy {
                device: device.clone(),
            },
            UsbFailureDetail::DeviceSafetyBlocked {
                device: device.clone(),
            },
            UsbFailureDetail::DeviceSafetyUnknown {
                device: device.clone(),
            },
            UsbFailureDetail::ForeignExporter,
            UsbFailureDetail::ForeignOwner {
                device: device.clone(),
            },
            UsbFailureDetail::InstanceBusy,
            UsbFailureDetail::DeviceUnplugged {
                device: device.clone(),
            },
            UsbFailureDetail::DeviceChanged {
                device: device.clone(),
            },
            UsbFailureDetail::InvalidJournalNoChanges,
            UsbFailureDetail::IncompatibleProtocol {
                endpoint: endpoint.clone(),
            },
            UsbFailureDetail::OperationFailed {
                endpoint: endpoint.clone(),
                reason: FailureReason::OperationFailed,
            },
            UsbFailureDetail::Restored {
                device: device.clone(),
            },
            UsbFailureDetail::RecoveryRequired {
                device,
                journal: JournalId::parse("0123456789abcdef0123456789abcdef").unwrap(),
            },
            UsbFailureDetail::CleanupRunning,
        ]
    }

    #[test]
    fn every_code_formats_and_catalog_placeholders_match() {
        fn placeholders(text: &str) -> BTreeSet<&str> {
            text.split('{')
                .skip(1)
                .filter_map(|rest| rest.split('}').next())
                .collect()
        }
        for language in Lang::ALL {
            with_lang(language, || {
                for detail in every_detail() {
                    assert!(!format_usb_failure(&detail).is_empty());
                }
            });
        }
        for language in [Lang::ZhCn, Lang::Ja] {
            for key in USB_MESSAGE_KEYS {
                let translated = catalog(language)
                    .get(key)
                    .unwrap_or_else(|| panic!("{} missing {key:?}", language.code()));
                assert_eq!(placeholders(key), placeholders(translated));
            }
        }
    }

    #[test]
    fn values_are_sanitized_bounded_and_substituted_once() {
        let hostile = SafeLabel::new("host\n{reason}");
        assert_eq!(hostile.as_str(), "host�{reason}");
        let rendered = format_usb_failure(&UsbFailureDetail::OperationFailed {
            endpoint: hostile,
            reason: FailureReason::AuthenticationFailed,
        });
        assert!(rendered.contains("host�{reason}"), "{rendered}");
        assert!(rendered.contains(localized_reason(FailureReason::AuthenticationFailed)));
        assert!(SafeLabel::new(&"x".repeat(1000)).as_str().len() <= MAX_FAILURE_LABEL_BYTES);
        let raw = serde_json::json!({"code":"operation_failed","endpoint":"safe","reason":"raw PAM diagnostic"});
        assert!(serde_json::from_value::<UsbFailureDetail>(raw).is_err());
    }

    #[test]
    fn recovery_uses_validated_journal_and_secret_never_appears() {
        let sentinel = "SENTINEL-USB-SUDO-SECRET";
        let secret = SudoSecret::new(sentinel.as_bytes().to_vec()).unwrap();
        assert!(!format!("{secret:?}").contains(sentinel));
        for detail in every_detail() {
            assert!(!format_usb_failure(&detail).contains(sentinel));
            assert!(!format!("{detail:?}").contains(sentinel));
        }
        let journal = JournalId::parse("0123456789abcdef0123456789abcdef").unwrap();
        #[cfg(unix)]
        {
            assert_eq!(
                recovery_command_for(std::path::Path::new("/opt/Robot Ou/robotou"), &journal).unwrap(),
                "sudo -- '/opt/Robot Ou/robotou' __usb-helper recover --lease 0123456789abcdef0123456789abcdef"
            );
            assert_eq!(
                recovery_command_for(std::path::Path::new("/opt/robot'ou"), &journal).unwrap(),
                "sudo -- '/opt/robot'\\''ou' __usb-helper recover --lease 0123456789abcdef0123456789abcdef"
            );
            assert!(
                recovery_command_for(std::path::Path::new("/opt/robot\nou"), &journal).is_none()
            );

            use std::os::unix::ffi::OsStringExt as _;
            let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(
                b"/opt/robot\xffou".to_vec(),
            ));
            assert!(recovery_command_for(&path, &journal).is_none());
        }
        #[cfg(windows)]
        {
            assert!(recovery_command_for(
                std::path::Path::new(r"C:\\Program Files\\Robot Ou\\robotou.exe"),
                &journal
            )
            .is_some());
            assert!(recovery_command_for(
                std::path::Path::new(r"\\server\share\robotou.exe"),
                &journal
            )
            .is_some());
        }
    }
}

//! Restricted localization dictionary for the FileWeb trusted shell.

use std::collections::BTreeMap;

use robotou_core::i18n::{catalog, Lang};

/// English source keys that may be exposed to the trusted preview shell.
pub(crate) const KEYS: &[&str] = &[
    "robotou Preview",
    "Source code",
    "Split view",
    "Live preview",
    "Save",
    "Refresh preview",
    "Unsaved changes",
    "Browser draft",
    "Saved on this machine",
    "Saved here; sending to host",
    "Saved on host",
    "Kept here; destination changed",
    "Kept here; host is offline",
    "Kept here; host save failed",
    "The saved local copy is retained; use remote push to retry.",
    "Reconnect and check status",
    "Session expired. Reopen from robotou; copy any unreceived draft first.",
    "Content scripts can run and access the internet; they cannot control robotou.",
    "Loading preview…",
    "Opening…",
    "Preview session expired",
    "Save failed",
    "Save outcome unknown",
    "Saving…",
    "Cancel",
    "Skip",
    "Resource details",
    "Details",
    "Close",
    "Review editor conflict",
    "Editor version conflict",
    "The editor changed while you were editing",
    "Your browser draft is kept. You can leave this decision open and return to it later.",
    "Editor version",
    "Reload replaces the editor text shown in this browser. Copy the preserved draft first if you may need it.",
    "Reload and replace draft",
    "Reapply browser draft",
    "Keep draft for now",
    "The current editor version could not be loaded. Your browser draft is still kept.",
    "Unreceived browser draft",
    "Leave without sending this draft?",
    "Closing now may lose changes that robotou has not received. Keep editing to preserve the draft in this page.",
    "Leave and discard unreceived draft",
    "Keep editing",
    "Preview session closed.",
    "Overwrite this version",
    "Copy preserved draft",
    "Skip to document",
    "Document preview",
    "Document identity",
    "Loading",
    "This machine",
    "Workspace",
    "Document controls",
    "Trusted text editor. Preview updates do not save the file.",
    "Document source",
    "The preview runs in a separate, untrusted origin.",
    "Isolated document preview",
    "Document status",
    "Unnamed document",
    "Preview",
    "Native PDF viewer",
    "Browser viewer controls remain available in the PDF-only origin.",
    "Media preview",
    "Read-only browser media controls; playback never starts automatically.",
    "Image preview",
    "Read-only image preview. No image editing tools are provided.",
    "Applied to editor; not saved.",
    "Draft not yet received by robotou. Preview is not up to date.",
    "Try Apply or Save again.",
    "Save outcome unknown. Check status before retrying.",
    "Conflict action outcome unknown. Check status before retrying.",
    "The local save is confirmed; host confirmation is still pending.",
    "This document version is confirmed on the host.",
    "Use remote overwrite or remote revert in robotou to resolve the host conflict.",
    "The saved local copy is retained for recovery.",
    "Do not repeat this save until its operation status is checked.",
    "The editor changed. Your browser draft is preserved for review.",
    "Preview refresh failed. Your source and original file are kept.",
    "Refreshing preview…",
    "Refreshing preview; content scripts will run again.",
    "Allowed local assets",
    "Blocked local assets",
    "Preview generation",
    "Host workspace",
    "Preview is not available for this file.",
    "Single-document save",
    "The destination changed",
    "Your draft is kept. Overwrite applies only to the displayed document version.",
    "Document",
    "Current destination",
    "Transfer apply-to-all choices never authorize this overwrite.",
    "Preview session unavailable",
    "Reopen this document from robotou. Copy any unreceived draft first.",
    "Preserved browser draft",
];

pub(crate) fn dictionary(language: Lang) -> BTreeMap<&'static str, String> {
    let translations = catalog(language);
    KEYS.iter()
        .copied()
        .map(|key| {
            (
                key,
                translations.get(key).copied().unwrap_or(key).to_string(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_is_restricted_and_complete() {
        for language in [Lang::En, Lang::ZhCn, Lang::Ja] {
            let dictionary = dictionary(language);
            assert_eq!(dictionary.len(), KEYS.len());
            assert!(KEYS.iter().all(|key| dictionary.contains_key(key)));
        }
    }

    #[test]
    fn every_dynamic_literal_i18n_key_is_exposed() {
        let script = include_str!("ui.js");
        for quote in ["t('", "t(\""] {
            let mut offset = 0;
            while let Some(relative) = script[offset..].find(quote) {
                let start = offset + relative;
                offset = start + quote.len();
                if start > 0 && script.as_bytes()[start - 1].is_ascii_alphanumeric() {
                    continue;
                }
                let delimiter = quote.as_bytes()[2] as char;
                let key = script[offset..]
                    .split(delimiter)
                    .next()
                    .expect("quoted i18n key");
                assert!(KEYS.contains(&key), "missing dynamic dictionary key: {key}");
            }
        }
    }

    #[test]
    fn every_trusted_shell_i18n_key_is_exposed() {
        let shell = include_str!("app.html");
        for marker in [
            "data-i18n=\"",
            "data-i18n-aria-label=\"",
            "data-i18n-title=\"",
        ] {
            for attribute in shell.split(marker).skip(1) {
                let key = attribute.split('"').next().expect("quoted i18n key");
                assert!(
                    KEYS.contains(&key),
                    "missing trusted-shell dictionary key: {key}"
                );
            }
        }
    }

    #[test]
    fn dangerous_file_web_decisions_have_safe_custom_defaults() {
        let script = include_str!("ui.js");
        let shell = include_str!("app.html");
        assert!(!script.contains("window.confirm("));
        assert!(script.contains("this.elements.epochDefer.focus()"));
        assert!(script.contains("this.elements.closeCancel.focus()"));
        let epoch_keys = script
            .split_once("    trapEpochDialogFocus(event) {")
            .unwrap()
            .1
            .split_once("    trapCloseDialogFocus")
            .unwrap()
            .0;
        assert!(epoch_keys.contains("event.key === 'Escape'"));
        assert!(epoch_keys.contains("this.deferEpochConflict()"));
        assert!(script.contains("this.deferredConflictId = conflict.id"));
        assert!(shell.contains("id=\"epoch-defer-button\" type=\"button\" autofocus"));
        assert!(shell.contains("id=\"close-confirm-cancel-button\" type=\"button\" autofocus"));
        assert!(shell.contains("id=\"epoch-conflict-draft\""));
        assert!(shell.contains("id=\"epoch-review-button\""));
    }
}

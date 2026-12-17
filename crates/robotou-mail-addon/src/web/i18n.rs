//! Restricted localization dictionary embedded into the self-contained Web Mail page.

use std::collections::BTreeMap;

use robotou_core::i18n::{catalog, Lang};

/// English source keys the Web Mail chrome is allowed to receive at startup.
#[doc(hidden)]
pub const KEYS: &[&str] = &[
    "robotou Mail",
    "Notifications",
    "Close",
    "Close notification: {message}",
    "Go to mailbox check",
    "Check mailbox (read-only)",
    "Back to messages",
    "Recent messages: {count} of {total}",
    "Return to editing",
    "Cancel",
    "Search the current folder...",
    "Search mail...",
    "Search scope",
    "Current folder",
    "All folders",
    "Ask Mail Agent to search, summarize, draft, or organize mail...",
    "Toggle theme",
    "Lock Mail and OTP",
    "Refresh folder",
    "Drag or use arrow keys to resize",
    "Resize reader and Mail Agent",
    "Search the current folder",
    "Mail Agent request",
    "Use current folder",
    "Target: not set",
    "Target: {account} / {folders}",
    "Change Agent target",
    "Could not change Agent target: {detail}",
    "Skip links",
    "Reader and Agent layout",
    "Layout",
    "Folder actions",
    "Compact Mail regions",
    "Message filters",
    "Message content",
    "loading...",
    "Message body",
    "Attachments",
    "Remove attachment {name}",
    "Connecting to local mail service...",
    "Agent stream: connecting",
    "Reopen Mail from robotou. This old session cannot be resumed.",
    "Expanding an account does not change the active folder. Choose a folder to switch.",
    "All loaded",
    "Auto 60s",
    "Mail Session Invalid",
    "Mail Vault Locked",
    "Session invalid. Reopen Mail from robotou.",
    "Locked. Reopen Mail from robotou.",
    "Mail Hidden",
    "Connection interrupted. Shared lock status is not confirmed. Read-only recovery is bounded; reopen Mail from robotou if it does not recover.",
    "Connection interrupted. Checking session status...",
    "Cannot reach the local mail service. Reopen Mail from robotou or retry manually.",
    "Local service connected. Account status available.",
    "Cannot reach the local mail service.",
    "Ignored a response from an old session.",
    "Account or backend request failed. The vault session is still being checked.",
    "Mail vault is locked.",
    "Mail session is invalid.",
    "The request was rejected before dispatch.",
    "The request outcome is unknown. Check the mailbox before trying again.",
    "The local mail service returned an invalid acknowledgement. Check the mailbox before trying again.",
    "Mail request failed.",
    "Another change is still awaiting a result.",
    "{action} result is unknown. Check before trying again.",
    "{action} result unknown. Check before trying again.",
    "The session is locked or hidden. An in-flight {action} may have completed; check before repeating it after reopening.",
    "Date unknown",
    "Activity was not accepted for this session.",
    "Failed to load folders: {detail}",
    "Discard unsaved draft changes and leave this composer?",
    "Loading folders...",
    "No folders",
    "Switch folder failed: {detail}",
    "No mail accounts are configured. Manage accounts in robotou.",
    "The mailbox identity changed. The previous selection was cleared.",
    " (+{count} more)",
    "New mail from {sender}: {subject}{extra}",
    "Failed to load messages: {detail}",
    "Loading messages...",
    "Message list could not be loaded.",
    "No message preview available",
    "Message has no preview text.",
    "Message preview could not be loaded.",
    "Messages",
    "{account} · {count} messages · newest first",
    "{account} · showing newest {count} of more",
    "{account} · showing {count} recent matches; more may exist",
    "Choose an account and folder",
    "No messages match the current filters.",
    "This folder has no messages.",
    "Mark this message for bulk actions",
    "Open message: {subject}",
    "(no subject)",
    "(unknown sender)",
    "Preview from the latest message",
    "{count} messages",
    "Has attachments",
    "Failed to read message: {detail}",
    "Select a message to read, or choose Compose.",
    "Reply",
    "Reply All",
    "Forward",
    "Forward message",
    "Edit Draft",
    "Mark Unread",
    "Star",
    "Move",
    "Delete",
    "Conversation ({count} messages)",
    "Account",
    "Folder",
    "From",
    "To",
    "Cc",
    "Bcc",
    "Date",
    "Failed to load existing attachment \"{name}\": {detail}",
    "Failed to read attachment \"{name}\": {detail}",
    "Preparing attachments...",
    "Retry failed attachments",
    "Attachment loading interrupted. Check attachments before continuing.",
    "Remove failed attachments",
    "From account",
    "The account is fixed while editing this saved draft.",
    "Optional Cc",
    "Optional Bcc",
    "Subject",
    "Write your message...",
    "Send",
    "Sending...",
    "Save Draft",
    "Discard",
    "Discard unsaved draft changes?",
    "Ignored a file read from an old session.",
    "Unsaved changes",
    "Draft save result unknown. Check the mailbox Drafts folder before saving again.",
    "Saving draft...",
    "Draft save",
    "Draft auto-saved",
    "Draft saved",
    "Save failed: {detail}",
    "Email sent",
    "Email sent, but whether a copy was kept in Sent is unknown.",
    "Send failed: {detail}",
    "Update flags failed: {detail}",
    "Move {count} message(s) to folder:",
    "Messages moved.",
    "Move failed: {detail}",
    "Permanently delete {count} message(s) from \"{folder}\"? This cannot be undone.",
    "Messages deleted.",
    "Delete failed: {detail}",
    "unavailable",
    "Offline",
    "Mail Agent is unavailable. Details: {detail}",
    "Configure [agent] in robotou config.toml to enable Mail Agent.",
    "Thinking...",
    "Streaming...",
    "Running {tool}...",
    "Awaiting confirmation",
    "Error",
    "Idle",
    "Ask Mail Agent anything about your inbox. Mutating actions always show a confirmation card first.",
    "Tool completed",
    "Tool failed",
    "Tool running",
    " · Details: {detail}",
    "Account: {value}",
    "Folder: {value}",
    "To: {value}",
    "Cc: {value}",
    "Bcc: {value}",
    "Subject: {value}",
    "Body preview:",
    "(empty)",
    "Warning: sending an email cannot be undone.",
    "Send email to {value}",
    "Update draft in {folder}",
    "Save draft to {folder}",
    "Messages: {count}",
    "Mode: permanent delete",
    "Mode: move to Trash",
    "Permanently delete {count} message(s)",
    "Move {count} message(s) to Trash",
    "From: {value}",
    "Move {count} message(s)",
    "Mark as read",
    "Mark as unread",
    "Add star",
    "Remove star",
    "Update message flags",
    "Create folder \"{folder}\"",
    "Rename folder",
    "Delete folder \"{folder}\"",
    "Empty folder \"{folder}\"",
    "HIGH RISK",
    "MEDIUM RISK",
    "Approve",
    "Reject",
    "Approved",
    "Rejected",
    "Action completed. Details: {detail}",
    "Action failed. Details: {detail}",
    "Mailbox change is pending.",
    "Mailbox change completed.",
    "Mailbox change was rejected before dispatch.",
    "Mailbox change outcome is unknown. Check the mailbox before trying again.",
    "Agent request stopped. Any already-started mailbox change may still have an unknown outcome.",
    "Agent request",
    "Agent notice: {detail}",
    "Agent rejection",
    "Stop Agent request",
    "Clear Agent conversation",
    "Change",
    "Switch account",
    "Agent error: {detail}",
    "Agent approval",
    "Approve failed: {detail}",
    "Reject failed: {detail}",
    "Agent stream: stopped; retry manually",
    "Agent stream: reconnecting",
    "Agent stream: connected",
    "Manage mail accounts from robotou settings.",
    "This window is hidden. Shared lock is not confirmed; an in-flight change has unknown outcome.",
    "This window is hidden. Confirming the shared lock...",
    "This window is hidden. Shared lock is not yet confirmed.",
    "This window is hidden. Shared lock was not confirmed.",
    "This window is hidden. The local service did not confirm the shared lock; lock from robotou.",
    "This window is hidden. The local service could not confirm the shared lock; lock from robotou.",
    "Session activity confirmed by an explicit user action.",
    "Mailbox check acknowledged. Changes may be submitted again.",
    "After checking Drafts, create a new unbound draft from these preserved edits? This can duplicate a draft that already exists.",
    "Preserved edits are now a new unsaved draft. Check Drafts before saving to avoid a duplicate.",
    "Mailbox check acknowledged. No automatic retry was made.",
    "New folder name:",
    "Create folder",
    "Rename \"{folder}\" to:",
    "Delete folder \"{folder}\"?",
    "Delete folder \"{folder}\" with {count} message(s)?",
    "Create inside \"{folder}\"?",
    "This server does not support nested folders here.",
    "Special-use folders cannot be removed or renamed.",
    "Delete folder",
    "Permanently delete EVERY message in \"{folder}\"?",
    "Empty folder",
    "Folder emptied.",
    "Stop the current Agent request before clearing the conversation.",
    "Clear the Mail Agent conversation? This does not undo completed actions.",
    "Loaded draft prepared by Mail Agent",
    "Startup error: {detail}",
    "Accounts",
    "Compose",
    "Reader larger",
    "Equal split",
    "Agent larger",
    "Theme",
    "Lock",
    "Continue session",
    "Retry connection",
    "Retry Agent stream",
    "Reopen Mail from robotou",
    "How to reopen Mail",
    "Return to the robotou terminal and open Mail again to create a new authenticated window. This old browser page cannot reopen itself.",
    "Activity inside the isolated HTML message cannot be observed. Click here periodically while reading it.",
    "Only acknowledged mailbox changes can be retried safely after reopening. Check the mailbox before repeating an unknown change.",
    "Confirmed drafts remain in Drafts after reopening. Unconfirmed edits may be lost.",
    "Confirmed drafts remain in Drafts after reopening. Unconfirmed edits may be lost. Any unresolved mailbox change may already have happened; check the mailbox before deciding whether to repeat it.",
    "Mail will lock soon due to inactivity.",
    "Local inactivity estimate reached. Verifying shared lock status...",
    "Shared session is still unlocked. Activity timing was refreshed.",
    "I checked the mailbox",
    "Accounts and folders",
    "Manage in robotou",
    "+ New",
    "Rename",
    "Empty",
    "Search",
    "Unread",
    "Starred",
    "Attachment",
    "Threaded",
    "Export",
    "Select one or more messages to export.",
    "Export failed: {detail}",
    "Read",
    "Mail Agent",
    "Open Agent Draft",
    "Clear",
    "Stop",
    "Skip to accounts and folders",
    "Skip to message list",
    "Skip to message content",
    "Skip to Mail Agent",
    "Message",
    "Hide remote images",
    "Load remote images",
    "Show HTML",
    "Plain text",
    "Inbox",
    "Drafts",
    "Sent",
    "Archive",
    "Junk",
    "Trash",
];

fn script_safe_json(mut json: String) -> String {
    json = json.replace('<', "\\u003c");
    json = json.replace('>', "\\u003e");
    json = json.replace('&', "\\u0026");
    json = json.replace('\u{2028}', "\\u2028");
    json.replace('\u{2029}', "\\u2029")
}

/// Inserts only the selected UI locale and restricted chrome dictionary. Mailbox/user content is
/// never part of this bootstrap data. JSON is escaped so it cannot terminate the inline script.
pub(crate) fn localized_page(template: &str, language: Lang) -> String {
    let translations = catalog(language);
    let dictionary: BTreeMap<&str, &str> = KEYS
        .iter()
        .copied()
        .map(|key| (key, translations.get(key).copied().unwrap_or(key)))
        .collect();
    let locale = script_safe_json(serde_json::to_string(language.code()).expect("locale JSON"));
    let dictionary =
        script_safe_json(serde_json::to_string(&dictionary).expect("Web dictionary JSON"));
    template
        .replace("__ROBOTOU_HTML_LANG__", language.code())
        .replace("__ROBOTOU_LOCALE_JSON__", &locale)
        .replace("__ROBOTOU_I18N_JSON__", &dictionary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_json_escapes_html_and_script_breakout_characters() {
        let json = script_safe_json("\"</script>&\u{2028}\u{2029}\"".into());
        assert!(!json.contains('<'));
        assert!(!json.contains('>'));
        assert!(!json.contains('&'));
        assert!(!json.contains('\u{2028}'));
        assert!(!json.contains('\u{2029}'));
        assert_eq!(json, "\"\\u003c/script\\u003e\\u0026\\u2028\\u2029\"");
    }

    #[test]
    fn web_app_keeps_draft_identity_and_async_work_bound() {
        let html = include_str!("app.html");
        assert!(html.contains(
            "draftIdentity: initial.replace_uid && initial.account && initial.folder && initial.uid_validity ? Object.freeze"
        ));
        assert!(html.contains("uid_validity: msg.uidValidity"));
        assert!(html.contains(
            "accountSelect.disabled = !!c.draftIdentity || !!c.sending || state.draftSaving"
        ));
        assert!(html.contains("account: submittedAccount"));
        assert!(html.contains("await draftsFolderForAccount(submittedAccount)"));
        // Windows checkouts may give the page CRLF line endings.
        let html_lf = html.replace("\r\n", "\n");
        assert!(html_lf.contains("state.msgSeq += 1;\n    state.composeSeq += 1;"));
        assert!(html.contains("targetCompose.sending = true"));
        assert!(html.contains("await awaitStableAttachments(targetCompose)"));
    }

    #[test]
    fn web_app_loads_remote_images_initially_and_resets_each_open_message() {
        let html = include_str!("app.html");
        assert_eq!(html.matches("loadRemotePictures: true").count(), 1);
        assert_eq!(html.matches("state.loadRemotePictures = true").count(), 1);
        assert!(!html.contains("loadRemotePictures: false"));
        assert!(!html.contains("state.loadRemotePictures = false"));
    }

    #[test]
    fn web_app_exposes_recovery_focus_and_keyboard_navigation() {
        let html = include_str!("app.html");
        assert!(html.contains("$('app').inert = true"));
        assert!(html.contains("$('overlayRetryBtn').style.display"));
        assert!(html.contains("state.sseHealthyTimer = setTimeout"));
        assert!(html.contains("['ArrowDown', 'ArrowUp', 'Home', 'End']"));
        assert!(html.contains("modifier && event.key === 'Enter'"));
        assert!(html.contains("event.defaultPrevented || !composer"));
        assert!(html.contains("state.idleLockTimer = setTimeout(revalidateEstimatedLock"));
        assert!(!html.contains("setTimeout(() => enterConfirmedLock('locked')"));
        assert!(html.contains("narrowWidth.addEventListener('change', applyLowHeightMode)"));
    }

    #[test]
    fn web_app_queues_accessible_notifications_and_uses_safe_danger_dialogs() {
        let html = include_str!("app.html");
        assert!(
            html.contains("class=\"notification-stack\" id=\"notificationStack\" role=\"region\"")
        );
        assert!(html.contains("item.setAttribute('role', important ? 'alert' : 'status')"));
        assert!(html.contains("preserveNotificationFocus(stack, focused)"));
        assert!(html.contains("$('mailCheck').showModal()"));
        assert!(html.contains("check.operation === state.mutationUnknown"));
        assert!(html.contains("t('Close notification: {message}', { message: msg })"));
        assert!(html.contains("dismissNotification(id, true)"));
        assert!(html.contains("label: t('Go to mailbox check')"));
        assert!(html.contains("dismiss: false"));
        assert!(html.contains("composerRecoveryAction()"));
        assert!(html.contains("attachmentRecoveryAction()"));
        assert!(html.contains("return composerRecoveryAction('composeRetryAttachmentsBtn')"));
        assert!(html.contains(".notification-stack { grid-row: 4; justify-self: end"));
        assert!(html.contains("max-height: min(20dvh, 100px)"));
        assert!(html.contains("kind === 'success' ? 4000 : 7000"));
        assert!(html.contains("$('dialogCancelBtn').focus()"));
        assert!(!html.contains("window.prompt("));
        assert!(html.contains("event.key === 'Escape'"));
        assert!(html.contains("document.addEventListener('keydown', trapDialogKeydown, true)"));
        assert!(html.contains("state.compose !== compose || state.composeSeq !== composeSeq"));
        assert!(html.contains("const navigationEpoch = ++state.navigationEpoch"));
        assert!(html.contains("navigationEpoch !== state.navigationEpoch"));
        assert!(!html.contains("window.confirm(t('Discard unsaved draft"));
        assert!(!html.contains("window.confirm(t('Permanently delete"));
        assert!(!html.contains("window.confirm(question)"));
    }
}

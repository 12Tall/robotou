#![cfg(feature = "mail")]

use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use robotou_core::{Ctx, Pane};
use robotou_otp::{Cost, Keyring};

use robotou_otp_addon::tui::OtpPane;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

fn type_text(pane: &mut dyn Pane, text: &str) {
    for character in text.chars() {
        pane.handle_key(key(KeyCode::Char(character)), &mut Ctx::new());
    }
}

fn settled(pane: &mut dyn Pane, expected: &str) {
    let start = Instant::now();
    loop {
        pane.tick();
        if pane.status().as_deref() == Some(expected) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "pane did not settle at {expected:?}; status: {:?}",
            pane.status()
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn one_passphrase_unlocks_and_locks_both_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let (codes, accounts) = (
        dir.path().join("otp/codes.json"),
        dir.path().join("mail/vault"),
    );
    let keyring = Keyring::new();
    let mut otp = OtpPane::with(
        Some(codes.clone()),
        Cost::MIN,
        robotou_core::clipboard::Clipboard::internal_only(),
    )
    .sharing(keyring.clone(), Some(accounts.clone()));
    let mut mail = robotou_mail_addon::tui::MailPane::with(
        Some(accounts.clone()),
        Cost::MIN,
        robotou_core::clipboard::Clipboard::internal_only(),
    )
    .sharing(keyring, Some(codes));

    type_text(&mut otp, "long passphrase");
    otp.handle_key(key(KeyCode::Enter), &mut Ctx::new());
    type_text(&mut otp, "long passphrase");
    otp.handle_key(key(KeyCode::Enter), &mut Ctx::new());
    settled(&mut otp, "0 codes");
    settled(&mut mail, "0 accounts");
    assert!(accounts.exists());

    otp.lock();
    mail.tick();
    assert_eq!(mail.status().as_deref(), Some("locked"));

    type_text(&mut mail, "long passphrase");
    mail.handle_key(key(KeyCode::Enter), &mut Ctx::new());
    settled(&mut mail, "0 accounts");
    otp.tick();
    settled(&mut otp, "0 codes");
}

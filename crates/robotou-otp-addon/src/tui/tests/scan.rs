use super::*;

const URI: &str = "otpauth://totp/Studio:hello?secret=JBSWY3DPEHPK3PXP";
const EXPORT: &str = "otpauth-migration://offline?data=CgsKAwECAxICQUIwAgoLCgMEBQYSAkNEMAI=";

fn synthetic(text: &str) -> (usize, Vec<u8>) {
    let qr = qrcode::QrCode::new(text).unwrap();
    let width = (qr.width() + 8) * 5;
    let mut pixels = vec![255; width * width * 4];
    for y in 0..width {
        for x in 0..width {
            if (4..qr.width() + 4).contains(&(x / 5))
                && (4..qr.width() + 4).contains(&(y / 5))
                && qr[(x / 5 - 4, y / 5 - 4)] == qrcode::Color::Dark
            {
                let i = (y * width + x) * 4;
                pixels[i..i + 3].fill(0);
            }
        }
    }
    (width, pixels)
}

fn review(p: &mut OtpPane, uri: &str) {
    let (w, pixels) = synthetic(uri);
    assert!(p.review_screenshot(Screenshot::decode(w, w, &pixels).unwrap()));
}

#[test]
fn qr_rejects_other_links_invalid_data_and_ambiguous_selections() {
    for payload in [
        "https://example.invalid",
        "otpauth://totp/test?secret=!!",
        "JBSWY3DPEHPK3PXP",
        "otpauth://totp/Fake%1B%5B2J?secret=JBSWY3DPEHPK3PXP",
    ] {
        let (w, pixels) = synthetic(payload);
        assert!(qr::decode_pixels(w, w, 4, &pixels).is_empty());
    }
    let (w, pixels) = synthetic(URI);
    let pair: Vec<_> = pixels
        .chunks_exact(w * 4)
        .flat_map(|row| row.repeat(2))
        .collect();
    assert!(qr::decode_pixels(w * 2, w, 4, &pair).is_empty());
    assert!(qr::decode_pixels(1, 1, 3, &[0; 3]).is_empty());
}

#[test]
fn scanned_code_is_previewed_cancelled_or_confirmed_and_persisted_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = unlocked(dir.path());
    let path = dir.path().join("otp/codes.json");
    let original = std::fs::read(&path).unwrap();
    review(&mut p, URI);
    let preview = text(&p);
    assert!(preview.contains("Studio (hello)"));
    assert!(!preview.contains("JBSWY3DPEHPK3PXP"));
    enter(&mut p);
    assert!(p.wants_esc());
    p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(!text(&p).contains("Studio"));
    review(&mut p, URI);
    typed(&mut p, "y");
    assert_eq!(p.open_mut().unwrap().vault.entries.len(), 3);
    let saved = std::fs::read(&path).unwrap();
    assert_ne!(saved, original);
    assert!(!String::from_utf8_lossy(&saved).contains("Studio"));
    review(&mut p, URI);
    typed(&mut p, "y");
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    assert!(p.clipboard.get().is_none());
    let (vault, _) = Vault::open(&path, "long passphrase").unwrap();
    assert_eq!(vault.entries.len(), 3);
    assert_eq!(vault.entries[2].label(), "Studio (hello)");
}

#[test]
fn migration_requires_individual_approval_and_lock_discards_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = unlocked(dir.path());
    review(&mut p, EXPORT);
    assert!(text(&p).contains("AB"));
    typed(&mut p, "nn");
    assert!(p.wants_esc());
    enter(&mut p);
    assert!(text(&p).contains("CD"));
    typed(&mut p, "y");
    let entries = &p.open_mut().unwrap().vault.entries;
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[2].label(), "CD");
    review(&mut p, EXPORT);
    typed(&mut p, "L");
    assert!(matches!(p.state, State::Locked(_)));
    assert!(!text(&p).contains("AB"));
}

#[test]
fn revoked_scan_cannot_save_before_the_next_tick() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = unlocked(dir.path());
    let path = dir.path().join("otp/codes.json");
    let original = std::fs::read(&path).unwrap();
    review(&mut p, URI);
    p.keyring.require_otp_reauthentication();
    typed(&mut p, "y");
    assert!(matches!(p.state, State::Locked(_)));
    assert_eq!(std::fs::read(path).unwrap(), original);
}

#[test]
fn migration_repeat_cannot_approve_the_next_entry() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = unlocked(dir.path());
    review(&mut p, EXPORT);
    typed(&mut p, "y");
    assert_eq!(p.open_mut().unwrap().vault.entries.len(), 3);
    let mut held = key(KeyCode::Char('y'));
    held.kind = ratatui::crossterm::event::KeyEventKind::Repeat;
    assert_eq!(p.popup_key(held, &mut Ctx::new()), Handled::Yes);
    assert_eq!(p.open_mut().unwrap().vault.entries.len(), 3);
    assert!(p.wants_esc());
}

#[test]
fn migration_requires_a_fresh_enter_press_between_entries() {
    use ratatui::crossterm::event::KeyEventKind;
    let dir = tempfile::tempdir().unwrap();
    let mut p = unlocked(dir.path());
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        review(&mut p, EXPORT);
        enter(&mut p);
        typed(&mut p, "n");
        let mut held = key(KeyCode::Enter);
        held.kind = kind;
        assert_eq!(p.popup_key(held, &mut Ctx::new()), Handled::Yes);
        assert!(
            matches!(
                p.open_mut().unwrap().prompt,
                Some(Prompt::Scan(Scan::Next(_)))
            ),
            "{kind:?} advanced to the next account"
        );
        enter(&mut p);
        assert!(text(&p).contains("CD"));
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
    }
}

#[test]
fn consecutive_presses_cannot_approve_an_unseen_migration_entry() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = unlocked(dir.path());
    review(&mut p, EXPORT);
    typed(&mut p, "yyy");
    assert_eq!(p.open_mut().unwrap().vault.entries.len(), 3);
    assert!(p.wants_esc());
    enter(&mut p);
    assert!(text(&p).contains("CD"));
    typed(&mut p, "y");
    assert_eq!(p.open_mut().unwrap().vault.entries.len(), 4);
}

#[test]
fn new_unlocked_generation_cancels_review_and_invalidates_the_screen() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = unlocked(dir.path());
    review(&mut p, URI);
    assert!(render_screen(&mut p, 100, 24).contains("Studio"));
    assert!(!p.tick());
    let unlocked = p.keyring.get().0.unwrap();
    p.keyring.unlock(unlocked);
    assert!(p.tick(), "stale QR preview not invalidated");
    assert!(!p.wants_esc());
    assert!(!render_screen(&mut p, 100, 24).contains("Studio"));
    assert_eq!(p.open_mut().unwrap().vault.entries.len(), 2);
}

#[test]
fn changed_vault_refuses_the_scan_without_a_phantom_entry() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = unlocked(dir.path());
    let path = dir.path().join("otp/codes.json");
    review(&mut p, URI);
    let (mut other, _) = Vault::open(&path, "long passphrase").unwrap();
    other.entries.pop();
    other.save().unwrap();
    let changed = std::fs::read(&path).unwrap();
    typed(&mut p, "y");
    assert_eq!(std::fs::read(path).unwrap(), changed);
    assert_eq!(p.open_mut().unwrap().vault.entries.len(), 2);
    assert!(!text(&p).contains("Studio"));
}

#[test]
fn screenshot_review_expires_and_never_replaces_an_open_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = unlocked(dir.path());
    let (w, pixels) = synthetic(URI);
    let shot = || Screenshot::decode(w, w, &pixels).unwrap();
    assert!(Screenshot::decode(w, w, &pixels[..4]).is_none());
    assert!(p.review_screenshot(shot()));
    assert!(!p.review_screenshot(shot()));
    p.lock_on_purpose();
    assert!(p.review_screenshot(shot()));
    p.pending_image.as_mut().unwrap().0 -= std::time::Duration::from_secs(61);
    assert!(p.poll_screenshot());
    assert!(p.pending_image.is_none());
}

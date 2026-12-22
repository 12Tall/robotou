use super::*;
use crate::{
    net::{Security, Server},
    testing::{fake_smtp_server_with_data_ack, FakeSmtpServer},
    Auth, MailError, Worker,
};
use robotou_otp::{Cost, Keyring, SealKey, Unlocked};

struct Fixture {
    dir: tempfile::TempDir,
    ring: Arc<Keyring>,
    account: Account,
    smtp: FakeSmtpServer,
}
impl Fixture {
    fn new(ack: bool) -> Self {
        let smtp = fake_smtp_server_with_data_ack("PLAIN", true, ack);
        let ring = Keyring::new();
        ring.unlock(Unlocked {
            key: SealKey::new("fixture", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("fixture".into()),
        });
        let account = Account {
            address: "me@example.test".into(),
            login: "me@example.test".into(),
            display_name: "Me".into(),
            imap: Server::new("127.0.0.1", 9, Security::Plain),
            smtp: smtp.server(),
            auth: Auth::Password {
                password: Zeroizing::new("fixture".into()),
            },
        };
        Self {
            dir: tempfile::tempdir().unwrap(),
            ring,
            account,
            smtp,
        }
    }
    fn worker(&self) -> Worker {
        Worker::shared(
            self.account.clone(),
            &self.dir.path().join("vault"),
            &self.ring,
            self.ring.generation(),
            false,
        )
    }
}
fn draft() -> Draft {
    Draft {
        to: "Amy <amy@example.test>".into(),
        bcc: "private@example.test".into(),
        subject: "Private subject".into(),
        body: "Private body".into(),
        ..Default::default()
    }
}
#[test]
fn templates_are_scoped_revision_checked_and_literal() {
    let mut f = Fixture::new(true);
    let a = f.worker().local().unwrap();
    let rev = a
        .save_template(
            None,
            "Greeting",
            "For {{name}}",
            "{{date}} {{file}} {{name}}",
        )
        .unwrap();
    let t = a
        .preview_template(&rev, "{{date}} <first@example.test>")
        .unwrap();
    assert_eq!(t.subject, "For {{date}}");
    assert!(t.body.ends_with(" {{file}} {{date}}"));
    assert_eq!(
        a.preview_template(&rev, "").unwrap().subject,
        "For {{name}}"
    );
    let next = a
        .save_template(Some(&rev), "Greeting", "new", "body")
        .unwrap();
    assert!(a.remove_template(&rev).is_none());
    assert!(a.save_template(Some(&rev), "old", "old", "old").is_none());
    assert_eq!(next.version, 2);
    assert!(
        !std::fs::read_to_string(f.dir.path().join("vault.templates"))
            .unwrap()
            .contains("Greeting")
    );
    f.account.login = "other".into();
    assert!(f.worker().local().unwrap().templates().unwrap().is_empty());
    assert_eq!(a.undo_seconds(), Some(10));
    assert!(a.set_undo_seconds(31).is_none());
    assert_eq!(a.set_undo_seconds(30), Some(()));
    f.ring.lock();
    assert!(a.templates().is_none());
}

#[test]
fn frozen_envelope_is_immutable_and_dispatch_marker_survives_a_crash() {
    let f = Fixture::new(true);
    let local = f.worker().local().unwrap();
    let path = f.dir.path().join("file.txt");
    std::fs::write(&path, b"old bytes").unwrap();
    let mut d = draft();
    d.attachments.push(path.clone());
    let job = local
        .prepare(&f.account, &d, Some("Sent".into()), None)
        .unwrap();
    let id = job.id().to_owned();
    let deadline = job.0.deadline;
    assert_eq!(job.at(deadline - Duration::from_secs(10)).seconds, 10);
    assert!(job
        .admit(&f.account, deadline - Duration::from_nanos(1))
        .is_none());
    let saved = std::fs::read_to_string(f.dir.path().join("vault.outbox")).unwrap();
    for secret in [
        "Private subject",
        "private@example.test",
        "file.txt",
        "Message-ID:",
    ] {
        assert!(!saved.contains(secret));
    }
    std::fs::write(path, b"changed").unwrap();
    let envelope = job.admit(&f.account, deadline).unwrap();
    let mime = String::from_utf8_lossy(&envelope.raw);
    assert!(mime.contains("Date:") && mime.to_lowercase().contains("message-id:"));
    assert!(mime.contains(&STANDARD.encode(b"old bytes")) || mime.contains("old bytes"));
    assert!(!mime.contains("private@example.test") && !mime.contains("Bcc:"));
    assert!(envelope
        .recipients
        .contains(&"private@example.test".to_string()));
    assert!(local.undo(&id).is_none());
    assert!(job.admit(&f.account, deadline).is_none());
    drop(job);
    let reopened = f.worker().local().unwrap();
    assert_eq!(reopened.send_status(&id).unwrap().phase, Unknown);
    assert!(reopened.outbox_edit(&id).is_none());
    assert!(f.smtp.log().lock().unwrap().is_empty());
}

#[test]
fn deadline_cancel_and_dispatch_have_exactly_one_winner() {
    let f = Fixture::new(true);
    let l = f.worker().local().unwrap();
    for _ in 0..5 {
        let job = l.prepare(&f.account, &draft(), None, None).unwrap();
        let barrier = std::sync::Barrier::new(2);
        let (sent, undone) = std::thread::scope(|s| {
            let go = s.spawn(|| {
                barrier.wait();
                job.admit(&f.account, job.0.deadline).is_some()
            });
            barrier.wait();
            let undone = l.undo(job.id()).is_some();
            (go.join().unwrap(), undone)
        });
        assert_ne!(sent, undone);
        assert_eq!(l.outbox_edit(job.id()).is_some(), undone);
    }
}

#[test]
fn cancel_before_deadline_and_failed_persistence_never_contact_smtp() {
    let f = Fixture::new(true);
    let worker = f.worker();
    let l = worker.local().unwrap();
    let job = worker.submit(&draft(), None, None, None).unwrap();
    std::thread::sleep(Duration::from_millis(70));
    assert!(f.smtp.log().lock().unwrap().is_empty());
    l.undo(job.id()).unwrap();
    assert!(matches!(
        worker.recv_timeout(Duration::from_secs(1)),
        Ok(Reply::Failed { .. })
    ));
    assert_eq!(l.outbox_edit(job.id()).unwrap().body, "Private body");
    assert!(l.undo(job.id()).is_none());
    let interrupted = l.prepare(&f.account, &draft(), None, None).unwrap();
    let id = interrupted.id().to_owned();
    drop(interrupted);
    assert_eq!(l.send_status(&id).unwrap().phase, NeedsReview);
    l.undo(&id).unwrap();
    assert!(l.outbox_edit(&id).is_some());
    l.fail_next_write_for_test();
    assert!(worker.submit(&draft(), None, Some(0), None).is_none());
    assert_eq!(l.outbox().unwrap().len(), 2);
    let lock = std::fs::File::options()
        .read(true)
        .write(true)
        .open(f.dir.path().join("vault.outbox.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    assert!(worker.submit(&draft(), None, Some(0), None).is_none());
    assert!(f.smtp.log().lock().unwrap().is_empty());
}

#[test]
fn lost_data_ack_and_sent_copy_failure_are_distinct_and_never_retried() {
    for ack in [true, false] {
        let f = Fixture::new(ack);
        let w = f.worker();
        let job = w
            .submit(&draft(), Some("Sent".into()), Some(0), None)
            .unwrap();
        let reply = w.recv_timeout(Duration::from_secs(5)).unwrap();
        let l = w.local().unwrap();
        let status = l.send_status(job.id()).unwrap();
        if ack {
            assert!(matches!(reply, Reply::Sent { not_kept: Some(_) }));
            assert_eq!(status.phase, Succeeded);
            assert_eq!(status.copy, Some(CopyStatus::Failed));
        } else {
            assert!(matches!(
                reply,
                Reply::Failed {
                    error: MailError::UnknownOutcome { .. },
                    ..
                }
            ));
            assert_eq!(status.phase, Unknown);
        }
        assert!(l.undo(job.id()).is_none());
        assert_eq!(
            f.smtp
                .log()
                .lock()
                .unwrap()
                .iter()
                .filter(|s| *s == "DATA")
                .count(),
            1
        );
    }
}

#[test]
fn a_late_ack_only_reconciles_after_an_authorized_unlock() {
    let f = Fixture::new(true);
    let local = f.worker().local().unwrap();
    let job = local.prepare(&f.account, &draft(), None, Some(0)).unwrap();
    job.admit(&f.account, Instant::now()).unwrap();
    let unlocked = f.ring.get().0.unwrap();
    f.ring.lock();
    job.finish(&Reply::Sent { not_kept: None });
    assert!(local.outbox().is_none());
    f.ring.unlock(unlocked);
    let new = f.worker().local().unwrap();
    assert_eq!(new.send_status(job.id()).unwrap().phase, Succeeded);
    assert!(local.send_status(job.id()).is_none());
}

use crate::scheduler::{resolve, Scheduler};

fn future() -> Due {
    resolve("2090-06-01 12:00", "Asia/Tokyo").pop().unwrap()
}
fn before() -> i64 {
    due_time() - 500
}
fn due_time() -> i64 {
    future().utc * 1000
}
fn later() -> i64 {
    due_time() + 60_000
}
impl Fixture {
    fn persist(&self) -> crate::Vault {
        let mut vault = crate::Vault::create_with_key(
            &self.dir.path().join("vault"),
            self.ring.get().0.unwrap().key,
        )
        .unwrap();
        vault.accounts.push(self.account.clone());
        vault.save().unwrap();
        vault
    }
}
fn wait_for(l: &Local, phase: Phase) {
    let start = Instant::now();
    loop {
        let e = l.outbox().unwrap().remove(0);
        if e.status.phase == phase {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "wanted {phase:?} got {:?}",
            e.status.phase
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}
#[test]
fn schedule_rejects_gap_forgery_and_past_and_keeps_both_folds() {
    assert!(resolve("2026-03-08T02:30", "America/New_York").is_empty());
    let options = resolve("2026-11-01 01:30", "America/New_York");
    assert_eq!(options.len(), 2);
    assert_eq!(options[1].utc - options[0].utc, 3600);
    assert!(options[0].label().contains("UTC-04:00"));
    assert!(options[1].label().contains("UTC-05:00"));
    assert!(!options[0].valid(options[0].utc));
    let mut due = future();
    assert_eq!(due.utc, resolve("2090-06-01 03:00", "UTC")[0].utc);
    due.utc += 1;
    assert!(!due.valid(0));
}
#[test]
fn schedule_recovery_after_restart_disable_lock_sleep_jump_and_rollback() {
    for scenario in ["restart", "disabled", "locked", "sleep", "jump", "rollback"] {
        let f = Fixture::new(true);
        f.persist();
        let mut w = f.worker();
        let id = w.schedule(&draft(), None, future()).unwrap();
        let mut scheduler = Scheduler::default();
        let t = Instant::now();
        let profile = w.local().unwrap();
        assert!(!scheduler.step(profile.clone(), &[&w], before, t));
        let mut end = t + Duration::from_millis(500);
        let mut clock: fn() -> i64 = due_time;
        match scenario {
            "restart" | "disabled" => {
                drop(w);
                scheduler = Scheduler::default();
                w = f.worker();
            }
            "locked" => {
                let u = f.ring.get().0.unwrap();
                f.ring.lock();
                f.ring.unlock(u);
                w = f.worker();
            }
            "sleep" => {
                clock = later;
                end = t + Duration::from_millis(60500);
            }
            "jump" => clock = later,
            "rollback" => clock = || before() - 120_000,
            _ => unreachable!(),
        }
        let local = w.local().unwrap();
        assert!(
            scheduler.step(local.clone(), &[&w], clock, end),
            "{scenario}"
        );
        let e = local.outbox().unwrap().remove(0);
        assert_eq!(e.status.phase, NeedsReview);
        assert!(e.confirmed_at.is_some());
        assert_eq!(e.due, Some(future()));
        assert!(local.change_schedule(&id, 1, None).is_none());
        local
            .change_schedule(&id, e.revision, Some(future()))
            .unwrap();
        assert!(w.send_scheduled(&id, e.revision).is_none());
        assert!(f.smtp.log().lock().unwrap().is_empty());
    }
}
#[test]
fn schedule_live_dispatch_one_smtp_even_with_two_observers_and_lost_ack() {
    for ack in [true, false] {
        let f = Fixture::new(ack);
        f.persist();
        let w = f.worker();
        let other = f.worker();
        let local = w.local().unwrap();
        let path = f.dir.path().join("a.txt");
        std::fs::write(&path, "frozen").unwrap();
        let mut d = draft();
        d.attachments.push(path.clone());
        let id = w.schedule(&d, None, future()).unwrap();
        std::fs::write(path, "altered").unwrap();
        let mut a = Scheduler::default();
        let mut b = Scheduler::default();
        let t = Instant::now();
        for s in [&mut a, &mut b] {
            s.step(local.clone(), &[&w], before, t);
        }
        a.step(
            local.clone(),
            &[&w],
            due_time,
            t + Duration::from_millis(500),
        );
        b.step(
            local.clone(),
            &[&other],
            due_time,
            t + Duration::from_millis(500),
        );
        wait_for(&local, if ack { Succeeded } else { Unknown });
        assert!(w.send_scheduled(&id, 1).is_none());
        assert!(w.recv_timeout(Duration::from_millis(50)).is_err());
        assert_eq!(
            f.smtp
                .log()
                .lock()
                .unwrap()
                .iter()
                .filter(|s| *s == "DATA")
                .count(),
            1
        );
    }
}
#[test]
fn schedule_offline_preserves_snapshot_until_cancel_or_explicit_send() {
    let mut f = Fixture::new(true);
    f.account.smtp = Server::new("127.0.0.1", 9, Security::Plain);
    f.persist();
    let w = f.worker();
    let l = w.local().unwrap();
    let id = w.schedule(&draft(), None, future()).unwrap();
    let mut s = Scheduler::default();
    let t = Instant::now();
    s.step(l.clone(), &[&w], before, t);
    s.step(l.clone(), &[&w], due_time, t + Duration::from_millis(500));
    wait_for(&l, NeedsReview);
    let e = l.outbox().unwrap().remove(0);
    assert!(l.outbox_edit(&id).is_none());
    l.change_schedule(&id, e.revision, None).unwrap();
    let mut new = l.outbox_edit(&id).unwrap().into_draft().unwrap();
    new.to = "other@example.test".into();
    let next = w.schedule(&new, None, future()).unwrap();
    assert_ne!(id, next);
    assert!(w.send_scheduled(&id, e.revision).is_none());
}
#[test]
fn schedule_removed_or_changed_identity_can_only_export_or_cancel() {
    for removed in [true, false] {
        let f = Fixture::new(true);
        let mut vault = f.persist();
        let w = f.worker();
        let id = w.schedule(&draft(), None, future()).unwrap();
        let pending = w.local().unwrap().scheduled_ticket(&id, 1, None).unwrap();
        if removed {
            vault.accounts.clear()
        } else {
            vault.accounts[0].display_name = "Different".into()
        }
        vault.save().unwrap();
        assert!(pending.admit(&f.account, Instant::now()).is_none());
        let l = Local::orphaned(&f.ring, f.ring.generation(), vault.path());
        assert!(Scheduler::default().step(l.clone(), &[], before, Instant::now()));
        let e = l.outbox().unwrap().remove(0);
        assert!(e.orphan);
        assert_eq!(e.status.phase, NeedsReview);
        let raw = l.export_orphan(&id, e.revision).unwrap();
        let raw = String::from_utf8_lossy(&raw);
        assert!(raw.contains("Private subject") && !raw.contains("private@example.test"));
        assert!(l.change_schedule(&id, e.revision, Some(future())).is_none());
        l.change_schedule(&id, e.revision, None).unwrap();
        assert!(l.export_orphan(&id, e.revision).is_none());
        assert!(f.smtp.log().lock().unwrap().is_empty());
    }
}
#[test]
fn schedule_manual_review_and_competing_generation_obey_one_durable_claim() {
    let f = Fixture::new(true);
    f.persist();
    let w = f.worker();
    let l = w.local().unwrap();
    let id = w.schedule(&draft(), None, future()).unwrap();
    let second = Keyring::new();
    second.unlock(f.ring.get().0.unwrap());
    let w2 = Worker::shared(
        f.account.clone(),
        &f.dir.path().join("vault"),
        &second,
        second.generation(),
        false,
    );
    let losing = w2.local().unwrap().scheduled_ticket(&id, 1, None).unwrap();
    Scheduler::default().step(l.clone(), &[&w], later, Instant::now());
    assert!(losing.admit(&f.account, Instant::now()).is_none());
    let e = l.outbox().unwrap().remove(0);
    let competing = w2
        .local()
        .unwrap()
        .scheduled_ticket(&id, e.revision, None)
        .unwrap();
    w.send_scheduled(&id, e.revision).unwrap();
    wait_for(&l, Succeeded);
    assert!(competing.admit(&f.account, Instant::now()).is_none());
    assert_eq!(
        f.smtp
            .log()
            .lock()
            .unwrap()
            .iter()
            .filter(|s| *s == "DATA")
            .count(),
        1
    );
}

#[test]
fn schedule_lock_after_claim_but_before_transport_restores_review_on_unlock() {
    let f = Fixture::new(true);
    f.persist();
    let w = f.worker();
    let l = w.local().unwrap();
    let id = w.schedule(&draft(), None, future()).unwrap();
    let ticket = l.scheduled_ticket(&id, 1, None).unwrap();
    let _envelope = ticket.admit(&f.account, Instant::now()).unwrap();
    let u = f.ring.get().0.unwrap();
    f.ring.lock();
    assert!(!ticket.may_send(&f.account));
    ticket.finish(&ticket.stopped());
    f.ring.unlock(u);
    let new = f.worker().local().unwrap();
    assert_eq!(new.send_status(&id).unwrap().phase, NeedsReview);
    assert!(f.smtp.log().lock().unwrap().is_empty());
}

#[test]
fn junk_mapping_and_unsubscribe_draft_history_are_sealed_and_account_scoped() {
    let mut f = Fixture::new(true);
    let l = f.worker().local().unwrap();
    let id = crate::offline::Identity {
        folder: "Newsletters".into(),
        epoch: 8,
        uid: 123,
    };
    assert_eq!(l.unsubscribe_history(&id, None), Some(0));
    l.set_junk_folder("CustomJunk").unwrap();
    assert_eq!(l.unsubscribe_history(&id, Some(0)), Some(1));
    assert_eq!(l.unsubscribe_history(&id, Some(0)), None);
    for (file, word) in [("junk", "CustomJunk"), ("unsubscribe", "Newsletters")] {
        assert!(
            !std::fs::read_to_string(f.dir.path().join(format!("vault.{file}")))
                .unwrap()
                .contains(word)
        );
    }
    f.account.login = "another".into();
    let b = f.worker().local().unwrap();
    assert_eq!(b.junk_folder(), Some(None));
    assert_eq!(b.unsubscribe_history(&id, None), Some(0));
    f.ring.lock();
    assert!(l.unsubscribe_history(&id, Some(1)).is_none());
    assert!(l.junk_folder().is_none());
}

use crate::calendar::{Choice, Scope, Selection, State as InviteState};
fn invitation(sequence: u32) -> String {
    format!("From: host@example.test\r\nReply-To: other@example.test\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\nBEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:team-event\r\nSEQUENCE:{sequence}\r\nDTSTAMP:20260101T000000Z\r\nRECURRENCE-ID:20270103T050000Z\r\nDTSTART:20270103T060000Z\r\nORGANIZER:mailto:host@example.test\r\nATTENDEE:mailto:me@example.test\r\nATTENDEE:mailto:b@example.test\r\nSUMMARY:{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n","会議".repeat(28))
}
fn selection(c: &crate::calendar::Invitation) -> Selection {
    Selection {
        sender: "me@example.test".into(),
        attendee: "me@example.test".into(),
        alias: false,
        scope: Scope::Instance,
        choice: Choice::Tentative,
        digest: c.digest.clone(),
        previous: c.previous.as_ref().map(|h| h.id.clone()),
    }
}
#[test]
fn invitation_smtp_roundtrip_and_unknown_delivery() {
    for ack in [true, false] {
        let f = Fixture::new(ack);
        f.persist();
        let w = f.worker();
        let l = w.local().unwrap();
        l.set_undo_seconds(0).unwrap();
        let raw = invitation(2);
        let card = || l.invitation(raw.as_bytes()).unwrap();
        assert!(f.smtp.log().lock().unwrap().is_empty());
        let sel = selection(&card());
        let duplicate = card().response(selection(&card())).unwrap();
        let response = card().response(sel).unwrap();
        let op = w
            .submit_invitation(response, Some("Sent".into()), None)
            .unwrap();
        wait_for(&l, if ack { Succeeded } else { Unknown });
        assert!(w.submit_invitation(duplicate, None, None).is_none());
        let c = card();
        let h = c.previous.as_ref().unwrap();
        assert_eq!(h.id, op.id());
        assert_eq!(h.phase, if ack { Succeeded } else { Unknown });
        assert_eq!(h.copy, ack.then_some(CopyStatus::Failed));
        assert_eq!(
            c.state,
            if ack {
                InviteState::Available
            } else {
                InviteState::Pending
            }
        );
        let log = f.smtp.log().lock().unwrap().clone();
        assert_eq!(
            log.iter()
                .filter(|s| s.starts_with("RCPT TO:"))
                .collect::<Vec<_>>(),
            ["RCPT TO:<host@example.test>"]
        );
        let start = log.iter().position(|s| s == "DATA").unwrap() + 1;
        let end = log.iter().position(|s| s == ".").unwrap();
        let mime = log[start..end].join("\r\n");
        let message = mail_parser::MessageParser::default()
            .parse(mime.as_bytes())
            .unwrap();
        let part = message
            .parts()
            .find(|p| p.is_content_type("text", "calendar"))
            .unwrap();
        assert_eq!(
            part.content_type().unwrap().attribute("method"),
            Some("REPLY")
        );
        let ics = String::from_utf8(part.decoded().to_vec()).unwrap();
        assert!(ics.ends_with("\r\n") && ics.split("\r\n").all(|line| line.len() <= 75));
        assert!(!ics.contains("b@example.test") && !ics.contains("other@example.test"));
        let reply = l.invitation(mime.as_bytes()).unwrap();
        assert_eq!(reply.state, InviteState::ReadOnly);
        let e = reply.event.unwrap();
        assert_eq!(e.sequence, 2);
        assert_eq!(e.scope, Scope::Instance);
        assert_eq!(e.title, "会議".repeat(28));
        assert_eq!(e.attendees.len(), 1);
        assert_eq!(e.attendees[0].partstat, "TENTATIVE");
        let sealed = std::fs::read_to_string(f.dir.path().join("vault.invitations")).unwrap();
        assert!(!sealed.contains("team-event") && !sealed.contains("host@example"));
    }
}
#[test]
fn invitation_binding_scope_cancellation_and_revision_guard() {
    let f = Fixture::new(true);
    f.persist();
    let w = f.worker();
    let l = w.local().unwrap();
    let card = |n| l.invitation(invitation(n).as_bytes()).unwrap();
    let mut sel = selection(&card(1));
    sel.scope = Scope::Series;
    assert!(card(1).response(sel).is_none());
    let mut sel = selection(&card(1));
    sel.attendee = "b@example.test".into();
    assert!(card(1).response(sel).is_none());
    let mut sel = selection(&card(1));
    sel.attendee = "b@example.test".into();
    sel.alias = true;
    let reply = card(1).response(sel).unwrap();
    assert!(
        String::from_utf8_lossy(&reply.draft.inline_attachments[0].bytes)
            .contains("SENT-BY=\"mailto:me@example.test\"")
    );
    let ticket = l.prepare_invitation(&f.account, reply, None).unwrap();
    assert!(ticket.may_send(&f.account));
    assert_eq!(card(2).state, InviteState::Available);
    assert!(!ticket.may_send(&f.account));
    assert_eq!(card(1).state, InviteState::Stale);
    let cancel = invitation(3)
        .replace("REQUEST", "CANCEL")
        .replace("RECURRENCE-ID:20270103T050000Z\r\n", "");
    assert_eq!(
        l.invitation(cancel.as_bytes()).unwrap().state,
        InviteState::Canceled
    );
    assert_eq!(card(2).state, InviteState::Stale);
    assert!(f.smtp.log().lock().unwrap().is_empty());
}
#[test]
fn a_read_only_update_supersedes_an_in_flight_preview_and_prior_series_cancel() {
    let f = Fixture::new(true);
    f.persist();
    let w = f.worker();
    let local = w.local().unwrap();
    let raw = invitation(1);
    let card = local.invitation(raw.as_bytes()).unwrap();
    let selection = selection(&card);
    let reply = card.response(selection).unwrap();
    let update = invitation(2).replace(
        "DTSTART:20270103T060000Z",
        "DTSTART;TZID=Unknown/Custom:20270103T060000",
    );
    assert_eq!(
        local.invitation(update.as_bytes()).unwrap().state,
        InviteState::ReadOnly
    );
    assert_eq!(
        local.invitation(raw.as_bytes()).unwrap().state,
        InviteState::Stale
    );
    assert!(w.submit_invitation(reply, None, None).is_none());
    let cancel = invitation(3)
        .replace("REQUEST", "CANCEL")
        .replace("RECURRENCE-ID:20270103T050000Z\r\n", "");
    assert_eq!(
        local.invitation(cancel.as_bytes()).unwrap().state,
        InviteState::Canceled
    );
    assert_eq!(
        local.invitation(invitation(4).as_bytes()).unwrap().state,
        InviteState::Available
    );
    assert!(f.smtp.log().lock().unwrap().is_empty());
}

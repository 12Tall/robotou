use super::*;

fn documents() -> Vec<Document> {
    vec![
        Document {
            id: 1,
            title: "one.txt".into(),
        },
        Document {
            id: 2,
            title: "two.txt".into(),
        },
    ]
}

fn view_reply(id: u64, epoch: u64, text: Option<&str>) -> Reply {
    Reply::View {
        documents: documents(),
        id,
        epoch,
        text: text.map(str::to_owned),
    }
}

fn host() -> Status {
    Status {
        generation: [7; 16],
        dirty: true,
        devices: 2,
        ..Status::default()
    }
}

fn key(code: KeyCode) -> Event {
    Event::Key(event::KeyEvent::new(code, KeyModifiers::NONE))
}

fn ctrl(c: char) -> Event {
    Event::Key(event::KeyEvent::new(
        KeyCode::Char(c),
        KeyModifiers::CONTROL,
    ))
}

fn text(view: &View) -> String {
    view.draft
        .as_ref()
        .unwrap()
        .editor
        .active_buffer()
        .unwrap()
        .rope
        .to_string()
}

fn deliver(view: &mut View, reply: Reply, sent: Option<String>) {
    view.delivered(reply, sent, Some(host()));
}

#[test]
fn hosted_tabs_keep_independent_cursors_and_a_queued_save_stays_on_its_document() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 1, Some("abcd")), None);

    view.handle(key(KeyCode::End));
    view.handle(key(KeyCode::Char('1')));
    let first_write = view.request("qa");
    assert_eq!(first_write.document, Some(1));
    assert_eq!(first_write.edit.as_deref(), Some("abcd1"));
    deliver(&mut view, view_reply(1, 2, None), first_write.edit.clone());

    view.handle(ctrl('s'));
    view.handle(key(KeyCode::F(6)));
    assert_eq!(view.next, Some(2));
    assert_eq!(view.save.as_deref(), Some("abcd1"));

    // The queued save is permission for document 1's visible revision. It must
    // be dispatched and confirmed before the F6 request can target document 2.
    let save_request = view.request("qa");
    assert_eq!(save_request.document, Some(1));
    assert_eq!(save_request.epoch, Some(2));
    assert!(save_request.edit.is_none());
    assert!(view.take_save());
    assert!(view.saving);
    deliver(&mut view, view_reply(1, 2, None), None);

    let switch_to_two = view.request("qa");
    assert_eq!(switch_to_two.document, Some(2));
    assert_eq!(switch_to_two.open.as_deref(), Some("two.txt"));
    deliver(&mut view, view_reply(2, 1, Some("wxyz")), None);

    view.handle(key(KeyCode::End));
    view.handle(key(KeyCode::Char('2')));
    let second_write = view.request("qa");
    assert_eq!(second_write.document, Some(2));
    assert_eq!(second_write.edit.as_deref(), Some("wxyz2"));
    deliver(&mut view, view_reply(2, 2, None), second_write.edit.clone());

    view.handle(key(KeyCode::F(6)));
    assert_eq!(view.request("qa").document, Some(1));
    deliver(&mut view, view_reply(1, 3, Some("abcd1")), None);
    view.handle(key(KeyCode::Char('A')));
    assert_eq!(view.draft.as_ref().unwrap().id, 1);
    assert_eq!(text(&view), "abcd1A");

    let returned_write = view.request("qa");
    assert_eq!(returned_write.document, Some(1));
    deliver(
        &mut view,
        view_reply(1, 4, None),
        returned_write.edit.clone(),
    );
    view.handle(key(KeyCode::F(6)));
    assert_eq!(view.request("qa").document, Some(2));
    deliver(&mut view, view_reply(2, 3, Some("wxyz2")), None);
    view.handle(key(KeyCode::Char('B')));
    assert_eq!(view.draft.as_ref().unwrap().id, 2);
    assert_eq!(text(&view), "wxyz2B");
}

#[test]
fn rejected_switch_keeps_the_old_view_and_ignores_input_until_drain_then_escape() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 1, Some("old")), None);
    view.handle(key(KeyCode::End));
    view.handle(key(KeyCode::F(6)));
    assert_eq!(view.request("qa").document, Some(2));

    deliver(&mut view, Reply::Refused, None);
    assert!(view.switch_failed);
    assert!(view.draining_switch);
    assert_eq!(view.draft.as_ref().unwrap().id, 1);
    assert_eq!(text(&view), "old");

    view.handle(key(KeyCode::Esc));
    view.handle(key(KeyCode::Char('q')));
    assert!(view.switch_failed);
    assert_eq!(text(&view), "old");

    // This mirrors run() observing an empty terminal queue.
    view.draining_switch = false;
    view.handle(key(KeyCode::Esc));
    assert!(!view.switch_failed);
    view.handle(key(KeyCode::Char('x')));
    assert_eq!(view.draft.as_ref().unwrap().id, 1);
    assert_eq!(text(&view), "oldx");
}

#[test]
fn transient_read_outage_polls_before_confirmation_then_merges_separate_edits() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 1, Some("abcd")), None);
    view.read_failed(&io::Error::from(io::ErrorKind::TimedOut));
    assert!(view.offline);

    view.handle(key(KeyCode::End));
    view.handle(key(KeyCode::Char('!')));
    assert_eq!(text(&view), "abcd!");

    let recovery_poll = view.request("qa");
    assert_eq!(recovery_poll.document, Some(1));
    assert_eq!(recovery_poll.epoch, Some(1));
    assert!(recovery_poll.edit.is_none());

    deliver(&mut view, view_reply(1, 2, Some("Xabcd")), None);
    assert!(!view.offline);
    assert!(view.stopped.is_none());
    assert_eq!(text(&view), "Xabcd!");
    assert_eq!(
        view.draft.as_ref().unwrap().local_edit().as_deref(),
        Some("Xabcd!")
    );
}

#[test]
fn mac_prefix_can_cancel_or_leave_a_peer_without_typing_into_the_draft() {
    let mut view = View {
        keymap: robotou_core::keymap::Keymap::preset("mac").unwrap(),
        ..Default::default()
    };
    deliver(&mut view, view_reply(1, 1, Some("draft")), None);
    assert_eq!(view.shortcut_hint("Alt+Q"), "F12 Q");
    view.handle(key(KeyCode::F(12)));
    view.handle(key(KeyCode::Esc));
    assert!(!view.quitting && !view.prefix.pending);
    view.handle(key(KeyCode::F(12)));
    view.handle(key(KeyCode::Char('q')));
    assert!(view.quitting);
    assert_eq!(text(&view), "draft");
}

#[test]
fn reconnect_merges_around_blank_lines_without_authorizing_a_save() {
    let mut view = View::default();
    deliver(
        &mut view,
        view_reply(1, 1, Some("one\n\ntwo\n\nthree")),
        None,
    );
    view.read_failed(&io::Error::from(io::ErrorKind::TimedOut));
    view.handle(key(KeyCode::Down));
    view.handle(key(KeyCode::Down));
    view.handle(key(KeyCode::End));
    view.handle(key(KeyCode::Char('!')));
    view.handle(ctrl('s'));
    assert!(view.request("qa").edit.is_none());

    deliver(
        &mut view,
        view_reply(1, 2, Some("ONE\n\ntwo\n\nTHREE")),
        None,
    );
    assert!(view.stopped.is_none());
    let rebased = view.request("qa");
    assert_eq!(rebased.epoch, Some(2));
    assert_eq!(rebased.edit.as_deref(), Some("ONE\n\ntwo!\n\nTHREE"));
    assert!(view.save.is_none());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a built robotou and isolated loopback OpenSSH server"]
fn hosted_offline_input_survives_ssh_cut_and_a_concurrent_host_edit() {
    crate::remote_tests::with_hosted_outage(|link, project, cut, mend| {
        let open = |device: &str| {
            hosted::transport(
                link.clone(),
                project.to_str().unwrap().into(),
                "notes.txt".into(),
                device.into(),
                None,
            )
        };
        let mut desk = open("desk");
        let mut view = View::default();
        let (first, status) = desk(view.request("qa"), false).unwrap();
        view.delivered(first, None, status);
        assert_eq!(text(&view), "start\n");
        cut();
        let Err(error) = desk(view.request("qa"), false) else {
            panic!("read succeeded after a real SSH cut");
        };
        view.exchange_failed(&error);
        assert!(view.offline, "{error:?}");
        view.handle(Event::Paste("local-".into()));
        view.handle(ctrl('s'));
        assert!(view.save.is_none());
        mend();
        let mut other = open("laptop");
        let mut laptop = View::default();
        let (first, status) = other(laptop.request("qa"), false).unwrap();
        laptop.delivered(first, None, status);
        // The two insertions surround the line that the offline device edited.
        laptop.handle(Event::Paste("开头\n".into()));
        laptop.handle(key(KeyCode::End));
        laptop.handle(Event::Paste("\n结尾".into()));
        let req = laptop.request("qa");
        let sent = req.edit.clone();
        let (reply, status) = other(req, false).unwrap();
        laptop.delivered(reply, sent, status);
        view.handle(ctrl('r'));
        let poll = view.request("qa");
        assert!(view.retry_now && poll.edit.is_none());
        let (reply, status) = desk(poll, false).unwrap();
        view.delivered(reply, None, status);
        let expected = "开头\nlocal-start\n结尾\n";
        assert_eq!(text(&view), expected);
        assert!(!view.offline && view.stopped.is_none());
        let req = view.request("qa");
        let sent = req.edit.clone();
        let (reply, status) = desk(req, false).unwrap();
        view.delivered(reply, sent, status);
        let (reply, status) = other(laptop.request("qa"), false).unwrap();
        laptop.delivered(reply, None, status);
        assert_eq!(text(&laptop), expected);
        assert!(!view.take_save());
        let path = project.join("notes.txt");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "start\n");
        view.handle(ctrl('s'));
        assert!(view.take_save());
        desk(view.request("qa"), true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    });
}

#[test]
fn reconnect_keeps_the_cursor_in_the_edited_line_and_requires_a_fresh_save() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 1, Some("甲\n乙\n丙\n")), None);
    view.read_failed(&io::Error::from(io::ErrorKind::TimedOut));
    view.handle(key(KeyCode::Down));
    view.handle(key(KeyCode::End));
    view.handle(Event::Paste("离线".into()));
    view.handle(ctrl('s'));
    assert!(view.request("qa").edit.is_none());
    deliver(
        &mut view,
        view_reply(1, 2, Some("头\n甲\n乙\n丙\n尾\n")),
        None,
    );
    assert!(view.stopped.is_none() && !view.offline);
    assert!(!view.take_save());
    view.handle(key(KeyCode::Char('!')));
    let req = view.request("qa");
    assert_eq!(req.epoch, Some(2));
    assert_eq!(req.edit.as_deref(), Some("头\n甲\n乙离线!\n丙\n尾\n"));
    deliver(&mut view, view_reply(1, 3, None), req.edit);
    assert!(view.request("qa").edit.is_none());
    view.handle(ctrl('s'));
    assert!(view.take_save());
}

#[test]
fn deleting_a_locally_edited_line_stops_sync_without_losing_the_draft() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 1, Some("甲\n乙\n丙\n丁\n")), None);
    view.read_failed(&io::Error::from(io::ErrorKind::TimedOut));
    view.handle(key(KeyCode::Down));
    view.handle(Event::Paste("草稿".into()));
    deliver(&mut view, view_reply(1, 2, Some("甲\n丁\n")), None);
    assert!(view.stopped.is_some() && view.offer_copy());
    assert_eq!(text(&view), "甲\n草稿乙\n丙\n丁\n");
    view.handle(ctrl('s'));
    assert!(!view.take_save());
}

#[test]
fn transient_read_outage_polls_before_confirmation_and_blocks_overlap() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 1, Some("abc")), None);
    view.read_failed(&io::Error::from(io::ErrorKind::ConnectionReset));

    view.handle(key(KeyCode::Delete));
    view.handle(key(KeyCode::Char('x')));
    assert_eq!(text(&view), "xbc");
    let recovery_poll = view.request("qa");
    assert!(recovery_poll.edit.is_none());
    assert_eq!(recovery_poll.document, Some(1));
    assert_eq!(recovery_poll.epoch, Some(1));

    deliver(&mut view, view_reply(1, 2, Some("ybc")), None);
    assert!(view.stopped.is_some());
    assert_eq!(view.draft.as_ref().unwrap().epoch, 1);
    assert_eq!(view.draft.as_ref().unwrap().base, "abc");
    assert_eq!(text(&view), "xbc");
}

#[test]
fn poll_failure_never_redirects_filter_keys_into_the_draft() {
    let link = robotou_remote::HostLink::new(|| Err(io::ErrorKind::NotConnected.into()));
    let mut view = View {
        browser: Some(Browser::new(std::sync::Arc::new(link), "/".into())),
        ..View::default()
    };
    deliver(&mut view, view_reply(1, 1, Some("abc")), None);
    view.handle(ctrl('o'));
    assert!(view.browser.as_ref().unwrap().active());
    view.exchange_failed(&io::ErrorKind::TimedOut.into());
    assert!(view.offline && view.switch_failed && view.draining_switch);
    view.handle(key(KeyCode::Esc));
    view.handle(key(KeyCode::Char('z')));
    view.handle(key(KeyCode::Enter));
    view.draining_switch = false;
    view.handle(Event::Paste("filter".into()));
    assert_eq!(text(&view), "abc");
    view.handle(key(KeyCode::Esc));
    assert!(view.stopped.is_none() && view.offline);
    view.handle(key(KeyCode::Char('x')));
    assert_eq!(text(&view), "xabc");
    assert!(view.request("qa").edit.is_none());
}

#[test]
fn navigation_queued_behind_a_timeout_cannot_insert_a_filter_or_paste() {
    for nav in [ctrl('o'), key(KeyCode::F(6)), key(KeyCode::F(2))] {
        for transient in [true, false] {
            let mut view = View::default();
            deliver(&mut view, view_reply(1, 1, Some("abc")), None);
            let kind = if transient {
                io::ErrorKind::TimedOut
            } else {
                io::ErrorKind::InvalidData
            };
            view.exchange_failed(&kind.into());
            assert!(!view.switch_failed);
            view.handle(nav.clone());
            assert!(view.switch_failed && view.draining_switch && view.stopped.is_some());
            view.handle(key(KeyCode::Char('b')));
            view.handle(key(KeyCode::Enter));
            view.handle(key(KeyCode::Esc));
            view.draining_switch = false;
            view.handle(Event::Paste("wrong document".into()));
            assert_eq!(text(&view), "abc");
            view.handle(key(KeyCode::Esc));
            assert_eq!(view.stopped.is_none(), transient);
            assert_eq!(view.offline, transient);
            view.handle(key(KeyCode::Char('x')));
            assert_eq!(text(&view), "xabc");
        }
    }
}

#[test]
fn disk_and_merge_conflicts_do_not_cancel_each_others_input_barrier() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 1, Some("abc")), None);
    view.handle(key(KeyCode::Delete));
    view.handle(key(KeyCode::Char('x')));
    view.handle(key(KeyCode::F(6)));
    let write = view.request("qa");
    view.delivered(
        view_reply(1, 2, Some("ybc")),
        write.edit,
        Some(Status {
            conflict: true,
            ..host()
        }),
    );
    assert!(view.switch_failed && view.draining_switch);
    view.handle(Event::Paste("other file".into()));
    assert_eq!(text(&view), "xbc");
    view.draining_switch = false;
    view.handle(key(KeyCode::Esc));
    assert!(view.stopped.is_some());
}

#[test]
fn stale_save_interrupts_a_switch_and_remains_visible_on_return() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 1, Some("abc")), None);
    view.handle(ctrl('s'));
    view.handle(key(KeyCode::F(6)));
    assert_eq!(view.request("qa").document, Some(1));
    assert!(view.take_save());
    view.delivered(
        view_reply(1, 2, Some("abc!")),
        None,
        Some(Status {
            stale_save: true,
            ..host()
        }),
    );
    assert!(view.review_save && view.switch_failed && view.next.is_none());
    view.handle(Event::Paste("other file".into()));
    assert_eq!(text(&view), "abc!");
    view.draining_switch = false;
    view.handle(key(KeyCode::Esc));
    assert!(view.stopped.is_none() && !view.take_save());
    for (id, contents) in [(2, "two"), (1, "abc!")] {
        view.handle(key(KeyCode::F(6)));
        assert_eq!(view.request("qa").document, Some(id));
        deliver(&mut view, view_reply(id, 2, Some(contents)), None);
        assert_eq!(view.review_save, id == 1);
    }
}

#[test]
fn changed_host_generation_keeps_the_old_unsaved_copy() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 1, Some("only in memory")), None);
    view.handle(key(KeyCode::F(6)));
    assert_eq!(view.request("qa").document, Some(2));
    deliver(&mut view, view_reply(2, 1, Some("two")), None);
    view.handle(key(KeyCode::F(6)));
    assert_eq!(view.request("qa").document, Some(1));
    view.delivered(
        view_reply(1, 0, Some("on disk")),
        None,
        Some(Status {
            generation: [8; 16],
            dirty: false,
            ..host()
        }),
    );
    view.handle(Event::Paste("queued".into()));
    assert_eq!(text(&view), "only in memory");
    assert!(view.switch_failed && view.stopped.is_some() && view.offer_copy());
}

#[test]
fn recovery_never_retries_unacknowledged_writes_or_saves() {
    let mut write_view = View::default();
    deliver(&mut write_view, view_reply(1, 1, Some("a")), None);
    write_view.handle(key(KeyCode::Char('x')));
    let write_request = write_view.request("qa");
    assert!(write_request.edit.is_some());

    write_view.outstanding_edit = true;

    let mut save_view = View::default();
    deliver(&mut save_view, view_reply(1, 1, Some("saved text")), None);
    save_view.handle(ctrl('s'));
    let save_request = save_view.request("qa");
    assert!(save_request.edit.is_none());
    assert!(
        save_view.take_save(),
        "the dispatch is an unacknowledged save"
    );

    // The hosted worker sends save permission separately from the draft.
    // Only pure reads are allowed to enter the offline polling path.
    for view in [&mut write_view, &mut save_view] {
        view.exchange_failed(&io::ErrorKind::TimedOut.into());
        assert!(view.stopped.is_some());
        assert!(!view.offline);
        view.handle(ctrl('r'));
        assert!(!view.retry_now);
        assert!(!view.take_save());
        assert!(view.offer_copy());
    }
}

#[test]
fn a_connection_failure_before_sending_polls_and_merges_without_saving() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 3, Some("base")), None);
    view.handle(Event::Paste("甲".into()));
    view.handle(ctrl('s'));
    assert!(view.take_save());
    view.outstanding_edit = true;
    view.exchange_failed(&io::Error::new(
        io::ErrorKind::ConnectionRefused,
        hosted::Recovery::NotSent,
    ));
    assert!(view.offline && !view.confirming && view.stopped.is_none());
    assert!(!view.saving && !view.outstanding_edit && view.review_save);
    view.handle(Event::Paste("乙".into()));
    assert!(view.request("qa").edit.is_none());
    deliver(&mut view, view_reply(1, 4, Some("base-丙")), None);
    assert!(view.stopped.is_none());
    assert_eq!(view.request("qa").edit.as_deref(), Some("甲乙base-丙"));
    assert!(!view.take_save());
}

#[test]
fn reconnect_keeps_both_versions_separate_when_the_insertion_point_is_ambiguous() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 3, Some("base")), None);
    view.handle(Event::Paste("甲乙".into()));
    view.outstanding_edit = true;
    view.exchange_failed(&io::Error::new(
        io::ErrorKind::ConnectionRefused,
        hosted::Recovery::NotSent,
    ));
    // The final 'e' might belong to the original word or to the insertion.
    deliver(&mut view, view_reply(1, 4, Some("base-remote")), None);
    assert!(view.stopped.is_some() && view.offer_copy());
    assert_eq!(text(&view), "甲乙base");
}

#[test]
fn an_expired_receipt_stops_sync_and_keeps_the_offline_draft_available() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 3, Some("first")), None);
    view.saving = true;
    view.exchange_failed(&io::Error::new(
        io::ErrorKind::TimedOut,
        hosted::Recovery::AwaitingReceipt,
    ));
    view.handle(key(KeyCode::End));
    view.handle(Event::Paste("-offline".into()));
    view.retry_now = false;
    view.exchange_failed(&io::ErrorKind::InvalidInput.into());
    view.handle(ctrl('r'));
    assert!(view.stopped.is_some() && view.offer_copy() && !view.retry_now);
    assert_eq!(
        view.draft.as_ref().unwrap().local_edit().as_deref(),
        Some("first-offline")
    );
}

#[test]
fn confirming_a_write_keeps_later_input_and_does_not_queue_an_offline_save() {
    let mut view = View::default();
    deliver(&mut view, view_reply(1, 3, Some("first")), None);
    view.handle(key(KeyCode::End));
    view.handle(Event::Paste("-one".into()));
    let sent = view.request("qa").edit;
    view.outstanding_edit = true;
    view.handle(ctrl('s'));
    for first in [true, false] {
        view.retry_now = false;
        view.exchange_failed(&io::Error::new(
            io::ErrorKind::TimedOut,
            hosted::Recovery::AwaitingReceipt,
        ));
        assert_eq!(view.retry_now, first);
        assert!(view.offline && view.confirming && view.stopped.is_none());
        assert!(view.request("qa").edit.is_none());
        assert!(!view.take_save());
    }
    view.handle(Event::Paste("-two".into()));
    view.handle(ctrl('s'));
    assert!(!view.take_save());
    deliver(&mut view, view_reply(1, 4, None), sent);
    assert!(!view.confirming && !view.offline);
    assert_eq!(view.draft.as_ref().unwrap().base, "first-one");
    assert_eq!(view.request("qa").edit.as_deref(), Some("first-one-two"));
    assert!(view.review_save && view.save.is_none());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a built robotou and isolated loopback OpenSSH server"]
fn hosted_lost_save_reply_rejoins_without_replaying_a_write_over_ssh() {
    crate::remote_tests::with_hosted_lost_reply("甲start", |desk_link, laptop_link, project| {
        let root = project.to_str().unwrap().to_owned();
        let mut desk = hosted::transport(
            desk_link.clone(),
            root.clone(),
            "notes.txt".into(),
            "desk".into(),
            None,
        );
        let mut laptop = hosted::transport(
            laptop_link.clone(),
            root,
            "notes.txt".into(),
            "laptop".into(),
            None,
        );
        let mut a = View::default();
        let mut b = View::default();
        let (reply, host) = desk(a.request("qa"), false).unwrap();
        a.delivered(reply, None, host);
        let (reply, host) = laptop(b.request("qa"), false).unwrap();
        b.delivered(reply, None, host);
        let first = desk_link.connected().unwrap();
        let other = laptop_link.connected().unwrap();
        assert_ne!(first.connection_id(), other.connection_id());
        a.handle(Event::Paste("甲".into()));
        a.handle(ctrl('s'));
        let write = a.request("qa");
        let sent = write.edit.clone();
        a.outstanding_edit = true;
        assert!(a.take_save());
        let Err(error) = desk(write, true) else {
            panic!("reply was not lost")
        };
        a.exchange_failed(&error);
        assert!(a.offline && a.confirming && a.stopped.is_none());
        a.handle(Event::Paste("乙".into()));
        a.handle(ctrl('s'));
        assert!(!a.take_save());
        let (reply, host) = laptop(b.request("qa"), false).unwrap();
        b.delivered(reply, None, host);
        assert_eq!(text(&b), "甲start\n");
        b.handle(key(KeyCode::End));
        b.handle(Event::Paste("-remote".into()));
        let write = b.request("qa");
        let edit = write.edit.clone();
        let (reply, host) = laptop(write, false).unwrap();
        b.delivered(reply, edit, host);

        let (ack, host) = desk(a.request("qa"), false).unwrap();
        a.delivered(ack, sent, host);
        assert_eq!(text(&a), "甲乙start\n");
        assert_ne!(
            first.connection_id(),
            desk_link.connected().unwrap().connection_id()
        );
        assert_eq!(
            other.connection_id(),
            laptop_link.connected().unwrap().connection_id()
        );
        // First send encounters the newer epoch. The next send submits the merge.
        for _ in 0..2 {
            let write = a.request("qa");
            let edit = write.edit.clone();
            let (reply, host) = desk(write, false).unwrap();
            a.delivered(reply, edit, host);
            assert!(a.stopped.is_none());
        }
        let (reply, host) = laptop(b.request("qa"), false).unwrap();
        b.delivered(reply, None, host);
        assert_eq!(text(&a), "甲乙start-remote\n");
        assert_eq!(text(&a), text(&b));
        assert_eq!(
            std::fs::read_to_string(project.join("notes.txt")).unwrap(),
            "甲start\n"
        );
        assert_eq!(b.draft.as_ref().unwrap().epoch, 3);
    });
}

#[test]
fn resume_starts_at_the_shared_character_but_never_follows_later_polls() {
    let mut view = View::default();
    let status = Status {
        resume_cursor: Some(3),
        ..host()
    };
    view.delivered(view_reply(1, 4, Some("甲\n🙂b")), None, Some(status));
    assert_eq!(view.request("qa").cursor, None);
    view.handle(key(KeyCode::Char('!')));
    let req = view.request("qa");
    assert_eq!(req.edit.as_deref(), Some("甲\n🙂!b"));
    assert_eq!(req.cursor, Some(4));
    deliver(&mut view, view_reply(1, 5, None), req.edit);
    assert_eq!(view.request("qa").cursor, None);
    view.handle(key(KeyCode::Char('2')));
    assert_eq!(text(&view), "甲\n🙂!2b");
}

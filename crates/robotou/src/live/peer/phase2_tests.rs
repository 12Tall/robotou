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
        laptop.handle(key(KeyCode::End));
        laptop.handle(Event::Paste("-remote".into()));
        other(laptop.request("qa"), false).unwrap();
        view.handle(ctrl('r'));
        let poll = view.request("qa");
        assert!(view.retry_now && poll.edit.is_none());
        let (reply, status) = desk(poll, false).unwrap();
        view.delivered(reply, None, status);
        assert_eq!(text(&view), "local-start-remote\n");
        assert!(!view.offline && view.stopped.is_none());
        let req = view.request("qa");
        let sent = req.edit.clone();
        let (reply, status) = desk(req, false).unwrap();
        view.delivered(reply, sent, status);
        let path = project.join("notes.txt");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "start\n");
        view.handle(ctrl('s'));
        assert!(view.take_save());
        desk(view.request("qa"), true).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "local-start-remote\n"
        );
    });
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

use super::*;

#[test]
fn planner_report_preserves_simultaneous_reasons_for_no_cloud_changes() {
    let report = PlannerReport {
        download_only: true,
        writes: 0,
        local: 3,
        pending: true,
        skipped: true,
    };
    let message = Outcome::Planner(report).label();
    for key in [
        "Download only. Choose Sync options to enable uploads.",
        "Local only",
        "Review pending changes in Sync options.",
        "Some Outlook events are unsupported and were skipped.",
    ] {
        assert!(message.contains(tr(key)));
    }
    assert!(message.contains(&format!("3 ({} → Y)", tr("Sync options"))));
    let message = PlannerReport::default().label();
    assert_eq!(message, format!("{}: 0", tr("Successful cloud writes")));
}

#[test]
fn defaults_and_invalid_intervals_do_not_enable_network() {
    let old = Settings::read("").unwrap();
    assert!(!old.enabled && !old.managed);
    let s = Settings::read("[sync]\nenabled=true\ncalendar=true\n").unwrap();
    assert!(s.managed && s.enabled);
    assert_eq!(s.modules, [false, true, false]);
    assert_eq!(s.seconds, [60, 300, 300]);
    for bad in [
        "calendar_minutes=0",
        "todo_minutes=-1",
        "mail_minutes=1441",
        "enabled='yes'",
    ] {
        assert!(Settings::read(&format!("[sync]\n{bad}")).is_err());
    }
}

#[test]
fn startup_backoff_manual_retry_and_sleep_coalescing() {
    let now = Instant::now();
    let mut clock = Clock::new(now, 300, false);
    assert!(!clock.due(now, false));
    assert!(clock.due(now, true));
    clock.finish(now, false, true);
    assert!(!clock.due(now + Duration::from_secs(14), false));
    assert!(clock.due(now + Duration::from_secs(15), false));
    clock.finish(now, false, true);
    assert!(!clock.due(now + Duration::from_secs(29), false));
    clock.finish(now, true, true);
    assert!(!clock.due(now + Duration::from_secs(299), false));
    let later = now + Duration::from_secs(7200);
    assert!(clock.due(later, false));
    clock.finish(later, true, true);
    assert!(!clock.due(later, false));
    assert!(Clock::new(now, 60, true).due(now, false));
}

#[test]
fn independent_module_changes_do_not_replay_startup_or_cancel_others() {
    let now = Instant::now();
    let config = Settings::read("[sync]\nenabled=true\nmail=true\ncalendar=true").unwrap();
    let mut hub = Hub::with_settings(config.clone(), now);
    hub.clocks[0].finish(now, true, true);
    let stop = Arc::new(AtomicBool::new(false));
    let (_, rx) = mpsc::channel();
    hub.jobs[1] = Some(Job::Graph(rx, stop.clone()));
    let mut next = config;
    next.modules[2] = true;
    hub.configure(next.clone(), now);
    assert!(!hub.clocks[0].due(now, false));
    assert!(hub.clocks[2].due(now, false));
    assert!(!stop.load(Ordering::Acquire));
    next.modules[1] = false;
    hub.configure(next, now);
    assert!(stop.load(Ordering::Acquire));
}

#[test]
fn live_mail_respects_startup_interval_and_both_switches() {
    let now = Instant::now();
    let config = Settings::read("[sync]\nenabled=true\nmail=true\nstartup=false").unwrap();
    let mut hub = Hub::with_settings(config.clone(), now);
    assert!(!hub.live_mail(now, false));
    assert!(hub.live_mail(now + Duration::from_secs(60), false));
    hub.clocks[0].finish(now, true, true);
    assert!(hub.live_mail(now, false));
    for master in [false, true] {
        let mut off = config.clone();
        off.enabled = master;
        off.modules[0] = !master;
        hub.configure(off, now);
        assert!(!hub.live_mail(now, true));
        hub.configure(config.clone(), now);
        assert!(!hub.live_mail(now, false));
        assert!(hub.live_mail(now, true));
    }
}

#[test]
fn mail_waits_for_all_replies_and_disconnect_is_not_success() {
    let (a, x) = mpsc::channel();
    let (b, y) = mpsc::channel();
    let mut job = Job::Mail(vec![x, y], true);
    a.send(true).unwrap();
    assert!(job.poll().is_none());
    drop(b);
    assert!(job.poll() == Some(Outcome::Failed));
}

#[test]
fn keyboard_and_status_share_one_pending_sync_request() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = App::new_default();
    app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT));
    assert!(app.sync_view.request.take() == Some(Request::All));
    app.run_status_item(crate::statusbar::StatusItem::Sync, (0, 0));
    assert!(app.sync_view.request == Some(Request::All));
}

#[test]
fn a_manual_run_reports_each_result_once_and_scheduled_runs_stay_quiet() {
    let config = Settings::read("[sync]\ncalendar=true\ntodo=true").unwrap();
    let mut hub = Hub::with_settings(config, Instant::now());
    hub.manual = Some(ManualRun {
        targets: hub.config.modules,
        results: [None; 3],
    });
    hub.record(0, Outcome::Synced);
    hub.record(1, Outcome::Synced);
    assert!(hub.take_report().is_none());
    hub.record(2, Outcome::Failed);
    let summary = hub.take_report().unwrap();
    assert!(!summary.contains(tr("Mail")));
    assert!(summary.contains(tr("Calendar")) && summary.contains(tr("Synced")));
    assert!(summary.contains(tr("Microsoft To Do")) && summary.contains(tr("Retry failed")));
    hub.record(1, Outcome::Failed);
    assert!(hub.take_report().is_none());
}

fn no_start(_: &Hub, _: &mut App, i: usize) -> Result<Job, Outcome> {
    panic!("unexpected sync of {}", MODULES[i])
}

#[cfg(feature = "mail")]
#[test]
fn unconfigured_mail_opens_sync_settings_without_scheduling_a_job() {
    use crate::statusbar::StatusItem;
    let mut app = App::new_default();
    app.execute(
        "mail.open_folder",
        vec!["me@example.com".into(), "INBOX".into()],
    )
    .unwrap();
    assert_eq!(setup_field(&app.focused_kind()), Some("sync.mail"));
    assert!(crate::tests::screen(&mut app).contains(tr("Set up sync")));
    app.run_status_item(StatusItem::SyncSetup, (0, 0));
    assert_eq!(app.focused_kind(), PaneKind::Settings);
    assert!(app.sync_view.request.is_none());
}

#[test]
fn retry_reports_without_waiting_for_unrelated_background_work() {
    let mut app = App::new_default();
    let now = Instant::now();
    let config = Settings::read("[sync]\ncalendar=true\ntodo=true").unwrap();
    let mut hub = Hub::with_settings(config, now);
    hub.record(1, Outcome::Failed);
    hub.record(2, Outcome::Failed);
    let (tx, rx) = mpsc::channel();
    hub.jobs[1] = Some(Job::Graph(rx, Arc::default()));
    hub.tick(&mut app, now, None, no_start);
    assert!(app.sync_view.running);
    assert_eq!(
        app.sync_view.failed_modules().collect::<Vec<_>>(),
        [tr("Microsoft To Do")]
    );
    assert!(crate::tests::screen(&mut app).contains(tr("Retry failed")));
    hub.tick(&mut app, now, Some(Request::Retry), |_, _, i| {
        assert_eq!(i, 2);
        Err(Outcome::Locked)
    });
    assert!(app.sync_view.progress.is_none() && app.sync_view.running);
    let summary = &app.notices.history().next().unwrap().text;
    assert!(summary.contains(tr("Microsoft To Do")) && !summary.contains(tr("Calendar")));
    tx.send(Outcome::Synced).unwrap();
    hub.tick(&mut app, now, None, no_start);
    assert_eq!(app.notices.history().count(), 1);
    assert_eq!(app.sync_view.failed_modules().count(), 0);
}

#[test]
fn retry_click_targets_only_failed_modules_and_clears_after_success() {
    use crate::statusbar::StatusItem;
    let mut app = App::new_default();
    let now = Instant::now();
    let config = Settings::read("[sync]\nmail=true\ncalendar=true\ntodo=true").unwrap();
    let mut hub = Hub::with_settings(config, now);
    let (tx, rx) = mpsc::channel();
    hub.jobs[1] = Some(Job::Graph(rx, Arc::default()));
    hub.tick(&mut app, now, Some(Request::All), |_, _, i| match i {
        0 => Err(Outcome::Locked),
        2 => Err(Outcome::Failed),
        _ => panic!("already running"),
    });
    assert_eq!(app.sync_view.progress, Some((2, 3)));
    assert!(crate::tests::screen(&mut app).contains("2/3"));
    app.run_command("sync.retry", vec![]);
    assert!(app.sync_view.request.is_none());
    tx.send(Outcome::Synced).unwrap();
    hub.tick(&mut app, now, None, no_start);
    assert!(app.sync_view.progress.is_none());
    assert!(crate::tests::screen(&mut app).contains(tr("Retry failed")));
    let (rect, _) = app
        .status_targets
        .iter()
        .find(|(_, item)| *item == StatusItem::SyncRetry)
        .unwrap();
    let at = (rect.x, rect.y);
    let tooltip = app.tooltip_at(at).unwrap();
    assert_eq!(tooltip[1..], [tr("Microsoft To Do")]);
    app.run_status_item(StatusItem::SyncRetry, at);
    app.run_command("sync.now", vec![]);
    let request = app.sync_view.request.take();
    assert!(request == Some(Request::Retry));
    let (tx, rx) = mpsc::channel();
    let mut rx = Some(rx);
    hub.tick(&mut app, now, request, |_, _, i| {
        assert_eq!(i, 2);
        Ok(Job::Graph(rx.take().unwrap(), Arc::default()))
    });
    assert_eq!(app.sync_view.progress, Some((0, 1)));
    tx.send(Outcome::Synced).unwrap();
    hub.tick(&mut app, now, None, no_start);
    assert_eq!(app.sync_view.failed_modules().count(), 0);
    assert_eq!(app.sync_view.history.lines().count(), 4);
    crate::tests::screen(&mut app);
    assert!(!app
        .status_targets
        .iter()
        .any(|(_, item)| *item == StatusItem::SyncRetry));
    hub.tick(&mut app, now, Some(Request::Retry), no_start);
}

#[test]
fn retry_ignores_review_authorization_busy_and_disabled_modules_even_when_due() {
    let mut app = App::new_default();
    let now = Instant::now();
    let mut config = Settings::read("[sync]\nenabled=true\ncalendar=true\ntodo=true").unwrap();
    let mut hub = Hub::with_settings(config.clone(), now);
    hub.record(1, Outcome::Failed);
    hub.record(
        2,
        Outcome::Planner(PlannerReport {
            pending: true,
            ..Default::default()
        }),
    );
    hub.tick(&mut app, now, Some(Request::Retry), |_, _, i| {
        assert_eq!(i, 1);
        Err(Outcome::Authorize)
    });
    hub.tick(&mut app, now, Some(Request::Retry), no_start);
    hub.record(2, Outcome::Busy);
    hub.record(1, Outcome::Failed);
    config.modules[1] = false;
    hub.configure(config, now);
    hub.tick(&mut app, now, Some(Request::Retry), no_start);
    assert_eq!(app.sync_view.failed_modules().count(), 0);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn project_displays_forward_requests_once_and_share_sync_status() {
    let mut main = Display::default();
    let mut window = Display {
        reload: true,
        ..Display::default()
    };
    window.request(Request::All);
    assert!(!window.follow(&mut main));
    assert!(main.reload && main.request.take() == Some(Request::All));
    main.progress = Some((1, 3));
    main.history = "Mail".into();
    assert!(window.follow(&mut main));
    assert!(main.request.is_none());
    assert_eq!(window.progress, main.progress);
    assert_eq!(window.history, main.history);
    assert!(!window.follow(&mut main));
}

#[test]
fn center_only_starts_the_selected_module_and_preserves_pending_receipts() {
    let mut app = App::new_default();
    let now = Instant::now();
    let mut hub = Hub::with_settings(
        Settings::read("[sync]\nmail=true\ncalendar=true\ntodo=true\n").unwrap(),
        now,
    );
    let (tx, rx) = mpsc::channel();
    let mut reply = Some(rx);
    hub.tick(&mut app, now, Some(Request::One(1)), |_, _, i| {
        assert_eq!(i, 1);
        Ok(Job::Graph(reply.take().unwrap(), Arc::default()))
    });
    assert!(app.sync_view.states[1].running);
    app.sync_view.request(Request::One(1));
    assert!(app.sync_view.request.is_none());
    let outcome = Outcome::Planner(PlannerReport {
        pending: true,
        ..Default::default()
    });
    tx.send(outcome).unwrap();
    hub.tick(&mut app, now, None, no_start);
    assert!(!app.sync_view.states[1].running);
    assert!(app.sync_view.states[1]
        .last
        .is_some_and(|(_, o)| o == outcome));
    assert!(app.sync_view.states[0].last.is_none());
    hub.config.modules[1] = false;
    hub.tick(&mut app, now, Some(Request::One(1)), no_start);
}

#[test]
fn opening_center_does_not_select_or_run_sync_and_esc_returns_to_the_pane() {
    use crossterm::event::KeyCode;
    let mut app = App::new_default();
    let focused = app.focused_id();
    app.execute("sync.center", vec![]).unwrap();
    let screen = crate::tests::screen(&mut app);
    assert!(screen.contains(tr("Sync center")));
    app.handle_key(KeyCode::Down.into());
    app.handle_key(KeyCode::F(5).into());
    assert!(app.sync_view.request.is_none());
    app.handle_key(KeyCode::Esc.into());
    assert!(matches!(app.mode, crate::modes::Mode::Normal));
    assert_eq!(app.focused_id(), focused);
}

#[test]
fn history_is_shared_across_ticks_and_replaced_only_after_receipts() {
    let mut app = App::new_default();
    let now = Instant::now();
    let mut hub = Hub::with_settings(Settings::read("[sync]\ncalendar=true").unwrap(), now);
    for _ in 0..55 {
        hub.record(1, Outcome::Failed);
    }
    hub.tick(&mut app, now, None, no_start);
    let previous = app.sync_view.history.clone();
    assert_eq!(previous.lines().count(), 50);
    assert!(!hub.tick(&mut app, now, None, no_start));
    assert!(Arc::ptr_eq(&previous, &app.sync_view.history));
    hub.record(1, Outcome::Synced);
    assert!(hub.tick(&mut app, now, None, no_start));
    assert!(!Arc::ptr_eq(&previous, &app.sync_view.history));
    assert!(app
        .sync_view
        .history
        .lines()
        .next()
        .unwrap()
        .contains(tr("Synced")));
    assert_eq!(app.sync_view.history.lines().count(), 50);
}

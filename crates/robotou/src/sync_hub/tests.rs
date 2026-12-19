use super::*;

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
    assert!(std::mem::take(&mut app.sync_view.now));
    app.run_status_item(crate::statusbar::StatusItem::Sync, (0, 0));
    assert!(app.sync_view.now);
}

#[test]
fn a_manual_run_reports_each_result_once_and_scheduled_runs_stay_quiet() {
    let mut hub = Hub::with_settings(Settings::default(), Instant::now());
    hub.record(0, Outcome::Synced);
    assert!(hub.take_report().is_none());
    hub.manual_results = Some([None; 3]);
    hub.record(1, Outcome::Synced);
    hub.record(2, Outcome::Failed);
    let summary = hub.take_report().unwrap();
    assert!(summary.contains(tr("Calendar")) && summary.contains(tr("Synced")));
    assert!(summary.contains(tr("Microsoft To Do")) && summary.contains("Alt+S"));
    assert!(hub.take_report().is_none());
}

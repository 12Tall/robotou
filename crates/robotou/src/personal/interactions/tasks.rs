use super::*;

fn keys(p: &mut Planner<Tasks>, codes: &[KeyCode]) -> Result<()> {
    for &code in codes {
        p.apply(code)?;
    }
    Ok(())
}

#[test]
fn independent_alarm_picker_shows_current_value_and_can_cancel_it() -> Result<()> {
    use robotou_core::i18n::{with_lang, Lang};
    for lang in Lang::ALL {
        with_lang(lang, || -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
            let db = open(tmp.path(), Tasks::SCHEMA)?;
            p.board.save(&db, None, "Call")?;
            db.execute("INSERT INTO task_timing(task_id) VALUES(1)", [])?;
            db.execute("INSERT INTO task_alarm VALUES(1,1800000000)", [])?;
            p.refresh();
            let open_alert = [
                KeyCode::Char('t'),
                KeyCode::Tab,
                KeyCode::Tab,
                KeyCode::Tab,
                KeyCode::F(2),
            ];
            keys(&mut p, &open_alert)?;
            let buf = paint(&mut p, 35, 12);
            let text: String = buf.content.iter().map(|c| c.symbol()).collect();
            assert!(text.contains("› @2027-"), "{text}");
            // The second cell of a full-width character is blank.
            let label = if lang == Lang::En {
                "Reminder"
            } else {
                "提醒"
            };
            assert!(text.replace(' ', "").contains(label), "{text}");
            keys(&mut p, &[KeyCode::Down, KeyCode::Enter, KeyCode::Esc])?;
            assert!(p.rows[0].label.contains("⏰"));
            keys(&mut p, &open_alert)?;
            p.apply(KeyCode::Down)?;
            paint(&mut p, 35, 12);
            let (rect, _) = p
                .hits
                .iter()
                .find(|(_, hit)| matches!(hit, view::Hit::Pick(Pick::Option(0))))
                .unwrap();
            p.handle_mouse(click(rect.x, rect.y), &mut Ctx::new());
            p.apply(KeyCode::Enter)?;
            assert!(!p.rows[0].label.contains("⏰"));
            keys(&mut p, &open_alert[..4])?;
            for c in "@2027-05-10 09:00".chars() {
                p.apply(KeyCode::Char(c))?;
            }
            p.apply(KeyCode::Enter)?;
            assert!(p.rows[0].label.contains("2027-05-10 09:00"));
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn timing_pickers_and_completion_preserve_legacy_quick_entry() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    let mut ctx = Ctx::new();
    p.apply(KeyCode::Char('n'))?;
    p.popup_paste("晨练 | 2028-02-29 | 1 | #跑步", &mut ctx);
    keys(&mut p, &[KeyCode::Enter, KeyCode::Char('t')])?;
    assert!(p.wants_esc());
    // Date stays as entered; choose 10:15, yearly and at due time.
    keys(&mut p, &[KeyCode::Tab, KeyCode::F(2), KeyCode::Up])?;
    paint(&mut p, 35, 12);
    p.handle_mouse(click(19, 1), &mut ctx);
    keys(
        &mut p,
        &[
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::F(2),
            KeyCode::Up,
            KeyCode::Enter,
            KeyCode::Tab,
            KeyCode::F(2),
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Enter,
        ],
    )?;
    assert!(
        p.rows[0].label.contains("10:15") && p.rows[0].label.contains("↻"),
        "{}",
        p.rows[0].label
    );
    assert_eq!(p.rows[0].draft, "晨练 | 2028-02-29 | 1 | #跑步");
    keys(&mut p, &[KeyCode::Char('z'), KeyCode::Esc, KeyCode::Esc])?;
    assert!(!p.wants_esc());
    p.apply(KeyCode::Char('D'))?;
    assert_eq!(p.rows.len(), 1);
    assert!(p.rows[0].label.contains("2032-02-29 10:15"));
    keys(
        &mut p,
        &[KeyCode::Char('4'), KeyCode::Char('D'), KeyCode::Char('1')],
    )?;
    assert_eq!(p.rows.len(), 2);
    p.apply(KeyCode::Char('D'))?;
    assert_eq!(p.rows.len(), 1);
    Ok(())
}

#[test]
fn calendar_uses_task_store_and_rechecks_consent_and_revision_before_writing() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let toggle = |on| crate::addons::set_runtime_enabled("todo", on).map_err(anyhow::Error::msg);
    let mut ctx = Ctx::new();
    let todo = tmp.path().join("todo");
    let mut p = Planner::<Calendar>::new(Some(tmp.path().join("calendar")));
    let date = "2027-01-14".parse()?;
    p.board.focus_date(date);
    p.board
        .save(p.db.as_ref().unwrap(), None, "2027-01-14 10:00 | meeting")?;
    toggle(false)?;
    p.refresh();
    p.input(KeyCode::Char('+').into());
    assert!(!p.wants_esc() && !todo.exists());
    toggle(true)?;
    p.apply(KeyCode::Char('+'))?;
    p.popup_paste("备忘", &mut ctx);
    p.apply(KeyCode::Enter)?;
    let task = open(&todo, Tasks::SCHEMA)?;
    let board = Tasks::default();
    assert!(board.rows(&task, &todo)?[0]
        .draft
        .starts_with("备忘 | 2027-01-14"));
    let select = |p: &mut Planner<Calendar>| {
        p.select(
            p.rows
                .iter()
                .position(|r| r.label.contains("备忘"))
                .unwrap(),
        );
    };
    select(&mut p);
    p.apply(KeyCode::Enter)?;
    p.popup_paste("录", &mut ctx);
    toggle(false)?;
    assert!(p.apply(KeyCode::Enter).is_err());
    assert!(!board.rows(&task, &todo)?[0].label.contains("备忘录"));
    toggle(true)?;
    p.apply(KeyCode::Enter)?;
    assert!(board.rows(&task, &todo)?[0].label.contains("备忘录"));
    select(&mut p);
    p.apply(KeyCode::Delete)?;
    assert!(!p.wants_esc());
    let key = board.rows(&task, &todo)?[0].key;
    board.save(&task, key, "备忘录改 | 2027-01-14")?;
    assert!(p.apply(KeyCode::Char('D')).is_err());
    p.refresh();
    select(&mut p);
    p.apply(KeyCode::Char('D'))?;
    assert!(board.rows(&task, &todo)?.is_empty());
    assert!(p
        .rows
        .iter()
        .any(|r| r.label.contains("meeting") && r.key.unwrap().1 == 1));
    toggle(false)?;
    Ok(())
}

#[test]
fn details_on_legacy_tasks_survive_edits_reopen_and_picker_reuse() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = Some(tmp.path().to_owned());
    let old = Connection::open(tmp.path().join("local.sqlite3"))?;
    old.execute_batch("CREATE TABLE tasks(id INTEGER PRIMARY KEY AUTOINCREMENT,revision INTEGER NOT NULL DEFAULT 1,title TEXT NOT NULL,due TEXT,priority INTEGER NOT NULL,tags TEXT NOT NULL,done INTEGER NOT NULL DEFAULT 0);
        INSERT INTO tasks(title,priority,tags) VALUES ('买菜',2,'#家'),('面包',2,'');")?;
    drop(old);
    let mut p = Planner::<Tasks>::new(root.clone());
    p.apply(KeyCode::Char('d'))?;
    p.popup_paste("购物 | 带环保袋", &mut Ctx::new());
    keys(
        &mut p,
        &[
            KeyCode::Enter,
            KeyCode::Down,
            KeyCode::Char('d'),
            KeyCode::F(2),
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Enter,
        ],
    )?;
    assert!(p.rows.iter().all(|r| r.label.contains("购物")));
    keys(
        &mut p,
        &[
            KeyCode::Up,
            KeyCode::Enter,
            KeyCode::Char('！'),
            KeyCode::Enter,
        ],
    )?;
    drop(p);
    let mut p = Planner::<Tasks>::new(root);
    p.apply(KeyCode::Char('f'))?;
    p.popup_paste("环保", &mut Ctx::new());
    p.apply(KeyCode::Enter)?;
    assert_eq!(p.rows.len(), 1);
    assert!(p.rows[0].label.contains("买菜！"));
    assert!(p.rows[0].label.contains("#家"));
    assert!(p.rows[0].label.contains("带环保袋"));
    Ok(())
}

#[test]
fn follow_new_task_through_sorting_before_opening_details() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    for title in ["早 | 2027-01-02", "晚 | 2027-02-02"] {
        p.apply(KeyCode::Char('n'))?;
        p.popup_paste(title, &mut Ctx::new());
        p.apply(KeyCode::Enter)?;
    }
    assert!(p.rows[p.selected].label.contains('晚'));
    p.apply(KeyCode::Char('d'))?;
    p.popup_paste("家庭 | 记得带伞", &mut Ctx::new());
    p.apply(KeyCode::Enter)?;
    p.apply(KeyCode::Char('g'))?;
    assert!(p.rows[p.selected].label.contains("带伞"));
    Ok(())
}

#[test]
fn mouse_marks_only_filtered_tasks_and_does_not_overwrite_stale_details() -> Result<()> {
    use robotou_core::i18n::{with_lang, Lang};
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    let other = open(tmp.path(), Tasks::SCHEMA)?;
    for title in ["购买牛奶", "购买咖啡", "付款"] {
        p.board.save(&other, None, title)?;
    }
    p.refresh();
    with_lang(Lang::ZhCn, || -> Result<()> {
        let mut ctx = Ctx::new();
        p.apply(KeyCode::Char('f'))?;
        p.popup_paste("购买", &mut ctx);
        p.apply(KeyCode::Enter)?;
        paint(&mut p, 35, 12);
        p.handle_mouse(click(0, 3), &mut ctx);
        let buf = paint(&mut p, 35, 12);
        assert!(buf.content.iter().any(|c| c.symbol() == "选"));
        p.handle_mouse(click(1, 4), &mut ctx);
        paint(&mut p, 35, 12);
        p.handle_mouse(click(1, 2), &mut ctx);
        assert!(p.rows.is_empty());
        keys(
            &mut p,
            &[KeyCode::Char('f'), KeyCode::Enter, KeyCode::Char('d')],
        )?;
        assert_eq!(p.rows.len(), 1);
        other.execute(
            "UPDATE tasks SET revision=revision+1 WHERE title='付款'",
            [],
        )?;
        p.popup_paste("家庭 | 已付款", &mut ctx);
        assert!(p.apply(KeyCode::Enter).is_err());
        assert!(p.wants_esc());
        assert_eq!(
            other.query_row("SELECT COUNT(*) FROM task_info", [], |r| r.get::<_, i64>(0))?,
            0
        );
        Ok(())
    })
}

#[test]
fn children_follow_parent_group_and_prevent_silent_cascade() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    let mut ctx = Ctx::new();
    for title in ["交付", "另一个"] {
        p.apply(KeyCode::Char('n'))?;
        p.popup_paste(title, &mut ctx);
        p.apply(KeyCode::Enter)?;
    }
    p.select(0);
    p.apply(KeyCode::Char('+'))?;
    p.popup_paste("检查 | 2027-01-01", &mut ctx);
    p.apply(KeyCode::Enter)?;
    p.select(
        p.rows
            .iter()
            .position(|r| r.draft.starts_with("交付"))
            .unwrap(),
    );
    p.apply(KeyCode::Char('d'))?;
    p.popup_paste("工作", &mut ctx);
    keys(&mut p, &[KeyCode::Enter, KeyCode::Char('g')])?;
    let i = p
        .rows
        .iter()
        .position(|r| r.draft.starts_with("交付"))
        .unwrap();
    let child = &p.rows[i + 1];
    assert!(child.label.contains("检查") && child.label.contains("工作"));
    p.select(i + 1);
    assert!(p.apply(KeyCode::Char('+')).is_err());
    p.select(i);
    p.apply(KeyCode::Delete)?;
    assert!(p.apply(KeyCode::Char('y')).is_err());
    p.apply(KeyCode::Esc)?;
    p.refresh();
    assert_eq!(p.rows.len(), 3);
    Ok(())
}

#[test]
fn marking_is_cancelable_and_batch_is_atomic_even_if_last_revision_is_stale() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    let other = open(tmp.path(), Tasks::SCHEMA)?;
    for title in ["one", "two", "three"] {
        p.board.save(&other, None, title)?;
    }
    p.refresh();
    keys(
        &mut p,
        &[KeyCode::Char(' '), KeyCode::Down, KeyCode::Char(' ')],
    )?;
    assert!(p.wants_esc());
    p.apply(KeyCode::Esc)?;
    assert!(!p.wants_esc());
    assert_eq!(p.rows.len(), 3);
    p.apply(KeyCode::Char('a'))?;
    other.execute(
        "UPDATE tasks SET revision=revision+1 WHERE title='three'",
        [],
    )?;
    assert!(p.apply(KeyCode::Char('D')).is_err());
    assert_eq!(p.board.rows(&other, tmp.path())?.len(), 3);
    keys(
        &mut p,
        &[
            KeyCode::Esc,
            KeyCode::F(5),
            KeyCode::Esc,
            KeyCode::Char(' '),
            KeyCode::Down,
            KeyCode::Char(' '),
            KeyCode::Char('D'),
        ],
    )?;
    assert_eq!(p.rows.len(), 1);
    p.apply(KeyCode::Char('4'))?;
    assert_eq!(p.rows.len(), 2);
    keys(
        &mut p,
        &[KeyCode::Char('a'), KeyCode::Char('D'), KeyCode::Char('1')],
    )?;
    assert_eq!(p.rows.len(), 3);
    Ok(())
}

#[test]
fn list_shortcuts_do_not_run_the_former_single_letter_actions() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    let db = open(tmp.path(), Tasks::SCHEMA)?;
    p.board.save(&db, None, "Keep")?;
    p.refresh();
    for key in ['a', 'm', 'x', 'f', 'u', 'e', 'r'] {
        p.input(KeyCode::Char(key).into());
        assert!(
            p.marked.is_empty() && p.sync_panel.is_none() && matches!(p.mode, Mode::Browse),
            "{key}"
        );
    }
    p.input(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    assert_eq!(p.marked.len(), 1);
    p.input(KeyCode::Esc.into());
    p.input(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert!(matches!(p.mode, Mode::Filter(_)));
    p.input(KeyCode::Esc.into());
    p.input(KeyCode::F(5).into());
    assert!(p.sync_panel.is_some());
    Ok(())
}

#[test]
fn checkbox_completes_once_after_repaint_and_reopens_from_done() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(home.path().to_owned()));
    for title in ["First", "Second"] {
        p.board.save(p.db.as_ref().unwrap(), None, title)?;
    }
    p.refresh();
    let mut ctx = Ctx::new();
    let buf = paint(&mut p, 34, 10);
    let hit = checkbox(&p);
    assert_eq!(buf[(9 + hit.x, 5 + hit.y)].symbol(), "□");
    let first = p.rows[0].key.unwrap().0;
    assert_eq!(p.handle_mouse(click(hit.x, hit.y), &mut ctx), Handled::Yes);
    assert_eq!(p.rows.len(), 1);
    assert_ne!(p.rows[0].key.unwrap().0, first);
    paint(&mut p, 34, 10);
    ctx.set_double_click(true);
    p.handle_mouse(click(hit.x, hit.y), &mut ctx);
    assert_eq!(p.rows.len(), 1);
    assert!(matches!(p.mode, Mode::Browse));
    ctx.set_double_click(false);
    p.apply(KeyCode::Char('4'))?;
    let buf = paint(&mut p, 80, 12);
    let hit = checkbox(&p);
    assert_eq!(buf[(9 + hit.x, 5 + hit.y)].symbol(), "☑");
    assert_eq!(p.rows[0].key.unwrap().0, first);
    p.last_check = None;
    p.handle_mouse(click(hit.x, hit.y), &mut ctx);
    assert!(p.rows.is_empty());
    p.apply(KeyCode::Char('1'))?;
    assert_eq!(p.rows.len(), 2);
    Ok(())
}

fn checkbox<B: Board>(p: &Planner<B>) -> Rect {
    p.hits
        .iter()
        .find_map(|(rect, hit)| matches!(hit, view::Hit::Complete(..)).then_some(*rect))
        .expect("clickable task checkbox")
}

#[test]
fn linked_checkboxes_match_calendar_glyphs_and_reject_stale_writes() -> Result<()> {
    let home = tempfile::tempdir()?;
    crate::addons::set_runtime_enabled("todo", true).unwrap();
    let path = home.path().join("todo");
    let db = open(&path, Tasks::SCHEMA)?;
    let tasks = Tasks::default();
    let today = Local::now().date_naive();
    tasks.save(&db, None, &format!("Read | {today}"))?;
    let mut p = Planner::<Calendar>::new(Some(home.path().join("calendar")));
    let mut ctx = Ctx::new();
    for (view, width) in [('1', 130), ('1', 70), ('2', 78), ('3', 36), ('4', 50)] {
        p.apply(KeyCode::Char(view))?;
        let buf = paint(&mut p, width, 32);
        let checks: Vec<_> = p
            .hits
            .iter()
            .filter(|(_, hit)| matches!(hit, view::Hit::Complete(..)))
            .collect();
        assert_eq!(checks.len(), if view == '1' { 2 } else { 1 }, "view {view}");
        for (hit, _) in checks {
            assert_eq!(buf[(9 + hit.x, 5 + hit.y)].symbol(), "□", "view {view}");
        }
    }
    let hit = checkbox(&p);
    tasks.save(
        &db,
        tasks.rows(&db, &path)?[0].key,
        &format!("Updated | {today}"),
    )?;
    p.handle_mouse(click(hit.x, hit.y), &mut ctx);
    assert!(!p.message.is_empty());
    assert_eq!(tasks.rows(&db, &path)?.len(), 1);
    p.refresh();
    p.last_check = None;
    paint(&mut p, 50, 32);
    let hit = checkbox(&p);
    p.handle_mouse(click(hit.x, hit.y), &mut ctx);
    assert!(tasks.rows(&db, &path)?.is_empty());
    Ok(())
}

#[test]
fn sibling_view_uses_the_existing_command_and_respects_disabled_and_popup_modes() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(home.path().join("calendar")));
    let mut ctx = Ctx::new();
    crate::addons::set_runtime_enabled("todo", true).unwrap();
    paint(&mut p, 24, 12);
    let target = p
        .hits
        .iter()
        .find(|(_, h)| matches!(h, view::Hit::Sibling))
        .unwrap()
        .0;
    assert!(target.right() <= 24);
    assert!(Pane::menu(&p)
        .iter()
        .any(|item| item.command.as_str() == "todo.open"));
    p.handle_mouse(click(target.x + 2, target.y), &mut ctx);
    assert!(
        matches!(&ctx.take_requests()[..],[robotou_core::Request::Run{command,..}] if command.as_str()=="todo.open")
    );
    crate::addons::set_runtime_enabled("todo", false).unwrap();
    p.handle_mouse(click(target.x + 2, target.y), &mut ctx);
    assert!(ctx.take_requests().is_empty());
    assert!(p.sibling().is_none());
    crate::addons::set_runtime_enabled("todo", true).unwrap();
    p.day_popup = true;
    paint(&mut p, 60, 16);
    assert!(!p
        .hits
        .iter()
        .any(|(_, h)| matches!(h, view::Hit::Sibling | view::Hit::Complete(..))));
    Ok(())
}

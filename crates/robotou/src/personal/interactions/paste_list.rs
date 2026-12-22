use super::*;
use robotou_core::i18n::{with_lang, Lang};

fn save() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)
}

#[test]
fn app_paste_replaces_a_preview_and_stale_rows_cannot_be_saved() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut app = crate::app::App::new_default();
    crate::addons::set_runtime_enabled("todo", true).unwrap();
    let id = app.ws.alloc_pane_id();
    app.panes.insert(
        id,
        Box::new(Planner::<Tasks>::new(Some(tmp.path().to_owned()))),
    );
    app.execute("todo.open", vec![])?;
    assert_eq!(app.focused_id(), id);
    let db = open(tmp.path(), Tasks::SCHEMA)?;
    app.handle_paste("first\nsecond");
    assert!(app.panes[&id].wants_esc());
    app.handle_paste("invalid | bad-date");
    assert!(!app.panes[&id].wants_esc());
    assert!(Tasks::default().rows(&db, tmp.path())?.is_empty());
    app.handle_paste("first\nsecond");
    app.handle_paste("replacement");
    app.handle_key(save());
    let rows = Tasks::default().rows(&db, tmp.path())?;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].draft.starts_with("replacement |"));
    Ok(())
}

fn screen(p: &mut dyn Pane, width: u16, height: u16) -> String {
    paint(p, width, height)
        .content
        .iter()
        .map(|c| c.symbol())
        .collect::<String>()
        .replace(' ', "")
}

#[test]
fn paste_from_tomorrow_previews_in_both_languages_and_saves_exactly_once() -> Result<()> {
    for lang in Lang::ALL {
        with_lang(lang, || -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
            let mut ctx = Ctx::new();
            p.apply(KeyCode::Char('5'))?;
            let date = Local::now().date_naive().succ_opt().unwrap();
            p.popup_paste("订票\r\n\r\n办公 | 2028-02-29 | 1 | #工作\r\n", &mut ctx);
            let view = screen(&mut p, 60, 10);
            assert!(view.contains(&format!("{}(2)", tr("New tasks").replace(' ', ""))));
            assert!(view.contains(&format!("订票|{date}")));
            assert!(view.contains("办公|2028-02-29|1|#工作"));
            p.popup_key(KeyCode::Enter.into(), &mut ctx);
            let mut repeated = save();
            repeated.kind = KeyEventKind::Repeat;
            p.popup_key(repeated, &mut ctx);
            assert!(p.board.rows(p.db.as_ref().unwrap(), tmp.path())?.is_empty());
            assert!(p.run_command("todo.new", &[], &mut ctx));
            assert!(matches!(p.mode, Mode::Paste(_)));
            p.popup_key(save(), &mut ctx);
            assert!(matches!(p.mode, Mode::Browse));
            assert!(p
                .rows
                .iter()
                .any(|row| row.draft == format!("订票 | {date} | 2 | ")));
            p.apply(KeyCode::Char('1'))?;
            assert_eq!(p.rows.len(), 2);
            assert!(p
                .rows
                .iter()
                .any(|r| r.draft == "办公 | 2028-02-29 | 1 | #工作"));
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn paste_scroll_and_cancel_restore_the_prepared_form_and_ignore_busy_drafts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    let mut ctx = Ctx::new();
    p.apply(KeyCode::Char('2'))?;
    p.apply(KeyCode::Char('n'))?;
    let list = "标题一\n标题二\n标题三\n标题四\n最后一行";
    p.popup_paste(list, &mut ctx);
    paint(&mut p, 26, 2);
    assert!(p.hits.is_empty());
    assert!(!screen(&mut p, 26, 4).contains("最后一行"));
    p.input(KeyCode::End.into());
    assert!(screen(&mut p, 26, 4).contains("最后一行"));
    p.input(KeyCode::Esc.into());
    assert!(
        matches!(&p.mode, Mode::Edit(None,d) if d.left.is_empty() && d.suggested_due.is_some())
    );
    p.popup_paste("不要覆盖\r\n", &mut ctx);
    p.popup_paste(list, &mut ctx);
    assert!(matches!(&p.mode, Mode::Edit(None,d) if d.left == "不要覆盖"));
    assert!(!p.message.is_empty());
    p.apply(KeyCode::Esc)?;
    assert!(p.board.rows(p.db.as_ref().unwrap(), tmp.path())?.is_empty());
    Ok(())
}

#[test]
fn invalid_clock_is_reported_and_date_time_and_full_specs_survive_mouse_save() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    let mut ctx = Ctx::new();
    p.board.focus_date("2028-02-29".parse()?);
    p.refresh();
    p.popup_paste("09:30 例会\n\n25:00 错误", &mut ctx);
    assert!(matches!(p.mode, Mode::Browse) && p.message.contains('3'));
    p.popup_paste("09:30 例会\n14:05|面试\n2028-03-01 | 出差", &mut ctx);
    let view = screen(&mut p, 60, 10);
    assert!(view.contains("2028-02-2909:30|例会"));
    assert!(view.contains("2028-02-2914:05|面试"));
    assert!(view.contains("2028-03-01|出差"));
    let (rect, _) = *p
        .hits
        .iter()
        .find(|(_, hit)| matches!(hit, view::Hit::Dialog(KeyCode::Enter)))
        .unwrap();
    p.handle_mouse(click(rect.x, rect.y), &mut ctx);
    p.handle_mouse(click(rect.x, rect.y), &mut ctx);
    let db = p.db.as_ref().unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM events", [], |r| r.get::<_, i64>(0))?,
        3
    );
    assert!(p
        .rows
        .iter()
        .any(|r| r.draft.starts_with("2028-02-29 14:05") && r.draft.contains("面试")));
    Ok(())
}

#[test]
fn storage_failure_rolls_back_all_rows_and_retry_keeps_the_same_preview() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    p.db.as_ref().unwrap().execute_batch(
        "CREATE TEMP TRIGGER fail_second BEFORE INSERT ON tasks
        WHEN NEW.title='second' BEGIN SELECT RAISE(ABORT,'simulated failure'); END;",
    )?;
    p.popup_paste("first\nsecond", &mut Ctx::new());
    p.input(save());
    assert!(matches!(p.mode, Mode::Paste(_)) && p.message.contains("simulated failure"));
    assert!(p.board.rows(p.db.as_ref().unwrap(), tmp.path())?.is_empty());
    p.db.as_ref()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_second")?;
    p.input(save());
    assert_eq!(p.rows.len(), 2);
    Ok(())
}

#[test]
fn linked_paste_rechecks_consent_and_only_inserts_in_todo() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().join("calendar")));
    let toggle = |on| crate::addons::set_runtime_enabled("todo", on).map_err(anyhow::Error::msg);
    toggle(true)?;
    let date = p.rows[p.selected].date.unwrap();
    p.apply(KeyCode::Char('+'))?;
    p.popup_paste("办理\n跟进", &mut Ctx::new());
    toggle(false)?;
    p.input(save());
    assert!(matches!(p.mode, Mode::Paste(_)));
    let todo = tmp.path().join("todo");
    assert!(!todo.exists());
    toggle(true)?;
    p.input(save());
    let db = open(&todo, Tasks::SCHEMA)?;
    let rows = Tasks::default().rows(&db, &todo)?;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.draft.contains(&date.to_string())));
    assert!(p.rows.iter().all(|r| r.key.is_none()));
    Ok(())
}

#[test]
fn invalid_or_oversize_lists_never_stage_a_partial_import() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    for text in [
        "first\nsecond | bad-date".into(),
        "a\n".repeat(101),
        "a".repeat(2049),
        format!("{}\n", "a".repeat(1024)).repeat(49),
    ] {
        p.popup_paste(&text, &mut Ctx::new());
        assert!(matches!(p.mode, Mode::Browse) && !p.message.is_empty());
    }
    assert!(p.board.rows(p.db.as_ref().unwrap(), tmp.path())?.is_empty());
    Ok(())
}

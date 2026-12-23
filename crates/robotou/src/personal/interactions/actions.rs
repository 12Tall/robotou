use super::*;
use robotou_core::i18n::{with_lang, Lang};

#[test]
fn uniform_sync_button_and_form_keys() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(temp.path().join("calendar")));
    paint(&mut p, 35, 12);
    tap(&mut p, KeyCode::F(5));
    assert!(p.wants_esc());
    assert_eq!(
        p.popup_key(KeyCode::Esc.into(), &mut Ctx::new()),
        Handled::Yes
    );
    assert!(!p.wants_esc());
    p.apply(KeyCode::Char('n'))?;
    p.input(KeyCode::BackTab.into());
    p.input(KeyCode::Char(' ').into());
    assert!(p.picker.is_some());
    p.input(KeyCode::Esc.into());
    assert!(matches!(p.mode, Mode::Edit(..)));
    let mut todo = Planner::<Tasks>::new(Some(temp.path().join("todo")));
    assert!(todo.toolbar(100).iter().any(|(_, s)| s.contains("Sync")));
    todo.apply(KeyCode::F(5))?;
    assert!(todo.sync_panel.is_some());
    todo.close_sync();
    todo.apply(KeyCode::Char('n'))?;
    for c in "two words".chars() {
        todo.input(KeyCode::Char(c).into());
    }
    assert_eq!(
        todo.popup_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            &mut Ctx::new()
        ),
        Handled::Yes
    );
    assert!(matches!(todo.mode, Mode::Browse));
    assert!(todo.rows.iter().any(|r| r.label.contains("two words")));
    Ok(())
}

fn tap<B: Board>(p: &mut Planner<B>, key: KeyCode) {
    let r = p
        .hits
        .iter()
        .find_map(|(r, h)| match h {
            view::Hit::Key(k) | view::Hit::Dialog(k) if *k == key => Some(*r),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no control for {key:?}"));
    assert_eq!(
        p.handle_mouse(click(r.right() - 1, r.y), &mut Ctx::new()),
        Handled::Yes
    );
}

#[test]
fn short_toolbars_show_named_actions_and_mouse_opens_the_same_form() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut todo = Planner::<Tasks>::new(Some(home.path().join("todo")));
    let mut calendar = Planner::<Calendar>::new(Some(home.path().join("calendar")));
    todo.board.save(todo.db.as_ref().unwrap(), None, "Finish")?;
    todo.refresh();
    for (lang, new, more) in [(Lang::En, "New", "More"), (Lang::ZhCn, "新建", "更多")] {
        with_lang(lang, || {
            for w in [24, 35, 84] {
                let screen = paint(&mut todo, w, 12);
                let toolbar: String = (9..9 + w)
                    .map(|x| screen[(x, 7)].symbol())
                    .filter(|s| *s != " ")
                    .collect();
                assert!(
                    toolbar.contains(&new.replace(' ', ""))
                        && toolbar.contains(&more.replace(' ', "")),
                    "{toolbar}"
                );
                tap(&mut todo, KeyCode::Char('o'));
                paint(&mut todo, w, 12);
                tap(&mut todo, KeyCode::Char('t'));
                assert!(
                    matches!(&todo.mode, Mode::Edit(_,draft) if matches!(draft.form,Form::Timing))
                );
                todo.input(KeyCode::Esc.into());
            }
            paint(&mut calendar, 35, 12);
            tap(&mut calendar, KeyCode::Char('o'));
            paint(&mut calendar, 35, 12);
            tap(&mut calendar, KeyCode::Char('a'));
            assert!(matches!(&calendar.mode,Mode::Edit(None,d) if !d.left.contains("09:00")));
            calendar.input(KeyCode::Esc.into());
        });
    }
    Ok(())
}

#[test]
fn menu_scroll_and_escape_do_not_move_or_edit_the_underlying_list() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(home.path().to_owned()));
    for task in ["First", "Second"] {
        p.board.save(p.db.as_ref().unwrap(), None, task)?;
    }
    p.refresh();
    p.apply(KeyCode::Down)?;
    let old = p.rows[p.selected].key.unwrap().0;
    assert_eq!(p.input(KeyCode::Char('o').into()), Handled::No);
    assert!(p.run_command("planner.more", &[], &mut Ctx::new()));
    assert!(p.wants_esc());
    paint(&mut p, 24, 5);
    p.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            ..click(2, 1)
        },
        &mut Ctx::new(),
    );
    p.input(KeyCode::End.into());
    paint(&mut p, 24, 5);
    tap(&mut p, KeyCode::Esc);
    assert!(!p.wants_esc());
    assert_eq!(p.rows[p.selected].key.unwrap().0, old);
    p.apply(KeyCode::Char('o'))?;
    p.apply(KeyCode::End)?;
    paint(&mut p, 24, 5);
    tap(&mut p, KeyCode::Char('7'));
    assert_eq!(p.board.view(), 6);
    assert!(!p.wants_esc());
    p.apply(KeyCode::Char('1'))?;
    assert_eq!(p.rows.len(), 2);
    Ok(())
}

#[test]
fn actions_respect_delete_confirmation_batch_lock_and_literal_form_keys() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(home.path().to_owned()));
    p.board.save(p.db.as_ref().unwrap(), None, "Stay")?;
    p.refresh();
    for key in [KeyCode::Char('o'), KeyCode::Delete] {
        p.apply(key)?;
    }
    assert!(matches!(p.mode, Mode::Delete(_)));
    p.apply(KeyCode::Esc)?;
    p.apply(KeyCode::Char(' '))?;
    p.apply(KeyCode::Char('o'))?;
    p.apply(KeyCode::Delete)?;
    assert!(matches!(p.mode, Mode::Browse));
    assert_eq!(p.marked.len(), 1);
    p.apply(KeyCode::Esc)?;
    for key in [
        KeyCode::Char('o'),
        KeyCode::Home,
        KeyCode::Enter,
        KeyCode::Char('o'),
    ] {
        p.apply(key)?;
    }
    assert!(matches!(&p.mode,Mode::Edit(None,d) if d.left=="o"));
    assert_eq!(p.rows.len(), 1);
    Ok(())
}

#[test]
fn completed_tasks_say_reopen_including_batch_and_menu() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(home.path().to_owned()));
    p.board.save(p.db.as_ref().unwrap(), None, "Finished")?;
    p.refresh();
    p.apply(KeyCode::Char('D'))?;
    p.apply(KeyCode::Char('4'))?;
    for (lang, title) in [(Lang::En, "Reopen"), (Lang::ZhCn, "重开")] {
        with_lang(lang, || -> Result<()> {
            for code in ['o', ' '] {
                p.apply(KeyCode::Char(code))?;
                let buf = paint(&mut p, 35, 10);
                let text: String = buf
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .filter(|s| *s != " ")
                    .collect();
                if code == 'o' {
                    assert!(!p
                        .hits
                        .iter()
                        .any(|(_, h)| matches!(h, view::Hit::Dialog(KeyCode::Char('t' | 'z')))));
                }
                assert!(text.contains(title), "{text}");
                p.apply(KeyCode::Esc)?;
            }
            Ok(())
        })?;
    }
    assert_eq!(p.rows.len(), 1);
    Ok(())
}

#[test]
fn calendar_menu_never_deletes_linked_tasks_or_bypasses_revoked_consent() -> Result<()> {
    let home = tempfile::tempdir()?;
    let toggle = |on| crate::addons::set_runtime_enabled("todo", on).map_err(anyhow::Error::msg);
    let db = open(&home.path().join("todo"), Tasks::SCHEMA)?;
    Tasks::default().save(&db, None, "Due | 2028-04-01")?;
    toggle(true)?;
    let mut p = Planner::<Calendar>::new(Some(home.path().join("calendar")));
    p.board.focus_date("2028-04-01".parse()?);
    p.refresh();
    assert!(matches!(
        p.rows[p.selected].schedule,
        Some(Schedule::Due(Some(_)))
    ));
    p.apply(KeyCode::Char('o'))?;
    paint(&mut p, 35, 22);
    assert!(p.wants_esc());
    assert!(!p
        .hits
        .iter()
        .any(|(_, h)| matches!(h, view::Hit::Dialog(KeyCode::Delete))));
    toggle(false)?;
    tap(&mut p, KeyCode::Char('D'));
    assert!(!p.message.is_empty());
    assert_eq!(
        db.query_row("SELECT count(*) FROM tasks WHERE NOT done", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    Ok(())
}

#[test]
fn task_result_header_links_to_completed_and_open_even_in_narrow_windows() -> Result<()> {
    for lang in [Lang::En, Lang::ZhCn] {
        with_lang(lang, || -> Result<()> {
            let home = tempfile::tempdir()?;
            let mut p = Planner::<Tasks>::new(Some(home.path().to_owned()));
            for task in ["First", "Second"] {
                p.board.save(p.db.as_ref().unwrap(), None, task)?;
            }
            p.refresh();
            p.apply(KeyCode::Char('a'))?;
            p.apply(KeyCode::Char('D'))?;
            assert_eq!(p.toggled_tasks, 2);
            let buf = paint(&mut p, 24, 10);
            let text = buf
                .content
                .iter()
                .take(24)
                .map(|c| c.symbol())
                .collect::<String>();
            assert!(text.contains('2') && text.contains('4'), "{text}");
            assert!(p.rows.is_empty());
            tap(&mut p, KeyCode::Char('4'));
            assert_eq!(p.rows.len(), 2);
            assert_eq!(p.toggled_tasks, 0);
            p.apply(KeyCode::Char('D'))?;
            assert_eq!(p.toggled_tasks, 1);
            paint(&mut p, 80, 10);
            tap(&mut p, KeyCode::Char('1'));
            assert_eq!(p.rows.len(), 1);
            assert_eq!(p.toggled_tasks, 0);
            Ok(())
        })?;
    }
    Ok(())
}

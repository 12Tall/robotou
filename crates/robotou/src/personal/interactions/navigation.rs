use super::*;
use robotou_core::i18n::{with_lang, Lang};

#[test]
fn event_focus_follows_rendered_rows_without_reordering_the_stored_spec() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    let day = p.rows[p.selected].date.unwrap();
    p.input(KeyCode::Char('n').into());
    p.popup_paste("计划", &mut Ctx::new());
    paint(&mut p, 70, 16);
    let fields: Vec<_> = p
        .hits
        .iter()
        .filter_map(|(_, hit)| match hit {
            view::Hit::Field(i) => Some(*i),
            _ => None,
        })
        .collect();
    assert_eq!(fields, [1, 0, 4, 2, 3, 5]);
    for forward in [KeyCode::Tab, KeyCode::Down] {
        for &index in &fields {
            assert!(matches!(&p.mode, Mode::Edit(None,d) if d.field()==index));
            paint(&mut p, 35, 5);
            assert!(p
                .hits
                .iter()
                .any(|(r, h)| r.y < 4 && matches!(h,view::Hit::Field(i) if *i==index)));
            assert!(p
                .hits
                .iter()
                .any(|(r, h)| r.y == 4 && matches!(h, view::Hit::Dialog(KeyCode::Enter))));
            p.input(forward.into());
        }
    }
    for reverse in [
        KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
        KeyCode::BackTab.into(),
        KeyCode::Up.into(),
    ] {
        for &index in fields.iter().rev() {
            p.input(reverse);
            assert!(matches!(&p.mode, Mode::Edit(None,d) if d.field()==index));
        }
    }
    p.input(KeyCode::Enter.into());
    let index = p.rows.iter().position(|row| row.key.is_some()).unwrap();
    assert!(p.rows[index].draft.starts_with(&format!("{day} 09:00")));
    p.select(index);
    p.input(KeyCode::Enter.into());
    assert!(matches!(&p.mode,Mode::Edit(Some(_),d) if d.field()==1 && d.left.ends_with("计划")));
    Ok(())
}

#[test]
fn tag_completion_accepts_without_saving_and_escape_unwinds_one_layer() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    p.board
        .save(p.db.as_ref().unwrap(), None, "old ||| #出差 #采购")?;
    p.refresh();
    let mut ctx = Ctx::new();
    p.input(KeyCode::Char('n').into());
    p.popup_paste("新建", &mut ctx);
    p.input(KeyCode::BackTab.into());
    p.input(KeyCode::Char('#').into());
    p.popup_paste("出", &mut ctx);
    assert!(p.suggestions.is_open());
    p.input(KeyCode::Esc.into());
    assert!(!p.suggestions.is_open());
    assert!(matches!(&p.mode,Mode::Edit(None,d) if d.left.ends_with("#出")));
    p.input(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
    assert!(p.suggestions.is_open());
    p.input(KeyCode::Tab.into());
    assert!(!p.suggestions.is_open());
    assert!(
        matches!(&p.mode,Mode::Edit(None,d) if d.field()==3 && d.left.ends_with("#出差 #采购"))
    );
    assert_eq!(p.board.rows(p.db.as_ref().unwrap(), tmp.path())?.len(), 1);
    p.input(KeyCode::Enter.into());
    assert!(p
        .rows
        .iter()
        .any(|r| r.draft == "新建 |  | 2 | #出差 #采购"));
    Ok(())
}

#[test]
fn list_suggestions_take_a_mouse_click_and_leave_spaces_editable() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    let db = p.db.as_ref().unwrap();
    p.board.save(db, None, "old")?;
    db.execute(
        "INSERT INTO task_info(task_id,list_name) VALUES(1,'Team space')",
        [],
    )?;
    p.board.save(db, None, "new")?;
    p.refresh();
    p.select(1);
    assert_eq!(p.input(KeyCode::Char('d').into()), Handled::No);
    p.dispatch_action(KeyCode::Char('d'));
    p.popup_paste("Tea", &mut Ctx::new());
    assert!(p.suggestions.is_open());
    let buf = paint(&mut p, 50, 12);
    let row = (0..12)
        .find(|y| {
            let line: String = (0..50).map(|x| buf[(9 + x, 5 + *y)].symbol()).collect();
            line.contains("Team space")
        })
        .unwrap();
    p.handle_mouse(click(3, row), &mut Ctx::new());
    assert!(!p.suggestions.is_open());
    p.input(KeyCode::Char(' ').into());
    p.input(KeyCode::Char('2').into());
    assert!(matches!(&p.mode,Mode::Edit(Some(_),d) if d.left=="Team space 2"));
    assert!(p.picker.is_none());
    Ok(())
}

#[test]
fn jump_previews_a_date_in_each_view_without_editing_or_saving() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(home.path().to_owned()));
    let mut ctx = Ctx::new();
    let original = "2028-02-29".parse()?;
    for (i, key) in ['1', '2', '3', '4'].into_iter().enumerate() {
        p.apply(KeyCode::Char(key))?;
        p.board.focus_date(original);
        p.refresh();
        let selected = p.selected;
        assert_eq!(p.input(KeyCode::Char('g').into()), Handled::No);
        assert_eq!(p.dispatch_action(KeyCode::Char('g')), Handled::Yes);
        assert!(p.wants_esc());
        for code in [KeyCode::Char(']'), KeyCode::PageDown, KeyCode::Delete] {
            assert_eq!(p.popup_key(code.into(), &mut ctx), Handled::Yes);
        }
        assert_eq!(p.board.task_anchor(), Some(original));
        assert_eq!(p.popup_key(KeyCode::Esc.into(), &mut ctx), Handled::Yes);
        assert_eq!(p.selected, selected);
        assert!(!p.wants_esc());
        for code in [KeyCode::Char('g'), KeyCode::Char(']'), KeyCode::Enter] {
            p.apply(code)?;
        }
        let chosen = "2029-02-28".parse()?;
        assert_eq!(p.board.view(), i);
        assert_eq!(p.board.task_anchor(), Some(chosen));
        assert!(!p.wants_esc());
        p.apply(KeyCode::Char('a'))?;
        assert!(matches!(&p.mode,Mode::Edit(None, d) if d.left.starts_with("2029-02-28")));
        p.apply(KeyCode::Esc)?;
    }
    assert_eq!(
        p.db.unwrap()
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))?,
        0
    );
    Ok(())
}

fn tap(p: &mut Planner<Calendar>, key: KeyCode, w: u16, h: u16) {
    paint(p, w, h);
    let rect = p
        .hits
        .iter()
        .find_map(|(r, hit)| match hit {
            view::Hit::Key(k) | view::Hit::Dialog(k) | view::Hit::Pick(Pick::Key(k))
                if *k == key =>
            {
                Some(*r)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing {key:?} at {w}×{h}"));
    assert!(
        rect.bottom() <= h && rect.right() <= w,
        "{key:?} off screen: {rect:?}"
    );
    assert_eq!(
        p.handle_mouse(click(rect.right() - 1, rect.y), &mut Ctx::new()),
        Handled::Yes
    );
}

#[test]
fn mouse_jump_handles_short_panes_and_month_boundaries() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(home.path().to_owned()));
    with_lang(Lang::ZhCn, || -> Result<()> {
        p.board.focus_date("2027-01-31".parse()?);
        p.refresh();
        tap(&mut p, KeyCode::Char('o'), 35, 12);
        tap(&mut p, KeyCode::Char('g'), 35, 12);
        for key in [
            KeyCode::Char(']'),
            KeyCode::PageDown,
            KeyCode::Right,
            KeyCode::Enter,
        ] {
            tap(&mut p, key, 24, 6);
        }
        assert_eq!(p.rows[p.selected].date, Some("2028-03-01".parse()?));
        tap(&mut p, KeyCode::Char('o'), 35, 12);
        tap(&mut p, KeyCode::Char('g'), 35, 12);
        tap(&mut p, KeyCode::Char('['), 35, 12);
        tap(&mut p, KeyCode::Esc, 35, 12);
        assert_eq!(p.rows[p.selected].date, Some("2028-03-01".parse()?));
        Ok(())
    })
}

#[test]
fn today_is_clickable_in_both_languages_and_does_not_close_the_picker() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(home.path().to_owned()));
    for lang in [Lang::En, Lang::ZhCn] {
        with_lang(lang, || {
            for width in [24, 28, 35] {
                p.board.focus_date("2001-03-02".parse().unwrap());
                p.refresh();
                p.dispatch_action(KeyCode::Char('g'));
                tap(&mut p, KeyCode::Char('t'), width, 12);
                assert!(p.wants_esc());
                tap(&mut p, KeyCode::Enter, width, 12);
                assert_eq!(p.board.task_anchor(), Some(Local::now().date_naive()));
            }
        });
    }
    Ok(())
}

#[test]
fn g_in_todo_still_toggles_task_grouping() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(home.path().to_owned()));
    let original = p.board.header();
    p.apply(KeyCode::Char('g'))?;
    assert_ne!(p.board.header(), original);
    assert!(!p.wants_esc());
    p.apply(KeyCode::Char('g'))?;
    assert_eq!(p.board.header(), original);
    Ok(())
}

#[test]
fn narrow_form_keeps_save_and_cancel_visible_even_after_validation_error() -> Result<()> {
    for lang in [Lang::En, Lang::ZhCn] {
        let home = tempfile::tempdir()?;
        let mut p = Planner::<Calendar>::new(Some(home.path().to_owned()));
        with_lang(lang, || {
            for h in 7..=10 {
                p.input(KeyCode::Char('n').into());
                tap(&mut p, KeyCode::Enter, 35, h);
                assert!(!p.message.is_empty());
                tap(&mut p, KeyCode::Esc, 35, h);
                assert!(!p.wants_esc());
            }
        });
    }
    Ok(())
}

#[test]
fn year_steps_preserve_task_due_dates_and_ignore_out_of_range_years() -> Result<()> {
    for (date, key, expected) in [
        ("2028-02-29", ']', "2029-02-28"),
        ("0001-01-01", '[', "0001-01-01"),
        ("9999-12-31", ']', "9999-12-31"),
    ] {
        let draft = Draft::new(format!("Plan | {date}"));
        let mut picker = Picker::new(Field::Due, 1, &draft, &[]).unwrap();
        picker.change(Pick::Key(KeyCode::Char(key)));
        assert_eq!(
            picker.change(Pick::Key(KeyCode::Enter)).as_deref(),
            Some(expected)
        );
        assert_eq!(draft.left, format!("Plan | {date}"));
    }
    Ok(())
}

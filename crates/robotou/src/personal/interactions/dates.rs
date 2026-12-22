use super::*;
use chrono::Days;
use robotou_core::i18n::{with_lang, Lang};

fn choose<B: Board>(p: &mut Planner<B>, days: u64) -> NaiveDate {
    let buf = paint(p, 48, 14);
    let date = Local::now().date_naive() + Days::new(days);
    let rect = p
        .hits
        .iter()
        .find_map(|(rect, hit)| {
            matches!(hit, view::Hit::QuickDate(d) if *d == date).then_some(*rect)
        })
        .expect("visible date button");
    let label = match days {
        0 => tr("Today"),
        1 => tr("Tomorrow"),
        _ => tr("In a week"),
    };
    let text: String = (rect.x..rect.right())
        .map(|x| buf[(9 + x, 5 + rect.y)].symbol())
        .collect();
    assert_eq!(text.replace(' ', ""), label.replace(' ', ""));
    p.handle_mouse(click(rect.right() - 1, rect.y), &mut Ctx::new());
    assert!(p.picker.is_none() && p.message.is_empty());
    date
}

#[test]
fn date_tabs_seed_the_due_date_but_accept_explicit_pasted_or_typed_fields() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    let mut ctx = Ctx::new();
    for (tab, days) in [('2', 0), ('5', 1)] {
        p.apply(KeyCode::Char(tab))?;
        assert!(p.run_command("todo.new", &[], &mut ctx));
        p.popup_paste("开会", &mut ctx);
        p.apply(KeyCode::Enter)?;
        let date = Local::now().date_naive() + Days::new(days);
        assert_eq!(p.rows.len(), 1);
        assert_eq!(p.rows[0].draft, format!("开会 | {date} | 2 | "));
    }
    p.apply(KeyCode::Char('n'))?;
    p.popup_paste("采购 | 2030-04-01 | 1 | #采购", &mut ctx);
    p.apply(KeyCode::Enter)?;
    p.apply(KeyCode::Char('n'))?;
    for c in "稍后||3".chars() {
        p.apply(KeyCode::Char(c))?;
    }
    p.apply(KeyCode::Enter)?;
    p.apply(KeyCode::Char('1'))?;
    assert!(p
        .rows
        .iter()
        .any(|r| r.draft == "采购 | 2030-04-01 | 1 | #采购"));
    assert!(p.rows.iter().any(|r| r.draft == "稍后 |  | 3 | "));
    Ok(())
}

#[test]
fn date_click_keeps_title_cursor_and_waits_for_save_in_both_languages() -> Result<()> {
    for lang in Lang::ALL {
        with_lang(lang, || -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
            p.apply(KeyCode::Char('n'))?;
            p.popup_paste("订票", &mut Ctx::new());
            p.apply(KeyCode::Left)?;
            choose(&mut p, 0);
            let date = choose(&mut p, 1);
            assert!(p.board.rows(p.db.as_ref().unwrap(), tmp.path())?.is_empty());
            p.apply(KeyCode::Char('车'))?;
            p.apply(KeyCode::Enter)?;
            assert_eq!(p.rows[0].draft, format!("订车票 | {date} | 2 | "));
            p.apply(KeyCode::Enter)?;
            choose(&mut p, 7);
            p.apply(KeyCode::Esc)?;
            p.refresh();
            assert_eq!(p.rows[0].draft, format!("订车票 | {date} | 2 | "));
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn calendar_date_click_preserves_slot_and_skips_saved_events_and_tiny_panes() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    p.slot = Some(week::Slot {
        hour: 14,
        occupied: false,
    });
    p.apply(KeyCode::Char('n'))?;
    paint(&mut p, 18, 5);
    assert!(!p
        .hits
        .iter()
        .any(|(_, h)| matches!(h, view::Hit::QuickDate(_))));
    choose(&mut p, 7);
    let today = choose(&mut p, 0);
    p.popup_paste("会议", &mut Ctx::new());
    assert!(matches!(&p.mode, Mode::Edit(None,d) if d.left == format!("{today} 14:00 | 会议")));
    p.apply(KeyCode::Enter)?;
    p.select(p.rows.iter().position(|r| r.key.is_some()).unwrap());
    p.apply(KeyCode::Enter)?;
    paint(&mut p, 64, 16);
    assert!(!p
        .hits
        .iter()
        .any(|(_, h)| matches!(h, view::Hit::QuickDate(_))));
    Ok(())
}

#[test]
fn quick_dates_shift_ranges_without_changing_other_fields() -> Result<()> {
    let date = "2028-02-29".parse()?;
    for (line, expected) in [
        (
            "2026-12-31 23:00 Asia/Tokyo | 晚会 | once | 15 | 2027-01-01 01:00 | work",
            "2028-02-29 23:00 Asia/Tokyo | 晚会 | once | 15 | 2028-03-01 01:00 | work",
        ),
        (
            "2026-12-31 | 周末 | once | | 2027-01-02",
            "2028-02-29 | 周末 | once | | 2028-03-02",
        ),
        (
            "2026-12-31 10:30 +09:00 | 回访 ||| 11:15",
            "2028-02-29 10:30 +09:00 | 回访 ||| 11:15",
        ),
    ] {
        let mut draft = Draft::new(line.into());
        draft.set_date(Calendar::FIELDS, date)?;
        assert_eq!(format!("{}{}", draft.left, draft.right), expected);
    }
    let mut draft = Draft::new("2026-12-31 | Travel ||| unfinished".into());
    assert!(draft.set_date(Calendar::FIELDS, date).is_err());
    assert_eq!(draft.left, "2026-12-31 | Travel ||| unfinished");
    let mut full = Draft::new("a".repeat(2048));
    assert!(full.set_date(Tasks::FIELDS, date).is_err());
    assert_eq!(full.left.len(), 2048);
    assert!(full.right.is_empty());
    Ok(())
}

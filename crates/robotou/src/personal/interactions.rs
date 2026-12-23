use super::*;
use crate::{calendar::Calendar, todo::Tasks};
use chrono::{Datelike, Local};
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

mod actions;
mod conflict;
mod consistency;
mod dates;
mod navigation;
mod paste_list;
mod slots;
mod tasks;

fn click(column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::empty(),
    }
}

fn paint(p: &mut dyn Pane, width: u16, height: u16) -> Buffer {
    let area = Rect::new(9, 5, width, height);
    let mut buf = Buffer::empty(area);
    p.render(area, &mut buf, true, &mut vec![]);
    buf
}

#[test]
fn quick_new_calendar_keeps_the_selected_hour_and_unsaved_text() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    let mut ctx = Ctx::new();
    let day = p.rows[p.selected].date.unwrap();
    p.slot = Some(week::Slot {
        hour: 14,
        occupied: false,
    });
    assert!(p.run_command("calendar.new", &[], &mut ctx));
    p.popup_paste("Team meeting", &mut ctx);
    assert!(p.run_command("calendar.new", &[], &mut ctx));
    assert!(matches!(&p.mode, Mode::Edit(None, draft)
        if draft.left == format!("{day} 14:00 | Team meeting")));
    p.apply(KeyCode::Esc)?;
    assert!(p.rows.iter().all(|row| row.key.is_none()));
    Ok(())
}

#[test]
fn quick_new_todo_opens_the_same_form_after_opt_in_and_preserves_a_draft() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut app = crate::app::App::new_default();
    crate::addons::set_runtime_enabled("todo", false).unwrap();
    app.execute("todo.new", vec![])?;
    assert!(
        matches!(&app.mode, crate::modes::Mode::Confirm(state) if state.confirm.command.as_str() == "todo.new")
    );
    app.handle_key(KeyCode::Esc.into());
    assert!(!crate::addons::is_enabled("todo"));
    assert!(app.modal.is_none());
    assert!(app.execute("todo.new", vec!["--confirmed".into()]).is_err());
    assert!(!crate::addons::is_enabled("todo"));
    app.execute("todo.new", vec![])?;
    // Provide a temporary enabled pane so answering never writes the user's config.
    crate::addons::set_runtime_enabled("todo", true).unwrap();
    let id = app.ws.alloc_pane_id();
    app.panes.insert(
        id,
        Box::new(Planner::<Tasks>::new(Some(tmp.path().to_owned()))),
    );
    app.answer_confirm(true);
    assert_eq!(app.focused_id(), id);
    assert!(app.panes[&id].wants_esc());
    app.panes
        .get_mut(&id)
        .unwrap()
        .popup_paste("Follow up", &mut Ctx::new());
    app.close_modal();
    app.execute("todo.new", vec![])?;
    assert_eq!(app.focused_id(), id);
    assert!(crate::tests::screen(&mut app).contains("Follow up"));
    app.handle_key(KeyCode::Esc.into());
    assert!(!app.panes[&id].wants_esc());
    Ok(())
}

#[test]
fn calendar_grid_picks_the_new_event_date_and_keeps_it_across_views() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    let mut ctx = Ctx::new();
    let today = Local::now().date_naive();
    assert_eq!(p.rows[p.selected].date, Some(today));
    let day = today
        .with_day(if today.day() == 23 { 12 } else { 23 })
        .unwrap();
    let buf = paint(&mut p, 60, 20);
    let col = 8 * day.weekday().num_days_from_monday() as u16 + 1;
    let week = (day.with_day(1).unwrap().weekday().num_days_from_monday() + day.day0()) / 7;
    let row = 4 + 2 * week as u16;
    let digits: String = (0..2)
        .map(|i| buf[(9 + col + i, 5 + row)].symbol())
        .collect();
    assert_eq!(digits, day.day().to_string());
    assert_eq!(p.handle_mouse(click(col, row + 1), &mut ctx), Handled::Yes);
    assert_eq!(p.rows[p.selected].date, Some(day));
    p.apply(KeyCode::Char('3'))?;
    assert_eq!(p.rows[p.selected].date, Some(day));
    p.apply(KeyCode::Char('n'))?;
    paint(&mut p, 60, 20);
    p.handle_mouse(click(1, 2), &mut ctx);
    assert!(p.picker.is_some());
    p.apply(KeyCode::Right)?;
    p.apply(KeyCode::Esc)?;
    assert!(p.picker.is_none());
    assert!(matches!(&p.mode, Mode::Edit(None, draft) if draft.left.starts_with(&day.to_string())));
    p.apply(KeyCode::Esc)?;
    p.apply(KeyCode::Char('1'))?;
    p.apply(KeyCode::Char('t'))?;
    assert_eq!(p.rows[p.selected].date, Some(today));
    paint(&mut p, 18, 4);
    p.handle_mouse(click(col, row), &mut ctx);
    assert_eq!(p.rows[p.selected].date, Some(today));
    Ok(())
}

#[test]
fn choose_event_time_repeat_and_alert_without_typing_values() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    let day = p.rows[p.selected].date.unwrap();
    let mut ctx = Ctx::new();
    p.apply(KeyCode::Char('n'))?;
    p.popup_paste("晨会", &mut ctx);
    for code in [
        KeyCode::Tab,
        KeyCode::F(2),
        KeyCode::Tab,
        KeyCode::Up,
        KeyCode::Tab,
        KeyCode::Right,
        KeyCode::Enter,
    ] {
        p.apply(code)?;
    }
    assert!(p.wants_esc());
    paint(&mut p, 60, 20);
    p.handle_mouse(click(4, 4), &mut ctx);
    paint(&mut p, 60, 20);
    p.handle_mouse(click(3, 3), &mut ctx);
    paint(&mut p, 60, 20);
    p.handle_mouse(click(4, 5), &mut ctx);
    paint(&mut p, 60, 20);
    p.handle_mouse(click(2, 5), &mut ctx);
    assert!(p.rows.iter().all(|r| r.key.is_none()));
    p.apply(KeyCode::Enter)?;
    assert!(!p.wants_esc());
    let event = p.rows.iter().find(|r| r.key.is_some()).unwrap();
    assert!(event.draft.starts_with(&format!("{day} 10:01")));
    assert!(event.draft.contains("晨会 | weekly | 15 | 11:01"));
    Ok(())
}

#[test]
fn choose_due_date_and_priority_without_typing_values() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    p.apply(KeyCode::Char('n'))?;
    p.popup_paste("计划", &mut Ctx::new());
    for code in [
        KeyCode::Tab,
        KeyCode::F(2),
        KeyCode::Right,
        KeyCode::Enter,
        KeyCode::Tab,
        KeyCode::F(2),
        KeyCode::Up,
        KeyCode::Enter,
        KeyCode::Enter,
    ] {
        p.apply(code)?;
    }
    let tomorrow = Local::now().date_naive().succ_opt().unwrap();
    assert_eq!(p.rows[0].draft, format!("计划 | {tomorrow} | 1 | "));
    Ok(())
}

#[test]
fn task_form_navigates_empty_fields_and_preserves_pasted_text() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    let mut ctx = Ctx::new();
    p.apply(KeyCode::Char('n'))?;
    p.popup_paste("采购", &mut ctx);
    p.apply(KeyCode::Tab)?;
    p.apply(KeyCode::Tab)?;
    p.apply(KeyCode::Char('1'))?;
    p.apply(KeyCode::BackTab)?;
    p.popup_paste("2027-01-02", &mut ctx);
    paint(&mut p, 64, 12);
    p.handle_mouse(click(3, 4), &mut ctx);
    p.popup_paste("#出差", &mut ctx);
    p.apply(KeyCode::Enter)?;
    assert_eq!(p.rows[0].draft, "采购 | 2027-01-02 | 1 | #出差");
    p.apply(KeyCode::Enter)?;
    p.apply(KeyCode::Char('单'))?;
    p.apply(KeyCode::Enter)?;
    assert_eq!(p.rows[0].draft, "采购单 | 2027-01-02 | 1 | #出差");
    Ok(())
}

#[test]
fn weekly_timeline_marks_both_sides_of_midnight_but_not_an_exclusive_end() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    p.apply(KeyCode::Char('2'))?;
    let monday = p.rows[0].date.unwrap();
    let tuesday = monday.succ_opt().unwrap();
    p.board.save(
        p.db.as_ref().unwrap(),
        None,
        &format!("{monday} 23:30 | night | once | | {tuesday} 04:00"),
    )?;
    p.refresh();
    let buf = paint(&mut p, 72, 16);
    // Header, tabs, hints, weekdays, dates, then six four-hour bands.
    assert_eq!(buf[(9 + 5, 5 + 10)].symbol(), "■");
    assert_eq!(buf[(9 + 9, 5 + 5)].symbol(), "■");
    assert_eq!(buf[(9 + 9, 5 + 6)].symbol(), "·");
    let mut ctx = Ctx::new();
    p.handle_mouse(click(9, 6), &mut ctx);
    assert_eq!(p.rows[p.selected].date, Some(tuesday));
    assert!(p.rows[p.selected].key.is_some());
    assert!(p.rows[p.selected].label.contains("night"));
    Ok(())
}

#[test]
fn task_filter_sort_and_cancel_never_change_the_underlying_tasks() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    for task in ["A | 2027-01-01 | 3 | #Team", "Team meeting || 1", "采购"] {
        p.board.save(p.db.as_ref().unwrap(), None, task)?;
    }
    p.refresh();
    let mut ctx = Ctx::new();
    p.apply(KeyCode::Char('f'))?;
    assert_eq!(p.popup_paste("team", &mut ctx), Handled::Yes);
    p.apply(KeyCode::Enter)?;
    assert_eq!(p.rows.len(), 2);
    assert!(p.rows[0].label.contains("#Team"));
    p.apply(KeyCode::Char('s'))?;
    assert!(p.rows[0].label.contains("meeting"));
    p.apply(KeyCode::Char('f'))?;
    p.popup_paste("采购", &mut ctx);
    p.apply(KeyCode::Esc)?;
    assert_eq!(p.rows.len(), 2);
    p.apply(KeyCode::Char('f'))?;
    p.apply(KeyCode::Enter)?;
    assert_eq!(p.rows.len(), 3);
    assert_eq!(p.db.as_ref().unwrap().total_changes(), 3);
    Ok(())
}

#[test]
fn month_grid_keeps_chinese_festivals_and_hits_at_three_sizes() -> Result<()> {
    use robotou_core::i18n::{with_lang, Lang};
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    let date = "2026-02-17".parse()?;
    with_lang(Lang::ZhCn, || {
        for (width, height) in [(100, 30), (60, 20), (35, 12)] {
            p.board.focus_date(date);
            p.refresh();
            let buf = paint(&mut p, width, height);
            let text: String = buf
                .content
                .iter()
                .filter(|cell| cell.symbol() != " ")
                .map(|c| c.symbol())
                .collect();
            assert!(text.contains("农历正月初一·春节"), "{width}: {text}");
            assert!(text.contains("[17]"));
            assert!(
                text.contains("休") && text.contains("班"),
                "{width}: {text}"
            );
            let cell = width / 7;
            let row_height = if width == 100 {
                3
            } else if width == 60 {
                2
            } else {
                1
            };
            // Feb 1 is Sunday, Feb 18 is Wednesday in the fourth grid row.
            p.handle_mouse(click(2 * cell + 1, 4 + 3 * row_height), &mut Ctx::new());
            assert_eq!(p.rows[p.selected].date, date.succ_opt());
        }
    });
    Ok(())
}

#[test]
fn china_schedule_and_terms_stay_aligned_when_selecting_dates() -> Result<()> {
    use robotou_core::i18n::{with_lang, Lang};
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    let day = "2026-04-05".parse()?;
    p.board.focus_date(day);
    p.refresh();
    with_lang(Lang::ZhCn, || -> Result<()> {
        let text = |buf: &Buffer| -> String {
            buf.content
                .iter()
                .map(|c| c.symbol())
                .filter(|s| *s != " ")
                .collect()
        };
        for view in ['1', '2', '3'] {
            p.apply(KeyCode::Char(view))?;
            let buf = paint(&mut p, 60, 20);
            let title = text(&buf);
            assert!(
                title.contains("清明") && title.contains('休'),
                "{view}: {title}"
            );
        }
        let narrow = text(&paint(&mut p, 28, 12));
        assert!(narrow.contains("休清明"), "{narrow}");
        p.apply(KeyCode::Char('n'))?;
        p.apply(KeyCode::Tab)?;
        p.apply(KeyCode::F(2))?;
        let buf = paint(&mut p, 35, 12);
        assert!(text(&buf).contains("5休"));
        // Monday, April 6. A click on the second cell of 休 selects the sixth.
        p.handle_mouse(click(3, 3), &mut Ctx::new());
        p.apply(KeyCode::Enter)?;
        assert!(matches!(&p.mode, Mode::Edit(None, draft) if draft.left.starts_with("2026-04-06")));
        Ok(())
    })
}

#[test]
fn all_day_picker_sets_inclusive_range_and_colored_category() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    p.board.focus_date("2027-05-01".parse()?);
    p.refresh();
    p.apply(KeyCode::Char('a'))?;
    p.popup_paste("出游", &mut Ctx::new());
    for code in [
        KeyCode::Tab,
        KeyCode::Tab,
        KeyCode::F(2),
        KeyCode::Right,
        KeyCode::Enter,
        KeyCode::Tab,
        KeyCode::Tab,
        KeyCode::Tab,
        KeyCode::F(2),
        KeyCode::Down,
        KeyCode::Enter,
        KeyCode::Enter,
    ] {
        p.apply(code)?;
    }
    let event = p.rows.iter().find(|r| r.key.is_some()).unwrap();
    assert!(event.draft.starts_with("2027-05-01 | 出游"));
    assert!(event.draft.ends_with("2027-05-02 | work"));
    assert_eq!(p.grid[0].hours, 0xffffff);
    assert_eq!(p.grid[1].hours, 0xffffff);
    assert_eq!(p.grid[2].hours, 0);
    let continuation = &p.rows[p.grid[1].index];
    assert_eq!(continuation.key.unwrap().0, event.key.unwrap().0);
    assert!(matches!(
        continuation.schedule,
        Some(Schedule::Event {
            color: Some(ratatui::style::Color::Blue),
            ..
        })
    ));
    p.apply(KeyCode::Char('4'))?;
    assert_eq!(
        p.rows.iter().filter(|r| r.label.contains("出游")).count(),
        1
    );
    Ok(())
}

#[test]
fn accepting_calendar_pickers_keeps_the_named_zone_and_custom_rule() -> Result<()> {
    let spec = "2027-03-08 09:00 America/New_York | 晨会 | weekly/2:Mon,Fri@Sun#5 | 15 | 10:00";
    let mut draft = Draft::new(spec.to_owned());
    for (field, index) in [(Field::Start, 0), (Field::Repeat, 2)] {
        let mut picker = Picker::new(field, index, &draft, &[]).unwrap();
        let value = picker.change(Pick::Key(KeyCode::Enter)).unwrap();
        draft.replace_field(index, &value)?;
    }
    assert_eq!(format!("{}{}", draft.left, draft.right), spec);
    Ok(())
}

#[test]
fn applying_an_existing_custom_reminder_does_not_clear_it() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    p.apply(KeyCode::Char('n'))?;
    p.popup_paste("Meeting | once | 37", &mut Ctx::new());
    for code in [KeyCode::F(2), KeyCode::Enter, KeyCode::Enter] {
        p.apply(code)?;
    }
    assert!(p.rows.iter().any(|r| r.draft.contains("| 37 |")));
    Ok(())
}

#[test]
fn reuse_existing_tag_set_and_cancel_without_mutating_the_task() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    p.board
        .save(p.db.as_ref().unwrap(), None, "采购 ||| #办公 #清单")?;
    p.refresh();
    p.apply(KeyCode::Char('n'))?;
    p.popup_paste("报销", &mut Ctx::new());
    for code in [
        KeyCode::BackTab,
        KeyCode::F(2),
        KeyCode::Down,
        KeyCode::Enter,
    ] {
        p.apply(code)?;
    }
    assert!(matches!(&p.mode, Mode::Edit(None, draft) if draft.left.ends_with("#办公 #清单")));
    p.apply(KeyCode::Esc)?;
    assert_eq!(p.rows.len(), 1);
    Ok(())
}

#[test]
fn task_hits_follow_the_scrolled_list_and_not_the_frame_origin() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    for n in 0..10 {
        p.board
            .save(p.db.as_ref().unwrap(), None, &format!("task{n}"))?;
    }
    p.refresh();
    for _ in 0..9 {
        p.apply(KeyCode::Down)?;
    }
    let mut ctx = Ctx::new();
    let buf = paint(&mut p, 78, 7);
    let visible: String = (9..87).map(|x| buf[(x, 8)].symbol()).collect();
    assert!(visible.contains("task6"));
    assert_eq!(p.handle_mouse(click(10, 3), &mut ctx), Handled::Yes);
    assert!(p.rows[p.selected].label.contains("task6"));
    let scroll = MouseEvent {
        kind: MouseEventKind::ScrollUp,
        ..click(10, 3)
    };
    p.handle_mouse(scroll, &mut ctx);
    assert_eq!(p.selected, 5);
    p.handle_mouse(click(1, 1), &mut ctx);
    p.apply(KeyCode::Delete)?;
    paint(&mut p, 78, 7);
    p.handle_mouse(click(10, 5), &mut ctx);
    assert!(matches!(p.mode, Mode::Delete(_)));
    Ok(())
}

#[test]
#[cfg(feature = "mail")]
fn mail_calendar_offer_respects_cancel_enablement_and_existing_link() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    std::fs::write(tmp.path().join("microsoft.grant"), b"fixture")?;
    let mut app = crate::app::App::new_default();
    crate::addons::set_runtime_enabled("calendar", false).unwrap();
    app.execute("mail.open_tui", vec![])?;
    app.execute("sync.offer_calendar", vec![])?;
    assert!(crate::confirm::asked(&app).contains(tr("Set up Outlook Calendar sync?")));
    app.handle_key(KeyCode::Esc.into());
    assert_eq!(app.focused_kind().scope(), Some("mail"));
    assert!(!crate::addons::is_enabled("calendar"));
    app.execute("sync.offer_calendar", vec![])?;
    app.answer_confirm(true);
    assert!(
        matches!(&app.mode, crate::modes::Mode::Confirm(s) if s.confirm.command.as_str()=="sync.calendar_setup")
    );
    crate::addons::set_runtime_enabled("calendar", true).unwrap();
    let id = app.ws.alloc_pane_id();
    app.panes.insert(
        id,
        Box::new(Planner::<Calendar>::new(Some(tmp.path().to_owned()))),
    );
    app.answer_confirm(true);
    assert_eq!(app.focused_id(), id);
    assert!(crate::tests::screen(&mut app).contains("previously linked"));
    app.handle_key(KeyCode::Char('s').into());
    app.tick();
    assert_eq!(app.focused_kind(), PaneKind::Settings);
    assert_eq!(
        std::fs::read(tmp.path().join("microsoft.grant"))?,
        b"fixture"
    );
    Ok(())
}

#[test]
fn compact_views_keep_the_active_name_and_reach_every_tab() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    let buf = paint(&mut p, 32, 12);
    let row: String = (9..41).map(|x| buf[(x, 6)].symbol()).collect();
    assert!(row.contains("1 Open"), "{row}");
    paint(&mut p, 14, 12);
    p.handle_mouse(click(12, 1), &mut Ctx::new());
    assert_eq!(p.board.view(), 6);
    let mut calendar = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    paint(&mut calendar, 24, 9);
    let (cell, index) = calendar
        .hits
        .iter()
        .find_map(|(rect, hit)| match *hit {
            view::Hit::Day(index) if index != calendar.selected => Some((*rect, index)),
            _ => None,
        })
        .unwrap();
    calendar.handle_mouse(click(cell.x, cell.y), &mut Ctx::new());
    assert_eq!(calendar.selected, index);
    paint(&mut calendar, 20, 12);
    let x = calendar
        .hits
        .iter()
        .find_map(|(rect, hit)| matches!(hit, view::Hit::Key(KeyCode::Char('4'))).then_some(rect.x))
        .unwrap();
    calendar.handle_mouse(click(x, 1), &mut Ctx::new());
    assert_eq!(calendar.board.view(), 3);
    Ok(())
}

#[test]
fn calendar_destination_controls_new_edit_paste_and_narrow_layout() -> Result<()> {
    use crate::calendar::destination::Status;
    use robotou_core::i18n::{with_lang, Lang};
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
    let db = open(tmp.path(), Calendar::SCHEMA)?;
    let day = p.board.grid_date().unwrap();
    p.board.save(&db, None, &format!("{day} | Private"))?;
    crate::calendar::bind_test_calendar(&db, "fixture", "primary")?;
    p.refresh();
    let original = p.rows[p.selected].key.unwrap();
    assert_eq!(p.calendar.as_ref().unwrap().status(original), Status::Local);
    p.apply(KeyCode::Enter)?;
    assert!(matches!(&p.mode, Mode::Edit(_, d) if !d.destination.unwrap().outlook));
    p.apply(KeyCode::BackTab)?;
    p.apply(KeyCode::Char(' '))?;
    p.input(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert_eq!(
        p.calendar.as_ref().unwrap().status(original),
        Status::Queued
    );

    p.apply(KeyCode::Char('n'))?;
    p.popup_paste("Meeting", &mut Ctx::new());
    assert!(matches!(&p.mode, Mode::Edit(_, d) if d.destination.unwrap().outlook));
    paint(&mut p, 46, 13);
    let target = p
        .hits
        .iter()
        .find(|(_, h)| matches!(h, view::Hit::Destination(false)))
        .unwrap()
        .0;
    p.handle_mouse(click(target.x, target.y), &mut Ctx::new());
    p.apply(KeyCode::Tab)?;
    p.apply(KeyCode::Enter)?;
    assert_eq!(
        p.calendar
            .as_ref()
            .unwrap()
            .status(p.rows[p.selected].key.unwrap()),
        Status::Local
    );
    for lang in Lang::ALL {
        with_lang(lang, || {
            for (width, height) in [(35, 12), (80, 24), (130, 32)] {
                let buf = paint(&mut p, width, height);
                let rendered = buf
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect::<String>()
                    .replace(' ', "");
                assert!(rendered.contains("Meeting"));
                if width >= 80 {
                    assert!(rendered.contains(&tr("Sync options").replace(' ', "")));
                }
                assert!(rendered.contains(&tr("Local only").replace(' ', "")));
                assert!(p
                    .hits
                    .iter()
                    .all(|(r, _)| r.right() <= width && r.bottom() <= height));
                let target = p
                    .hits
                    .iter()
                    .find(|(_, h)| matches!(h, view::Hit::Row(i) if *i==p.selected))
                    .unwrap()
                    .0;
                assert_eq!(target.x > 0, width >= 112);
            }
        });
    }
    p.apply(KeyCode::Char('a'))?;
    p.apply(KeyCode::BackTab)?;
    p.apply(KeyCode::Char(' '))?;
    p.apply(KeyCode::Tab)?;
    p.popup_paste("First\nSecond", &mut Ctx::new());
    assert!(matches!(p.mode, Mode::Paste(_)));
    p.input(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
    assert_eq!(
        db.query_row("SELECT count(*) FROM events", [], |r| r.get::<_, i64>(0))?,
        4
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM sync_link", [], |r| r.get::<_, i64>(0))?,
        1
    );
    Ok(())
}

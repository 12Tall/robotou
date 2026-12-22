use super::*;
use robotou_core::i18n::{with_lang, Lang};

fn week(home: &tempfile::TempDir) -> Result<Planner<Calendar>> {
    let mut p = Planner::<Calendar>::new(Some(home.path().join("calendar")));
    p.apply(KeyCode::Char('2'))?;
    p.board.focus_date("2027-01-04".parse()?);
    p.refresh();
    Ok(p)
}

fn double(p: &mut Planner<Calendar>, x: u16, y: u16) {
    let mut ctx = Ctx::new();
    ctx.set_double_click(true);
    assert_eq!(p.handle_mouse(click(x, y), &mut ctx), Handled::Yes);
}

#[test]
fn empty_band_uses_its_start_even_at_the_far_edge_and_only_saves_on_confirmation() -> Result<()> {
    for (height, hour, lang) in [(16, 20, Lang::ZhCn), (22, 10, Lang::En)] {
        let home = tempfile::tempdir()?;
        let mut p = week(&home)?;
        with_lang(lang, || -> Result<()> {
            paint(&mut p, 35, height);
            // Wednesday, fifth band after midnight. Include the trailing padding.
            double(&mut p, 15, 10);
            let start = format!("2027-01-06 {hour:02}:00");
            assert!(matches!(&p.mode,Mode::Edit(None,d) if d.left.starts_with(&start)));
            p.popup_paste("Team", &mut Ctx::new());
            p.apply(KeyCode::Esc)?;
            assert!(p.rows.iter().all(|r| r.key.is_none()));
            let screen = paint(&mut p, 35, height);
            let text: String = screen.content.iter().map(|c| c.symbol()).collect();
            assert!(text.contains(&start), "{text}");
            p.apply(KeyCode::Enter)?;
            p.popup_paste("Team", &mut Ctx::new());
            p.apply(KeyCode::Enter)?;
            assert_eq!(p.board.view(), 1);
            let mut fields = p.rows[p.selected].draft.split(" | ");
            let saved =
                chrono::DateTime::parse_from_str(fields.next().unwrap(), "%Y-%m-%d %H:%M %:z")?;
            assert_eq!(
                saved
                    .with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string(),
                start
            );
            assert_eq!(fields.next(), Some("Team"));
            assert_eq!(p.rows.iter().filter(|r| r.key.is_some()).count(), 1);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn occupied_band_finds_intersecting_event_before_an_all_day_entry_or_earlier_meeting() -> Result<()>
{
    let home = tempfile::tempdir()?;
    let mut p = week(&home)?;
    let db = p.db.as_ref().unwrap();
    for event in [
        "2027-01-04 | Holiday",
        "2027-01-04 08:00 | Morning | once | | 12:00",
        "2027-01-04 13:15 | Lunch",
    ] {
        p.board.save(db, None, event)?;
    }
    p.refresh();
    paint(&mut p, 60, 16);
    double(&mut p, 5, 8);
    assert!(matches!(&p.mode,Mode::Edit(Some(_),d) if d.left.contains("Lunch")));
    p.apply(KeyCode::Esc)?;
    p.apply(KeyCode::Char('n'))?;
    assert!(matches!(&p.mode,Mode::Edit(None,d) if d.left.starts_with("2027-01-04 12:00")));
    p.apply(KeyCode::Esc)?;
    paint(&mut p, 60, 16);
    double(&mut p, 5, 4);
    assert_eq!(p.board.view(), 2);
    Ok(())
}

#[test]
fn exclusive_end_is_free_and_slot_selection_never_targets_a_different_item() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = week(&home)?;
    p.board.save(
        p.db.as_ref().unwrap(),
        None,
        "2027-01-04 23:00 | Night | once | | 2027-01-05 04:00",
    )?;
    p.refresh();
    paint(&mut p, 64, 16);
    p.handle_mouse(click(9, 6), &mut Ctx::new());
    for key in ['e', 'x'] {
        p.input(KeyCode::Char(key).into());
        assert!(matches!(p.mode, Mode::Browse));
    }
    p.apply(KeyCode::Enter)?;
    assert!(matches!(&p.mode,Mode::Edit(None,d) if d.left.starts_with("2027-01-05 04:00")));
    p.apply(KeyCode::Esc)?;
    paint(&mut p, 64, 16);
    double(&mut p, 9, 5);
    assert!(matches!(&p.mode,Mode::Edit(Some(_),d) if d.left.contains("Night")));
    Ok(())
}

#[test]
fn week_keyboard_navigates_visible_bands_and_does_not_carry_hours_to_another_day() -> Result<()> {
    let home = tempfile::tempdir()?;
    let mut p = week(&home)?;
    paint(&mut p, 35, 12);
    assert_eq!(p.input(KeyCode::PageDown.into()), Handled::No);
    let wide = paint(&mut p, 80, 22);
    let text: String = wide.content.iter().map(|c| c.symbol()).collect();
    assert!(text.contains("PgUp/PgDn"));
    paint(&mut p, 35, 22);
    for key in [KeyCode::PageUp, KeyCode::PageUp, KeyCode::Enter] {
        assert_eq!(p.input(key.into()), Handled::Yes);
    }
    assert!(matches!(&p.mode,Mode::Edit(None,d) if d.left.starts_with("2027-01-04 20:00")));
    p.apply(KeyCode::Esc)?;
    p.apply(KeyCode::Down)?;
    p.apply(KeyCode::Char('n'))?;
    assert!(matches!(&p.mode,Mode::Edit(None,d) if d.left.starts_with("2027-01-05 09:00")));
    p.apply(KeyCode::Esc)?;
    paint(&mut p, 35, 16);
    p.apply(KeyCode::PageDown)?;
    p.apply(KeyCode::Char('3'))?;
    p.apply(KeyCode::Char('n'))?;
    assert!(matches!(&p.mode,Mode::Edit(None,d) if d.left.starts_with("2027-01-05 09:00")));
    Ok(())
}

#[test]
fn empty_slot_does_not_edit_or_complete_the_first_task_on_the_day() -> Result<()> {
    let home = tempfile::tempdir()?;
    let db = open(&home.path().join("todo"), Tasks::SCHEMA)?;
    Tasks::default().save(&db, None, "Stay open | 2027-01-04")?;
    crate::addons::set_runtime_enabled("todo", true).map_err(anyhow::Error::msg)?;
    let mut p = week(&home)?;
    assert!(matches!(
        p.rows[p.selected].schedule,
        Some(Schedule::Due(Some(_)))
    ));
    paint(&mut p, 64, 16);
    p.handle_mouse(click(5, 8), &mut Ctx::new());
    p.input(KeyCode::Char('D').into());
    assert_eq!(
        db.query_row("SELECT done FROM tasks", [], |r| r.get::<_, i64>(0))?,
        0
    );
    p.apply(KeyCode::Char('o'))?;
    paint(&mut p, 64, 24);
    assert!(!p.hits.iter().any(|(_, h)| matches!(
        h,
        view::Hit::Dialog(KeyCode::Enter | KeyCode::Char('D') | KeyCode::Delete)
    )));
    p.apply(KeyCode::Esc)?;
    p.apply(KeyCode::Enter)?;
    assert!(
        matches!(&p.mode,Mode::Edit(None,d) if matches!(d.form,Form::Main) && d.left.starts_with("2027-01-04 12:00"))
    );
    p.popup_paste("Midday", &mut Ctx::new());
    p.apply(KeyCode::Enter)?;
    assert!(p.rows[p.selected].key.is_some());
    assert!(p.rows[p.selected].draft.contains("Midday"));
    assert_eq!(
        db.query_row("SELECT done FROM tasks", [], |r| r.get::<_, i64>(0))?,
        0
    );
    crate::addons::set_runtime_enabled("todo", false).map_err(anyhow::Error::msg)?;
    Ok(())
}

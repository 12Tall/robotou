use super::*;
use robotou_core::i18n::{with_lang, Lang};

fn another() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)
}

#[test]
fn series_scope_survives_narrow_edit_and_delete() -> Result<()> {
    for lang in Lang::ALL {
        with_lang(lang, || -> Result<()> {
            let tmp = tempfile::tempdir()?;
            let mut p = Planner::<Calendar>::new(Some(tmp.path().to_owned()));
            p.board.focus_date("2028-03-05".parse()?);
            p.board
                .save(p.db.as_ref().unwrap(), None, "2028-03-05 | Review | weekly")?;
            p.refresh();
            for (key, title) in [
                (KeyCode::Enter, "Edit entire series"),
                (KeyCode::Delete, "Delete entire series"),
            ] {
                p.input(key.into());
                let buf = paint(&mut p, 24, 7);
                let first = buf.content[..24]
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>();
                assert!(
                    first.replace(' ', "").contains(&tr(title).replace(' ', "")),
                    "{first}"
                );
                if key == KeyCode::Enter {
                    p.input(another());
                    assert!(matches!(p.mode, Mode::Edit(Some(_), _)));
                }
                p.input(KeyCode::Esc.into());
            }
            assert!(p.rows[p.selected].key.is_some());
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn save_and_add_validates_in_place_then_carries_only_the_due_date() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    p.apply(KeyCode::Char('n'))?;
    for (width, height) in [(24, 7), (60, 12)] {
        paint(&mut p, width, height);
        for key in [KeyCode::Enter, KeyCode::Esc] {
            assert!(p
                .hits
                .iter()
                .any(|(r, hit)| r.y == height - 1
                    && matches!(hit, view::Hit::Dialog(k) if *k == key)));
        }
        p.input(another());
        assert!(p.rows.is_empty());
        assert_eq!(p.message, tr("Enter a title"));
    }
    p.popup_paste("Plan | 2028-03-05 | 2 | #work", &mut Ctx::new());
    p.input(another());
    assert_eq!(p.rows.len(), 1, "{}", p.message);
    assert!(
        matches!(&p.mode, Mode::Edit(None,d) if d.left.is_empty() && d.right == " | 2028-03-05")
    );
    p.popup_paste("Next", &mut Ctx::new());
    paint(&mut p, 60, 12);
    let (r, _) = *p
        .hits
        .iter()
        .find(|(_, hit)| matches!(hit, view::Hit::SaveAnother))
        .unwrap();
    p.handle_mouse(click(r.x, r.y), &mut Ctx::new());
    assert_eq!(p.rows.len(), 2);
    p.input(KeyCode::Esc.into());
    assert_eq!(p.rows.len(), 2);
    Ok(())
}

#[test]
fn empty_filtered_list_can_be_cleared_in_one_click() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut p = Planner::<Tasks>::new(Some(tmp.path().to_owned()));
    p.board.save(p.db.as_ref().unwrap(), None, "Plan")?;
    p.refresh();
    let mut ctx = Ctx::new();
    p.input(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
    p.popup_paste("unknown", &mut ctx);
    p.input(KeyCode::Enter.into());
    assert!(p.rows.is_empty());
    paint(&mut p, 35, 7);
    let (r, _) = *p
        .hits
        .iter()
        .find(|(_, hit)| matches!(hit, view::Hit::ClearFilter))
        .unwrap();
    p.handle_mouse(click(r.x, r.y), &mut ctx);
    assert_eq!(p.rows.len(), 1);
    Ok(())
}

use super::*;
use robotou_core::graphics;

#[test]
fn contact_form_persistence_and_scannable_card() -> Result<()> {
    let root = crate::test_temp::dir("contact-card");
    let path = root.join("face.png");
    image::RgbImage::from_pixel(25, 30, image::Rgb([111, 22, 33])).save(&path)?;
    let mut b = Book::new(Some(root.clone()));
    let mut ctx = Ctx::new();
    b.press(K::Char('n').into());
    b.press(KeyEvent::new(K::Char('s'), M::CONTROL));
    assert!(!b.note.is_empty());
    for v in [
        "张三",
        "1234",
        "a@example.org",
        "A;B",
        "Dev",
        "Tokyo",
        "private",
        path.to_str().unwrap(),
    ] {
        b.popup_paste(v, &mut ctx);
        b.press(K::Tab.into());
    }
    b.press(K::F(3).into());
    b.popup_paste("QQ", &mut ctx);
    b.press(K::Tab.into());
    b.popup_paste("secret", &mut ctx);
    b.press(KeyEvent::new(K::Char('s'), M::CONTROL));
    assert!(b.note.is_empty(), "{}", b.note);
    assert_eq!(b.people.len(), 1);
    drop(b);
    let mut b = Book::new(Some(root));
    let p = b.current().unwrap().clone();
    assert_eq!(p.extras[0].0, "QQ");
    assert!(b.photo.is_some());
    let mut mixed = p.clone();
    mixed.fields[0] = "A\r\nB\rC".into();
    assert!(mixed.vcard().contains("FN:A\\nB\\nC\r\n"));
    let card = p.vcard();
    assert!(card.contains("FN:张三\r\n") && card.contains("ORG:A\\;B"));
    assert!(!card.contains("secret") && !card.contains("private") && !card.contains("png"));
    assert_eq!(
        b.handle_key(K::Char('q').into(), &mut Ctx::new()),
        Handled::No
    );
    assert!(!b.run_command("contacts.qr", &[], &mut Ctx::new()));
    let minimum = b.qr.as_ref().unwrap().width() as u16 + 8;
    for (width, height) in [(3, 3), (37, 11), (minimum, 48), (88, 47), (135, 47)] {
        let rect = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(rect);
        b.draw(rect, &mut buf);
        if height >= 47 {
            assert!(buf
                .content
                .iter()
                .any(|c| matches!(c.symbol(), "█" | "▀" | "▄")));
        }
    }
    let a = Rect::new(0, 0, 88, 47);
    let mut buf = Buffer::empty(a);
    b.draw(a, &mut buf);
    let mut image = rqrr::PreparedImage::prepare_from_greyscale(88 * 5, 45 * 10, |x, y| match buf
        [((x / 5) as u16, 1 + (y / 10) as u16)]
        .symbol()
    {
        "█" => 0,
        "▀" if (y / 5) % 2 == 0 => 0,
        "▄" if (y / 5) % 2 == 1 => 0,
        _ => 255,
    });
    let grids = image.detect_grids();
    assert_eq!(grids.len(), 1);
    assert_eq!(grids[0].decode()?.1, card);
    b.press(K::Esc.into());
    b.press(K::Char('n').into());
    b.popup_paste("张三", &mut ctx);
    for _ in 0..3 {
        b.press(K::Tab.into());
    }
    b.press(KeyEvent::new(K::Char(' '), M::CONTROL));
    b.press(K::Tab.into());
    b.press(K::F(4).into());
    b.popup_paste("同事", &mut ctx);
    b.press(K::Tab.into());
    b.press(KeyEvent::new(K::Char(' '), M::CONTROL));
    b.press(K::Tab.into());
    b.press(KeyEvent::new(K::Char('s'), M::CONTROL));
    assert!(b.note.is_empty(), "{}", b.note);
    assert_eq!(b.current().unwrap().links[0].0, p.id());
    assert_eq!(b.current().unwrap().fields[COMPANY], "A;B");
    b.choose(0);
    b.press(K::Delete.into());
    b.press(K::Esc.into());
    assert_eq!(b.people.len(), 2);
    b.press(K::Delete.into());
    b.press(K::Char('y').into());
    assert_eq!(b.people.len(), 1);
    assert!(b.people[0].links.is_empty());
    for width in [3, 20, 80] {
        let a = Rect::new(2, 1, width, 8);
        let _ = graphics::capture(|| b.draw(a, &mut Buffer::empty(a)));
    }
    Ok(())
}

#[test]
fn handoff_only_passes_one_contact_address() -> Result<()> {
    let root = crate::test_temp::dir("contact-handoff");
    let mut book = Book::new(Some(root));
    let mut person = Person::default();
    person.fields[0] = "Example".into();
    person.fields[2] = "person@example.org".into();
    person.fields[6] = "private notes".into();
    let id = store::save(book.db.as_ref().unwrap(), &person, false)?;
    book.refresh(id)?;
    let mut ctx = Ctx::new();
    assert!(book.run_command("contacts.email", &[], &mut ctx));
    assert!(
        matches!(ctx.take_requests().as_slice(),[robotou_core::pane::Request::Run{command,args}] if command.as_str()=="personal.contact_mail" && args==&["person@example.org"])
    );
    book.people[0].fields[2] = "one@example.org,two@example.org".into();
    assert!(book.run_command("contacts.email", &[], &mut ctx));
    assert!(ctx.take_requests().is_empty());
    Ok(())
}

#[test]
fn sender_matches_only_the_email_field_and_never_replaces_a_draft() -> Result<()> {
    let root = crate::test_temp::dir("contact-sender");
    let mut b = Book::new(Some(root.clone()));
    let address = "sender@example.org";
    let mut person = Person::default();
    person.fields[0] = "Alias".into();
    person.fields[6] = address.into();
    let db = b.db.as_ref().unwrap();
    store::save(db, &person, false)?;
    b.open_sender(address)?;
    assert!(matches!(&b.mode,Mode::Edit(form) if form.fields[2].value()==address));
    b.open_sender("other@example.org")?;
    assert!(matches!(&b.mode,Mode::Edit(form) if form.fields[2].value()==address));
    b.press(K::Esc.into());
    b.refresh(0)?;
    assert_eq!(b.people.len(), 1);
    person.fields[2] = address.into();
    let id = store::save(b.db.as_ref().unwrap(), &person, false)?;
    b.open_sender("sender@EXAMPLE.org")?;
    assert_eq!(b.current().unwrap().id(), id);
    person.fields[0] = "Second".into();
    store::save(b.db.as_ref().unwrap(), &person, false)?;
    b.open_sender(address)?;
    assert_eq!(b.visible.len(), 2);
    assert_eq!(b.filter, address);
    b.choose(1);
    let selected = b.current().unwrap().id();
    let mut ctx = Ctx::new();
    assert!(b.run_command("contacts.prefer_sender", &[], &mut ctx));
    let mut b = Book::new(Some(root));
    b.open_sender(address)?;
    assert_eq!(b.current().unwrap().id(), selected);
    assert!(b.filter.is_empty());
    assert!(b.run_command("contacts.clear_sender", &[], &mut ctx));
    b.open_sender(address)?;
    assert_eq!(b.visible.len(), 2);
    b.run_command("contacts.prefer_sender", &[], &mut ctx);
    let mut person = b.current().unwrap().clone();
    person.fields[2] = "new@example.org".into();
    store::save(b.db.as_ref().unwrap(), &person, false)?;
    b.refresh(0)?;
    assert!(b.defaults.is_empty());
    Ok(())
}

#[test]
fn draft_cancel_and_delete_keep_the_original_target_and_ignore_repeats() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut b = Book::new(Some(root.path().into()));
    let mut ctx = Ctx::new();
    for name in ["Ann", "Bo"] {
        b.press(K::Char('n').into());
        b.popup_paste(name, &mut ctx);
        let save = KeyEvent::new(K::Char('s'), M::CONTROL);
        b.handle_key(
            KeyEvent {
                kind: KeyEventKind::Repeat,
                ..save
            },
            &mut ctx,
        );
        assert_eq!(b.unsaved_files().len(), 1);
        b.handle_key(save, &mut ctx);
    }
    b.choose(0);
    b.press(K::Delete.into());
    b.choose(1);
    b.press(K::Char('y').into());
    assert_eq!(b.people.len(), 1);
    assert_eq!(b.current().unwrap().fields[0], "Bo");
    let a = Rect::new(3, 1, 23, 9);
    b.draw(a, &mut Buffer::empty(a));
    let &(row, _) = b
        .hits
        .iter()
        .find(|(_, h)| matches!(h, Hit::Row(0)))
        .unwrap();
    ctx.set_double_click(true);
    b.handle_mouse(
        MouseEvent {
            kind: Mouse::Down(MouseButton::Left),
            column: row.x,
            row: row.y,
            modifiers: M::NONE,
        },
        &mut ctx,
    );
    assert!(b.unsaved_files().is_empty());
    b.popup_paste("X", &mut ctx);
    b.press(K::Esc.into());
    b.popup_paste("Y", &mut ctx);
    assert!(matches!(&b.mode,Mode::Edit(f) if f.discard && f.fields[0].value()=="BoX"));
    assert!(b.menu().is_empty());
    b.press(K::Esc.into());
    assert!(matches!(&b.mode,Mode::Edit(f) if !f.discard));
    b.press(K::Esc.into());
    b.press(K::Char('y').into());
    assert!(b.unsaved_files().is_empty());
    assert_eq!(b.current().unwrap().fields[0], "Bo");
    Ok(())
}

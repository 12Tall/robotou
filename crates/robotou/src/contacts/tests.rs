use super::*;
use robotou_core::graphics;

#[test]
fn contact_form_persistence_and_scannable_card() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("face.png");
    image::RgbImage::from_pixel(25, 30, image::Rgb([111, 22, 33])).save(&path)?;
    let mut b = Book::new(Some(root.path().into()));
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
    let mut b = Book::new(Some(root.path().into()));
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
    assert!(b.run_command("contacts.qr", &[], &mut Ctx::new()));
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

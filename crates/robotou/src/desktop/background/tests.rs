use super::*;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::fs;

fn enabled() -> Background {
    Background::with_settings(Settings {
        enabled: true,
        ..Settings::default()
    })
}

#[test]
fn opt_in_and_invalid_preferences() {
    let mut bg = Background::with_settings(Settings::default());
    assert!(!bg.tick(true, true));
    bg.open();
    assert!(!bg.tick(true, true));
    assert!(bg.work.is_none() && bg.pending.is_none());
    assert_eq!(Settings::parse("invalid"), Settings::default());
    let s = Settings::parse("index=5\nopacity=254\nblur=99\nseconds=0");
    assert_eq!((s.index, s.opacity, s.blur, s.seconds), (0, 100, 12, 30));
    assert_eq!(Settings::parse(&toml::to_string(&s).unwrap()), s);
}

#[test]
fn timer_counts_only_active_time_and_wraps() {
    let mut bg = enabled();
    bg.select(PICTURES.len() - 1);
    let secs = Duration::from_secs;
    assert!(!bg.advance(secs(29), true));
    assert!(!bg.advance(secs(60), false));
    bg.settings.playing = false;
    assert!(!bg.advance(secs(60), true));
    bg.settings.playing = true;
    assert!(bg.advance(secs(1), true));
    assert_eq!(bg.settings.index, 0);
    assert!(bg.need_load);
    assert!(bg.advance(secs(3600), true));
    assert_eq!(bg.settings.index, 1);
}

#[test]
fn all_previews_decode_and_preserve_text_column() {
    let mut bg = enabled();
    bg.pixels(128, 80);
    for (index, pic) in PICTURES.iter().enumerate() {
        bg.select(index);
        let thumb = render::preview(pic);
        assert_eq!(thumb.width().max(thumb.height()), 640);
        assert_eq!(render::thumbnail(pic, 72, 54).len(), 72 * 54);
        let frame = render::compose(bg.frame_key().unwrap(), pic, &thumb);
        assert_eq!(frame.len(), 128 * 80);
        assert!(frame
            .as_chunks::<128>()
            .0
            .iter()
            .all(|r| r[..22].iter().all(|&p| p == paint::BG)));
        assert!(frame.iter().any(|&p| p != paint::BG));
    }
    bg.pixels(usize::MAX, 2);
    assert!(bg.frame_key().is_none());
    bg.pixels(128, 80);
    bg.settings.opacity = 0;
    assert!(bg.frame_key().is_none());
}

#[test]
fn cache_hits_repair_and_offline_fallback() {
    const PNG: &[u8] = include_bytes!("../../../../../assets/icon/robotou-48.png");
    let mut pic = catalog::Picture {
        size: (48, 48),
        bytes: PNG.len(),
        sha256: "b06c8217a17b574836a67f915ebe2f9a687c07fda4b60c1e6d6c9015df127bac",
        ..PICTURES[0]
    };
    let tmp = tempfile::tempdir().unwrap();
    let dir = Some(tmp.path());
    let download = |_: &catalog::Picture| Some(PNG.to_vec());
    assert_eq!(
        cache::load(&pic, dir, download).unwrap().1,
        Origin::Download
    );
    assert_eq!(
        cache::load(&pic, dir, |_| panic!("cache hit should not fetch"))
            .unwrap()
            .1,
        Origin::Disk
    );
    let file = tmp.path().join(format!("{}.png", pic.sha256));
    fs::write(&file, vec![0; PNG.len()]).unwrap();
    assert!(cache::load(&pic, dir, |_| None).is_none());
    assert!(cache::load(&pic, dir, |_| Some(vec![0; PNG.len() + 1])).is_none());
    assert_eq!(
        cache::load(&pic, dir, download).unwrap().1,
        Origin::Download
    );
    assert_eq!(fs::read(file).unwrap(), PNG);
    assert_eq!(cache::load(&pic, None, download).unwrap().1, Origin::Memory);
    pic.size = (1, 1);
    assert!(cache::load(&pic, None, download).is_none());
}

#[test]
fn clear_leaves_unrelated_files_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join(format!("{}.png", PICTURES[2].sha256));
    let keep = tmp.path().join("other.png");
    fs::write(&file, b"bad").unwrap();
    fs::write(&keep, b"user").unwrap();
    cache::clear(tmp.path()).unwrap();
    cache::clear(tmp.path()).unwrap();
    assert!(!file.exists());
    assert_eq!(fs::read(keep).unwrap(), b"user");
}

#[test]
fn old_results_cannot_replace_current_selection() {
    let mut bg = enabled();
    bg.pixels(80, 60);
    let (tx, rx) = mpsc::channel();
    bg.work = Some(Work::Read(0, rx));
    tx.send(Some((RgbaImage::new(1, 1), Origin::Disk))).unwrap();
    let (tx, rx) = mpsc::channel();
    bg.pending = Some((bg.frame_key().unwrap(), rx));
    tx.send(vec![0; 80 * 60]).unwrap();
    bg.select(1);
    bg.tick(false, false);
    assert!(bg.need_load && bg.work.is_none() && bg.image.is_none());
    assert!(bg.pending.is_none() && bg.pixels(80, 60).is_none());
}

#[test]
fn panel_handles_repeat_confirmation_and_escape() {
    let mut bg = Background::with_settings(Settings::default());
    let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
    let press = |bg: &mut Background, code| {
        let handled = bg.input(&key(code), (0, 0));
        bg.save_at = None; // No writes to the user's profile in unit tests.
        handled
    };
    assert!(!press(&mut bg, KeyCode::Enter));
    bg.open();
    assert!(press(&mut bg, KeyCode::Enter));
    let mut repeat = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    repeat.kind = KeyEventKind::Repeat;
    bg.input(&Event::Key(repeat), (0, 0));
    assert!(bg.settings.enabled);
    for _ in 0..2 {
        press(&mut bg, KeyCode::BackTab);
    }
    press(&mut bg, KeyCode::Enter);
    assert!(bg.panel.confirming());
    assert!(!bg.advance(Duration::from_secs(60), true));
    press(&mut bg, KeyCode::Enter);
    assert!(!bg.clear_pending);
    press(&mut bg, KeyCode::Enter);
    press(&mut bg, KeyCode::Right);
    press(&mut bg, KeyCode::Enter);
    assert!(bg.clear_pending && !bg.need_load);
    assert!(press(&mut bg, KeyCode::Esc));
    assert!(!press(&mut bg, KeyCode::Esc));
}

#[test]
fn dismissing_panel_consumes_the_whole_click() {
    use ratatui::crossterm::event::{MouseButton::Left, MouseEvent, MouseEventKind::*};
    let mut bg = Background::with_settings(Settings::default());
    bg.open();
    let mouse = |kind| {
        Event::Mouse(MouseEvent {
            kind,
            column: 90,
            row: 40,
            modifiers: KeyModifiers::NONE,
        })
    };
    for kind in [Down(Left), Drag(Left), Up(Left)] {
        assert!(bg.input(&mouse(kind), (900, 400)));
    }
    assert!(!bg.input(&mouse(Down(Left)), (900, 400)));
}

#[test]
fn cropped_portrait_sides_fade_into_the_canvas() {
    let mut bg = enabled();
    bg.pixels(1000, 600);
    let white = RgbaImage::from_pixel(8, 8, image::Rgba([255; 4]));
    let portrait = PICTURES
        .iter()
        .find(|p| matches!(p.layout, catalog::Layout::Portrait))
        .unwrap();
    let frame = render::compose(bg.frame_key().unwrap(), portrait, &white);
    // The 498px square is centered at x=710. Both edges fade, the center stays visible.
    assert_eq!(frame[461], paint::BG);
    assert_eq!(frame[958], paint::BG);
    assert_ne!(frame[710], paint::BG);
}

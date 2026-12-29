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
    let s = Settings::parse("index=99\nopacity=254\nblur=99\nseconds=0");
    assert_eq!((s.index, s.opacity, s.blur, s.seconds), (0, 100, 12, 30));
    assert_eq!(Settings::parse(&toml::to_string(&s).unwrap()), s);
}

#[test]
fn timer_counts_only_active_time_and_wraps() {
    let mut bg = enabled();
    bg.select(4);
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
        assert_eq!(
            thumb.width().max(thumb.height()),
            if index < 5 { 640 } else { 480 }
        );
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
    let fish = tmp.path().join(format!("{}.png", PICTURES[5].sha256));
    fs::write(&fish, b"cached fish").unwrap();
    let keep = tmp.path().join("other.png");
    fs::write(&file, b"bad").unwrap();
    fs::write(&keep, b"user").unwrap();
    cache::clear(tmp.path(), &Gallery::default()).unwrap();
    cache::clear(tmp.path(), &Gallery::default()).unwrap();
    assert!(!file.exists() && !fish.exists());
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

#[test]
fn both_collections_are_stable_and_rotate_independently() {
    assert_eq!(PICTURES.len(), 10);
    let mut hashes = std::collections::HashSet::new();
    for (i, pic) in PICTURES.iter().enumerate() {
        assert!(hashes.insert(pic.sha256));
        assert_eq!(pic.sha256.len(), 64);
        assert!(pic.sha256.bytes().all(|v| v.is_ascii_hexdigit()));
        assert!(pic.bytes < 4 * 1024 * 1024 && pic.size.0 >= 1024 && pic.size.1 >= 1024);
        let s = Settings::parse(&format!("enabled=true\nindex={i}"));
        assert_eq!(s.index, i);
        let mut bg = Background::with_settings(s);
        bg.pixels(200, 120);
        let old_key = bg.frame_key().unwrap();
        assert!(bg.advance(Duration::from_secs(30), true));
        assert_eq!(bg.settings.index, i / 5 * 5 + (i + 1) % 5);
        assert_ne!(old_key, bg.frame_key().unwrap());
    }
}

#[test]
fn switching_collections_drops_late_original_and_render() {
    let mut bg = enabled();
    bg.pixels(32, 32);
    let (image, read) = mpsc::channel();
    let (frame, composed) = mpsc::channel();
    bg.work = Some(Work::Read(0, read));
    bg.pending = Some((bg.frame_key().unwrap(), composed));
    bg.select(5);
    image
        .send(Some((RgbaImage::new(1, 1), Origin::Disk)))
        .unwrap();
    frame.send(vec![123; 1024]).unwrap();
    bg.tick(false, false);
    assert!(bg.image.is_none() && bg.need_load);
    assert_eq!(bg.frame_key().unwrap().index, 5);
    assert!(bg.pixels(32, 32).is_none());
}

#[test]
fn title_heart_targets_displayed_slide_and_does_not_intercept_workspace_input() {
    let mut bg = enabled();
    assert!(bg.heart().is_none());
    bg.pixels(32, 32);
    bg.frame = Some((bg.frame_key().unwrap(), vec![0; 1024]));
    assert!(bg.likes.tick(Duration::from_secs(910), true));
    assert!(bg.heart().unwrap().highlight);
    assert!(!bg.input(
        &Event::Key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE)),
        (0, 0)
    ));
    bg.select(1);
    assert_eq!(bg.heart().unwrap().index, 0);
    for _ in 0..7 {
        bg.like_visible(0);
    }
    bg.save_at = None;
    assert_eq!(bg.heart().unwrap().count, 7);
    assert!(!bg.heart().unwrap().highlight);
    bg.frame = Some((bg.frame_key().unwrap(), vec![0; 1024]));
    bg.like_visible(0);
    assert!(bg.save_at.is_none());
    assert_eq!(bg.heart().unwrap().count, 0);
    bg.settings.enabled = false;
    assert!(bg.heart().is_none());
}

#[test]
fn keyboard_like_has_no_rating_keys_or_auto_repeat() {
    let mut bg = enabled();
    bg.open();
    let press = |bg: &mut Background, code, kind| {
        let mut k = KeyEvent::new(code, KeyModifiers::NONE);
        k.kind = kind;
        assert!(bg.input(&Event::Key(k), (0, 0)));
        bg.save_at = None;
    };
    for _ in 0..8 {
        press(&mut bg, KeyCode::Tab, KeyEventKind::Press);
    }
    press(&mut bg, KeyCode::Enter, KeyEventKind::Press);
    press(&mut bg, KeyCode::Enter, KeyEventKind::Repeat);
    press(&mut bg, KeyCode::Char('5'), KeyEventKind::Press);
    assert_eq!(bg.likes.count(PICTURES[0].sha256), 1);
}

#[test]
fn failed_gallery_refresh_preserves_the_selection_and_backs_off() {
    let mut bg = enabled();
    bg.select(GROUP + 1);
    let (tx, rx) = mpsc::channel();
    bg.refreshing = Some(rx);
    tx.send(None).unwrap();
    assert!(bg.poll_discovery(true));
    assert!(!bg.poll_discovery(true));
    assert_eq!(bg.settings.index, GROUP + 1);
    assert!(bg.next_refresh > discovery::now());
}

#[test]
fn failed_original_retries_after_cooldown_without_changing_the_slide() {
    let mut bg = enabled();
    bg.settings.playing = false;
    bg.need_load = false;
    let (tx, rx) = mpsc::channel();
    bg.work = Some(Work::Read(0, rx));
    tx.send(None).unwrap();
    assert!(bg.poll_io(true));
    assert!(bg.work.is_none() && bg.need_fetch && bg.offline());
    assert!(!bg.loading());
    bg.retry_at = Some(Instant::now());
    assert!(bg.loading());
    assert_eq!(bg.settings.index, 0);
}

#[test]
fn source_click_center_and_lower_edge_do_not_move_the_slider() {
    use ratatui::crossterm::event::{MouseButton::Left, MouseEvent, MouseEventKind::*};
    let mut bg = Background::with_settings(Settings::default());
    bg.open();
    let mut painter = paint::Painter::new();
    let mut pixels = vec![0; 1280 * 800];
    bg.draw_panel(&mut painter, &mut pixels, 1280, 9);
    let mouse = |kind| {
        Event::Mouse(MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })
    };
    for (y, index) in [(557, 5), (565, 0)] {
        for kind in [Down(Left), Up(Left)] {
            assert!(bg.input(&mouse(kind), (1030, y)));
            bg.save_at = None;
        }
        assert_eq!(bg.settings.index, index);
        assert_eq!(bg.settings.opacity, 52);
    }
}

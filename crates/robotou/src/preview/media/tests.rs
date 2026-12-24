use super::*;
use std::{fs, sync::Arc};

#[test]
fn media_formats_do_not_claim_source_files_or_database_paths() {
    for name in [
        "clip.MP4",
        "clip.Mov",
        "show.mkv",
        "sound.WAV",
        "music.flac",
        "sound.m4a",
        "video.webm",
        "radio.m3u",
        "live.m3u8",
    ] {
        assert!(supported(Path::new(name)), "{name}");
    }
    for name in [
        "data.db",
        "src.ts",
        "README.md",
        "photo.jpg",
        "clip.mp4.txt",
    ] {
        assert!(!supported(Path::new(name)));
    }
}

#[test]
fn remote_media_is_held_only_by_its_tab() {
    let read: ReadFile = Arc::new(|limit| {
        assert_eq!(limit, 128 * 1024 * 1024);
        Ok(vec![11, 22])
    });
    let Loaded::Track(track) = source::load(Path::new("clip.mp4"), Some(read), None).unwrap()
    else {
        panic!()
    };
    let path = PathBuf::from(&track.source);
    assert_eq!(fs::read(&path).unwrap(), vec![11, 22]);
    drop(track);
    assert!(!path.exists());
}

#[test]
fn local_hls_reads_only_listed_sibling_segments() {
    let root = tempfile::tempdir().unwrap();
    let list = root.path().join("list.m3u8");
    fs::write(root.path().join("one.ts"), b"a").unwrap();
    fs::write(root.path().join("two.ts"), b"b").unwrap();
    fs::write(&list,"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2,\none.ts\n#EXTINF:2,\ntwo.ts\n#EXT-X-ENDLIST\n").unwrap();
    let Loaded::Track(track) = source::load(&list, None, None).unwrap() else {
        panic!()
    };
    assert_eq!(fs::read(&track.source).unwrap(), b"ab");
    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join("escape.ts"), b"no").unwrap();
    std::os::unix::fs::symlink(
        other.path().join("escape.ts"),
        root.path().join("outside.ts"),
    )
    .unwrap();
    assert!(source::entry(&list, "outside.ts").is_err());
    fs::write(root.path().join("init.mp4"), b"header").unwrap();
    fs::write(root.path().join("one.m4s"), b"part").unwrap();
    let hls = |name: &str| {
        format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"{name}\"\n#EXTINF:2,\none.m4s\n#EXT-X-ENDLIST\n")
    };
    fs::write(&list, hls("init.mp4")).unwrap();
    let Loaded::Track(track) = source::load(&list, None, None).unwrap() else {
        panic!()
    };
    assert_eq!(fs::read(&track.source).unwrap(), b"headerpart");
    for bad in [
        "../init.mp4",
        "https://invalid/init.mp4",
        "/etc/init.mp4",
        "init.mp4\",BYTERANGE=\"1@0",
    ] {
        assert!(playlist::parse(&hls(bad)).is_err());
    }
}

#[test]
fn list_selection_and_paste_never_auto_connect_or_show_url_parameters() {
    let mut view = Media::new("test.m3u".into(), false);
    let entries = vec![
        Entry {
            source: "https://example.invalid/test.m3u8?key=private".into(),
            title: "Channel".into(),
        },
        Entry {
            source: "track.wav".into(),
            title: String::new(),
        },
    ];
    view.loaded(Ok(Loaded::Entries(entries)));
    let mut ctx = Ctx::new();
    let area = Rect::new(4, 3, 42, 8);
    let mut buf = Buffer::empty(area);
    view.render(area, &mut buf, true, &mut vec![]);
    let text = buf
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>();
    assert!(!text.contains("private"));
    assert!(text.contains("Channel"));
    view.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), &mut ctx);
    assert_eq!(view.selected, 1);
    assert!(view.decoder.is_none() && view.load.is_none());
    let mut stream = Media::new("stream".into(), true);
    stream.popup_paste("https://example.invalid/feed?key=private", &mut ctx);
    let mut buf = Buffer::empty(area);
    stream.render(area, &mut buf, true, &mut vec![]);
    assert!(!buf
        .content
        .iter()
        .map(|cell| cell.symbol())
        .collect::<String>()
        .contains("private"));
    assert!(stream.decoder.is_none());
    assert!(source::network("file:///tmp/private").is_err());
    assert!(source::network("https://abc:xyz@example.invalid/").is_err());
}

#[test]
fn playback_surface_scales_and_does_not_overdraw_small_editor_tabs() {
    let mut view = Media::new("test.mp4".into(), false);
    for (w, h) in [(1, 1), (5, 5), (15, 6), (65, 10), (110, 24)] {
        let area = Rect::new(4, 5, w, h);
        let mut buf = Buffer::empty(area);
        view.status = Status {
            seekable: true,
            position: 31.,
            duration: 90.,
            ..Default::default()
        };
        if h > 2 {
            view.controls(&mut buf, area);
        }
        assert!(view
            .buttons
            .iter()
            .all(|(r, _)| area.contains((r.x, r.y).into()) && r.right() <= area.right()));
        let (x, y) = screen_size(area);
        assert!((1..=1920).contains(&x) && (1..=1080).contains(&y));
    }
    assert_eq!(clock(3751.), "1:02:31");
}

#[test]
#[ignore = "isolated desktop cell size"]
fn media_uses_one_editor_tab_and_stream_does_not_persist_url() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            graphics::set_cell_size(None);
        }
    }
    let _reset = Reset;
    graphics::set_cell_size(Some((9, 18)));
    let dir = tempfile::tempdir().unwrap();
    let mut app = crate::app::App::new_with_root(dir.path());
    let editor = app.focused_id();
    let before = app.ws.active_tab().layout.pane_ids();
    for name in ["video.MP4", "test.m3u8", "sound.mp3", "sample.png"] {
        let path = dir.path().join(name);
        fs::write(&path, b"dummy").unwrap();
        app.open_file(path.clone());
        app.open_file(path.clone());
        assert_eq!(app.focused_id(), editor);
        assert_eq!(
            app.panes[&editor].preview_selection(),
            Some(path.clone()),
            "{name}"
        );
        assert_eq!(
            app.panes[&editor]
                .open_file_paths()
                .iter()
                .filter(|p| *p == &path)
                .count(),
            1
        );
    }
    app.execute("file.stream", vec![]).unwrap();
    app.panes.get_mut(&editor).unwrap().popup_paste(
        "https://example.invalid/a.m3u8?key=private",
        &mut Ctx::new(),
    );
    assert!(!app.panes[&editor]
        .save_state()
        .to_string()
        .contains("private"));
    assert_eq!(app.ws.active_tab().layout.pane_ids(), before);
}

#[test]
fn sequential_playback_is_opt_in_never_connects_and_pauses_when_hidden() {
    let mut media = Media::new("list.m3u".into(), false);
    media.entries = ["intro.wav", "https://example.invalid/stream", "outro.wav"]
        .into_iter()
        .map(|s| Entry {
            title: String::new(),
            source: s.to_owned(),
        })
        .collect();
    assert!(!media.advance());
    media.continuous = true;
    assert!(!media.advance());
    media.selected = 1;
    media.visible = false;
    assert!(!media.advance());
    media.visible = true;
    assert!(media.advance());
    assert_eq!(media.selected, 2);
    assert!(media.start_playing);
    media.set_preview_visible(false);
    assert!(!media.start_playing);
}

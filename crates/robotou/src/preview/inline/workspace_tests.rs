use super::*;
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use robotou_core::{Ctx, Handled, Pane, Request};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

fn wait_ready(viewer: &mut Viewer) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !viewer.poll() {
        assert!(Instant::now() < deadline, "desktop image preview timed out");
        std::thread::sleep(Duration::from_millis(3));
    }
    assert!(viewer.error.is_none(), "{:?}", viewer.error);
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn desktop_image_pane_exposes_its_file_and_handles_view_controls() {
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let image = RgbImage::from_fn(640, 320, |x, y| image::Rgb([x as u8, y as u8, 40]));
    let bytes = pixels::png(&image).unwrap();
    let mut viewer = Viewer::new(
        Source::Local(Arc::new(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
            Ok(bytes.clone())
        })),
        "desktop.png".into(),
        0,
    )
    .unwrap();
    viewer.screen = Rect::new(0, 0, 40, 12);
    viewer.display = Display {
        protocol: Protocol::Desktop,
        cell: (8, 16),
    };
    viewer.view = View {
        width: 320,
        height: 160,
        ..View::default()
    };
    viewer.submit();
    wait_ready(&mut viewer);
    assert_eq!(
        viewer.ready.as_ref().unwrap().shape,
        Shape {
            source: (640, 320),
            origin: (0, 0),
            crop: (640, 320),
            size: (320, 160),
            scale: 500,
        }
    );
    let (width, height, rgb) = viewer.desktop_image().unwrap();
    assert_eq!((width, height), (320, 160));
    assert_eq!(rgb.len(), 320 * 160 * 3);

    let path = PathBuf::from("/workspace/assets/desktop.png");
    let mut pane = ImagePane {
        viewer,
        path: path.clone(),
    };
    assert!(pane.title().starts_with("desktop.png · "));
    assert_eq!(pane.open_file_paths(), [path]);

    let mut ctx = Ctx::new();
    assert_eq!(
        pane.handle_key(KeyCode::Char('+').into(), &mut ctx),
        Handled::Yes
    );
    assert_eq!(pane.viewer.view.zoom, 750);
    assert_eq!(
        pane.handle_key(KeyCode::Char('1').into(), &mut ctx),
        Handled::Yes
    );
    assert_eq!(pane.viewer.view.zoom, 1000);
    assert_eq!(
        pane.handle_key(KeyCode::Char('f').into(), &mut ctx),
        Handled::Yes
    );
    assert_eq!(
        pane.viewer.view,
        View {
            width: 320,
            height: 160,
            ..View::default()
        }
    );

    assert_eq!(
        pane.handle_key(KeyCode::F(5).into(), &mut ctx),
        Handled::Yes
    );
    assert!(pane.viewer.ready.is_none());
    pane.viewer.submit();
    wait_ready(&mut pane.viewer);
    assert_eq!(reads.load(Ordering::Relaxed), 2);

    assert_eq!(
        pane.handle_key(KeyCode::Char('1').into(), &mut ctx),
        Handled::Yes
    );
    assert_eq!(
        pane.handle_mouse(mouse(MouseEventKind::ScrollUp, 20, 6), &mut ctx),
        Handled::Yes
    );
    assert_eq!(pane.viewer.view.zoom, 1500);
    assert_eq!(
        pane.handle_mouse(mouse(MouseEventKind::ScrollDown, 20, 6), &mut ctx),
        Handled::Yes
    );
    assert_eq!(pane.viewer.view.zoom, 1000);

    assert_eq!(
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 20, 6),
            &mut ctx,
        ),
        Handled::Yes
    );
    assert_eq!(
        pane.handle_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 15, 4),
            &mut ctx,
        ),
        Handled::Yes
    );
    assert_eq!(pane.viewer.view.center, Some((360, 192)));

    let view = pane.viewer.view;
    let display = pane.viewer.display;
    let area = pane.viewer.screen;
    let cancel = pane.viewer.worker.as_ref().unwrap().current.clone();
    pane.set_preview_visible(true);
    assert!(pane.viewer.ready.is_some());
    pane.set_preview_visible(false);
    assert_eq!(cancel.load(Ordering::Acquire), 0);
    assert!(pane.viewer.ready.is_none() && pane.viewer.worker.is_none());
    pane.set_preview_visible(true);
    assert!(!pane.tick());
    assert_eq!(reads.load(Ordering::Relaxed), 2);
    pane.viewer
        .draw(area, &mut Buffer::empty(area), display, true);
    wait_ready(&mut pane.viewer);
    assert_eq!(reads.load(Ordering::Relaxed), 3);
    assert_eq!(pane.viewer.view, view);

    let close = pane.viewer.visible_buttons().next().unwrap().0;
    let click = MouseEventKind::Down(MouseButton::Left);
    assert!(!pane.viewer.mouse(mouse(click, close.end, 11)));
    assert!(pane.viewer.mouse(mouse(click, close.start, 11)));
    pane.viewer.screen.width = close.end - 1;
    assert!(!pane.viewer.mouse(mouse(click, close.start, 11)));
    assert_eq!(pane.handle_key(KeyCode::Esc.into(), &mut ctx), Handled::Yes);
    assert!(ctx.take_requests().iter().any(|request| matches!(
        request,
        Request::Run { command, args }
            if command.as_str() == "editor.close_tab" && args.is_empty()
    )));
}

//! The UI thread owns the window. Tray callbacks can only request existing UI actions.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Show,
    Quit,
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn logo() -> Option<image::RgbaImage> {
    image::load_from_memory(include_bytes!("../../../../assets/icon/robotou-48.png"))
        .ok()
        .map(|icon| icon.into_rgba8())
}

pub(super) use platform::Tray;

#[cfg(target_os = "linux")]
mod platform {
    use super::{logo, Action};
    use ksni::blocking::{Handle, TrayMethods};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    };

    struct Item {
        online: Arc<AtomicBool>,
        actions: mpsc::SyncSender<Action>,
        icon: ksni::Icon,
        show: String,
        quit: String,
    }
    impl ksni::Tray for Item {
        fn id(&self) -> String {
            "robotou".into()
        }
        fn title(&self) -> String {
            "Robotou".into()
        }
        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![self.icon.clone()]
        }
        fn activate(&mut self, _: i32, _: i32) {
            let _ = self.actions.try_send(Action::Show);
        }
        fn watcher_online(&self) {
            self.online.store(true, Ordering::Release);
        }
        fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
            self.online.store(false, Ordering::Release);
            true
        }
        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            use ksni::menu::StandardItem;
            [
                (self.show.clone(), Action::Show),
                (self.quit.clone(), Action::Quit),
            ]
            .into_iter()
            .map(|(label, action)| {
                StandardItem {
                    label,
                    activate: Box::new(move |item: &mut Self| {
                        let _ = item.actions.try_send(action);
                    }),
                    ..Default::default()
                }
                .into()
            })
            .collect()
        }
    }

    pub(crate) struct Tray {
        actions: mpsc::Receiver<Action>,
        online: Arc<AtomicBool>,
        pending: mpsc::Receiver<Handle<Item>>,
        handle: Option<Handle<Item>>,
    }

    impl Tray {
        pub(in crate::desktop) fn start() -> Option<Self> {
            use robotou_core::t;
            let mut icon = logo()?;
            for pixel in icon.pixels_mut() {
                pixel.0.rotate_right(1);
            }
            let (tx, actions) = mpsc::sync_channel(8);
            let (ready, pending) = mpsc::sync_channel(1);
            let online = Arc::new(AtomicBool::new(true));
            let item = Item {
                online: online.clone(),
                actions: tx,
                icon: ksni::Icon {
                    width: icon.width() as i32,
                    height: icon.height() as i32,
                    data: icon.into_raw(),
                },
                show: t!("Show Robotou"),
                quit: t!("Quit"),
            };
            // A missing or slow session bus must never delay the first window.
            std::thread::Builder::new()
                .name("tray-register".into())
                .spawn(move || {
                    if let Ok(handle) = item.spawn() {
                        let _ = ready.send(handle);
                    }
                })
                .ok()?;
            Some(Self {
                actions,
                online,
                pending,
                handle: None,
            })
        }
        pub(in crate::desktop) fn available(&mut self) -> bool {
            if self.handle.is_none() {
                self.handle = self.pending.try_recv().ok();
            }
            self.online.load(Ordering::Acquire)
                && self.handle.as_ref().is_some_and(|h| !h.is_closed())
        }
        pub(in crate::desktop) fn poll(&self) -> Option<Action> {
            self.actions.try_recv().ok()
        }
    }
    impl Drop for Tray {
        fn drop(&mut self) {
            if let Some(handle) = &self.handle {
                let _ = handle.shutdown();
            }
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
mod platform {
    use super::{logo, Action};
    use robotou_core::t;
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuId, MenuItem},
        Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    pub(crate) struct Tray {
        icon: TrayIcon,
        show: MenuId,
        quit: MenuId,
    }
    impl Tray {
        pub(in crate::desktop) fn start() -> Option<Self> {
            let pixels = logo()?;
            let (w, h) = pixels.dimensions();
            let image = Icon::from_rgba(pixels.into_raw(), w, h).ok()?;
            let show = MenuItem::new(t!("Show Robotou"), true, None);
            let quit = MenuItem::new(t!("Quit"), true, None);
            let menu = Menu::with_items(&[&show, &quit]).ok()?;
            let icon = TrayIconBuilder::new()
                .with_icon(image)
                .with_tooltip("Robotou")
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .build()
                .ok()?;
            Some(Self {
                icon,
                show: show.id().clone(),
                quit: quit.id().clone(),
            })
        }
        pub(in crate::desktop) fn available(&mut self) -> bool {
            true
        }
        pub(in crate::desktop) fn poll(&self) -> Option<Action> {
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == self.quit {
                    return Some(Action::Quit);
                }
                if event.id == self.show {
                    return Some(Action::Show);
                }
            }
            while let Ok(event) = TrayIconEvent::receiver().try_recv() {
                if matches!(event, TrayIconEvent::Click { ref id, button: MouseButton::Left, button_state: MouseButtonState::Up, .. } if id == self.icon.id())
                {
                    return Some(Action::Show);
                }
            }
            None
        }
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod platform {
    pub(crate) struct Tray;
    impl Tray {
        pub(in crate::desktop) fn start() -> Option<Self> {
            None
        }
        pub(in crate::desktop) fn available(&mut self) -> bool {
            false
        }
        pub(in crate::desktop) fn poll(&self) -> Option<super::Action> {
            None
        }
    }
}

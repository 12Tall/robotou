//! The UI thread owns the window. Tray callbacks can only request existing UI actions.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Show,
    Notifications,
    Quit,
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn logo() -> Option<image::RgbaImage> {
    image::load_from_memory(include_bytes!("../../../../assets/icon/robotou-48.png"))
        .ok()
        .map(|icon| icon.into_rgba8())
}

pub(super) use platform::Tray;

use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Indicator {
    current: Option<(usize, &'static str)>,
    lit: bool,
    next: Option<Instant>,
}

impl Indicator {
    pub(super) fn update<'a>(
        &mut self,
        tray: &mut Tray,
        notices: impl Iterator<Item = &'a crate::notices::Notice>,
        now: Instant,
    ) {
        if !tray.available() {
            return;
        }
        let mut count = 0;
        let current = notices
            .inspect(|_| count += 1)
            .max_by_key(|n| n.occurred_at)
            .map(|n| (count, n.module));
        if current == self.current && self.next.is_none_or(|next| now < next) {
            return;
        }
        let lit = current.is_some() && (!self.lit || self.current != current);
        let hint = current.map(|(n, module)| {
            robotou_core::t!(
                "{n} pending · Latest from {source}",
                n,
                source = robotou_core::i18n::tr(module)
            )
        });
        if tray.display(lit, hint) {
            self.current = current;
            self.lit = lit;
            self.next = current.map(|_| now + Duration::from_millis(650));
        }
    }
}

// Keep the carrot recognizable and clickable throughout the pulse.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn marked(mut icon: image::RgbaImage) -> image::RgbaImage {
    for (x, y, pixel) in icon.enumerate_pixels_mut() {
        let d = (x as i32 - 36).pow(2) + (y as i32 - 11).pow(2);
        if d <= 121 {
            *pixel = image::Rgba(if d <= 81 {
                [239, 50, 69, 255]
            } else {
                [255; 4]
            });
        }
    }
    icon
}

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
        icons: [ksni::Icon; 2],
        lit: bool,
        hint: Option<String>,
        show: String,
        notifications: String,
        quit: String,
    }
    impl ksni::Tray for Item {
        fn id(&self) -> String {
            "robotou".into()
        }
        fn title(&self) -> String {
            self.hint
                .as_ref()
                .map_or_else(|| "Robotou".into(), |hint| format!("Robotou · {hint}"))
        }
        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: "Robotou".into(),
                description: self.hint.clone().unwrap_or_default(),
                ..Default::default()
            }
        }
        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![self.icons[self.lit as usize].clone()]
        }
        fn activate(&mut self, _: i32, _: i32) {
            let action = if self.hint.is_some() {
                Action::Notifications
            } else {
                Action::Show
            };
            let _ = self.actions.try_send(action);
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
                (
                    self.hint.as_ref().map_or_else(
                        || self.notifications.clone(),
                        |hint| format!("{} · {hint}", self.notifications),
                    ),
                    Action::Notifications,
                ),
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
        updates: mpsc::SyncSender<(bool, Option<String>)>,
        handle: Option<Handle<Item>>,
    }

    impl Tray {
        pub(in crate::desktop) fn start() -> Option<Self> {
            use robotou_core::t;
            let icon = logo()?;
            let icons = [icon.clone(), super::marked(icon)].map(|mut icon| {
                for pixel in icon.pixels_mut() {
                    pixel.0.rotate_right(1);
                }
                ksni::Icon {
                    width: icon.width() as i32,
                    height: icon.height() as i32,
                    data: icon.into_raw(),
                }
            });
            let (updates, frames) = mpsc::sync_channel(1);
            let (tx, actions) = mpsc::sync_channel(8);
            let (ready, pending) = mpsc::sync_channel(1);
            let online = Arc::new(AtomicBool::new(true));
            let item = Item {
                online: online.clone(),
                actions: tx,
                icons,
                lit: false,
                hint: None,
                show: t!("Show Robotou"),
                notifications: t!("Pending notifications"),
                quit: t!("Quit"),
            };
            // A missing or slow session bus must never delay the first window.
            std::thread::Builder::new()
                .name("tray-register".into())
                .spawn(move || {
                    if let Ok(handle) = item.spawn() {
                        if ready.send(handle.clone()).is_err() {
                            let _ = handle.shutdown();
                            return;
                        }
                        // Handle::update waits for D-Bus. Keep it off the event loop.
                        for (lit, hint) in frames {
                            if handle
                                .update(|item| {
                                    item.lit = lit;
                                    item.hint = hint;
                                })
                                .is_none()
                            {
                                break;
                            }
                        }
                    }
                })
                .ok()?;
            Some(Self {
                actions,
                online,
                pending,
                updates,
                handle: None,
            })
        }
        pub(super) fn display(&self, lit: bool, hint: Option<String>) -> bool {
            self.updates.try_send((lit, hint)).is_ok()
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
        show: MenuItem,
        images: [Icon; 2],
        hint: Option<String>,
        quit: MenuId,
    }
    impl Tray {
        pub(in crate::desktop) fn start() -> Option<Self> {
            let pixels = logo()?;
            let (w, h) = pixels.dimensions();
            let dot = Icon::from_rgba(super::marked(pixels.clone()).into_raw(), w, h).ok()?;
            let image = Icon::from_rgba(pixels.into_raw(), w, h).ok()?;
            let show = MenuItem::new(t!("Show Robotou"), true, None);
            let quit = MenuItem::new(t!("Quit"), true, None);
            let menu = Menu::with_items(&[&show, &quit]).ok()?;
            let icon = TrayIconBuilder::new()
                .with_icon(image.clone())
                .with_tooltip("Robotou")
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .build()
                .ok()?;
            Some(Self {
                icon,
                show,
                images: [image, dot],
                hint: None,
                quit: quit.id().clone(),
            })
        }
        pub(super) fn display(&mut self, lit: bool, hint: Option<String>) -> bool {
            if self.hint != hint {
                let suffix = hint.as_ref().map(|s| format!(" · {s}")).unwrap_or_default();
                let _ = self.icon.set_tooltip(Some(format!("Robotou{suffix}")));
                self.show
                    .set_text(format!("{}{suffix}", t!("Show Robotou")));
                self.hint = hint;
            }
            let _ = self.icon.set_icon(Some(self.images[lit as usize].clone()));
            true
        }
        pub(in crate::desktop) fn available(&mut self) -> bool {
            true
        }
        pub(in crate::desktop) fn poll(&self) -> Option<Action> {
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == self.quit {
                    return Some(Action::Quit);
                }
                if &event.id == self.show.id() {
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
        pub(super) fn display(&self, _: bool, _: Option<String>) -> bool {
            false
        }
        pub(in crate::desktop) fn available(&mut self) -> bool {
            false
        }
        pub(in crate::desktop) fn poll(&self) -> Option<super::Action> {
            None
        }
    }
}

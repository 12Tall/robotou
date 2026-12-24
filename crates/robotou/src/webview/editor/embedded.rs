//! Trusted file editor only. No workspace HTML is ever loaded in this view.
//! Only the app thread can apply a save. Resource reads run on a bounded worker.
use super::*;
use serde_json::json;
use winit::window::Window;

#[cfg(target_os = "linux")]
#[path = "wayland.rs"]
mod wayland;

pub(super) struct Embedded {
    web: wry::WebView,
    #[cfg(target_os = "linux")]
    surface: wayland::Surface,
    area: Option<Rect>,
    messages: mpsc::Receiver<String>,
    queries: mpsc::SyncSender<ResourceQuery>,
    replies: mpsc::Receiver<String>,
    loaded: mpsc::Receiver<()>,
    ready: bool,
    start: Option<String>,
    started: bool,
    opened: std::time::Instant,
}

impl Embedded {
    pub(super) fn new(
        parent: &Window,
        title: String,
        body: String,
        mut picker: Option<Picker>,
        mut images: crate::preview::linked::EditorImages,
        keys: serde_json::Value,
    ) -> Result<Self> {
        let (send, messages) = mpsc::sync_channel(16);
        let (load, loaded) = mpsc::sync_channel(1);
        #[cfg(target_os = "linux")]
        let surface = wayland::Surface::new(parent)?;
        #[cfg(windows)]
        let mut context = {
            let dirs =
                directories::ProjectDirs::from("", "", "robotou").context("missing local cache")?;
            wry::WebContext::new(Some(dirs.cache_dir().join("WebView2")))
        };
        #[cfg(windows)]
        let base = {
            use wry::WebViewBuilderExtWindows;
            WebViewBuilder::new_with_web_context(&mut context)
                .with_browser_accelerator_keys(false)
                .with_default_context_menus(false)
        };
        #[cfg(not(windows))]
        let base = WebViewBuilder::new();
        let builder = builder(base)
            .with_navigation_handler(|url| url == "about:blank")
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, wry::PageLoadEvent::Finished) {
                    let _ = load.try_send(());
                }
            })
            .with_ipc_handler(move |msg| {
                if msg.body().len() <= 10 << 20 {
                    let _ = send.try_send(msg.into_body());
                }
            });
        #[cfg(target_os = "linux")]
        let web = surface.build(builder)?;
        #[cfg(not(target_os = "linux"))]
        let web = builder.with_visible(false).build_as_child(parent)?;
        web.load_html(PAGE)?;
        let (queries, requests) = mpsc::sync_channel(4);
        let (response, replies) = mpsc::sync_channel(4);
        std::thread::spawn(move || {
            let data = json!({"zh":robotou_core::i18n::current().code()=="zh-CN",
                "title":title,"file":true,"browse":picker.is_some(),"body":body,"tabKeys":keys,
                "images":images(crate::preview::linked::document_images(&body))});
            let Ok(script) = script(data) else { return };
            if response.send(script).is_err() {
                return;
            }
            while let Ok(request) = requests.recv() {
                let js = match request {
                    ResourceQuery::Images(urls) => {
                        format!("window.memoImages({})", json!(images(urls)))
                    }
                    ResourceQuery::Browse {} => format!(
                        "window.memoPaths({})",
                        json!(picker.take().map(Picker::paths).unwrap_or_default())
                    ),
                };
                if response.send(js).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            web,
            area: None,
            messages,
            queries,
            replies,
            loaded,
            ready: false,
            start: None,
            started: false,
            opened: std::time::Instant::now(),
            #[cfg(target_os = "linux")]
            surface,
        })
    }

    pub(super) fn place(&mut self, area: Option<Rect>) {
        if self.area == area {
            return;
        }
        #[cfg(target_os = "linux")]
        self.surface.place(area);
        #[cfg(not(target_os = "linux"))]
        if let Some(rect) = area {
            use wry::dpi::{PhysicalPosition, PhysicalSize};
            let _ = self.web.set_bounds(wry::Rect {
                position: PhysicalPosition::new(i32::from(rect.x), i32::from(rect.y)).into(),
                size: PhysicalSize::new(u32::from(rect.width), u32::from(rect.height)).into(),
            });
            if self.area.is_none() {
                let _ = self.web.set_visible(true);
                let _ = self.web.focus();
            }
        } else {
            let _ = self.web.set_visible(false);
        }
        self.area = area;
    }

    pub(super) fn poll(
        &mut self,
        active: bool,
        navigation: &mut Option<&'static str>,
        dirty: &mut bool,
        mut save: impl FnMut(&str) -> Reply,
    ) -> bool {
        #[cfg(target_os = "linux")]
        {
            *dirty |= self.surface.tick(&self.web, self.area.is_some());
        }
        self.ready |= self.loaded.try_recv().is_ok();
        if !self.started {
            if self.start.is_none() {
                match self.replies.try_recv() {
                    Ok(js) => self.start = Some(js),
                    Err(mpsc::TryRecvError::Disconnected) => return false,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }
            if self.opened.elapsed() > Duration::from_secs(30) && !self.ready {
                return false;
            }
            if self.ready {
                if let Some(script) = self.start.take() {
                    if self.web.evaluate_script(&script).is_err() {
                        return false;
                    }
                    self.started = true;
                }
            }
            return true;
        }
        while let Ok(js) = self.replies.try_recv() {
            let _ = self.web.evaluate_script(&js);
        }
        while let Ok(msg) = self.messages.try_recv() {
            match msg.as_str() {
                "discard" => {
                    #[cfg(not(target_os = "linux"))]
                    if self.area.is_some() {
                        let _ = self.web.focus_parent();
                    }
                    return false;
                }
                "close" => {
                    let _ = self.web.evaluate_script("window.requestMemoClose()");
                }
                "tab:0" | "tab:1" | "tab:2" if active && self.area.is_some() => {
                    *navigation = ACTIONS.get(usize::from(msg.as_bytes()[4] - b'0')).copied();
                }
                _ => match serde_json::from_str::<EditorRequest>(&msg) {
                    Ok(EditorRequest::Resource(q)) if msg.len() <= 256 * 1024 => {
                        let _ = self.queries.try_send(q);
                    }
                    Ok(EditorRequest::Save(note)) => {
                        let reply = if note.body.len() > 1 << 20 {
                            (false, t!("Visual editing supports up to 1 MiB"))
                        } else if !active || self.area.is_none() {
                            (false, t!("Return to the original workspace and try again"))
                        } else {
                            *dirty = true;
                            save(&note.body)
                        };
                        let _ = self
                            .web
                            .evaluate_script(&format!("window.savedMemo(...{})", json!(reply)));
                    }
                    _ => {}
                },
            }
        }
        true
    }
}
impl crate::app::App {
    pub(crate) fn markdown_wayland(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.markdown_parent.is_none()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}

//! WebView2 and WKWebView own their platform message loops on the helper's
//! main thread. Queue browser callbacks instead of re-entering the WebView.
use super::*;
use std::{
    io::{self, Write},
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    window::{Window, WindowId},
};
use wry::{PageLoadEvent, WebView};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod win;

pub(super) fn pdf(data: Vec<u8>, width: u32, page: u32) -> Result<()> {
    use hayro::{
        hayro_syntax::Pdf, vello_cpu::color::palette::css::WHITE, PixmapSettings, RenderCache,
    };
    let pdf = Pdf::new(data).map_err(|_| anyhow::anyhow!("invalid PDF"))?;
    let pages = pdf.pages();
    let sheet = pages.get((page - 1) as usize).context("missing page")?;
    let (w, h) = sheet.render_dimensions();
    ensure!(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0);
    let scale = (width as f32 / w).min(3900.0 / w.max(h));
    ensure!(w * scale >= 1. && h * scale >= 1.);
    let bitmap = hayro::render(
        sheet,
        &RenderCache::new(),
        &Default::default(),
        &Default::default(),
        &PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        },
    );
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "{}",
        serde_json::json!({"width":bitmap.width(),"height":bitmap.height(),"pages":pages.len()})
    )?;
    out.write_all(bitmap.data_as_u8_slice())?;
    Ok(())
}

pub(super) fn preview(html: String, width: u32, height: u32, page: u32, live: bool) -> Result<()> {
    run(View::Preview {
        html,
        width,
        height,
        page,
        live,
    })
}
pub(super) fn editor(title: &str, zh: bool, start: String) -> Result<()> {
    run(View::Editor {
        title: format!("{title} · Robotou"),
        zh,
        start,
    })
}

enum View {
    Preview {
        html: String,
        width: u32,
        height: u32,
        page: u32,
        live: bool,
    },
    Editor {
        title: String,
        zh: bool,
        start: String,
    },
}
enum Event {
    Loaded,
    Input(Option<String>),
    Message(String),
    Script(String),
    Measured(String),
    Image(Option<Vec<u8>>),
}

struct App {
    view: View,
    proxy: EventLoopProxy<Event>,
    web: Option<WebView>,
    window: Option<Window>,
    loaded: bool,
    measure_at: Option<Instant>,
    inputs: String,
    frame: Option<(String, u32, u32)>,
    result: Result<()>,
}

fn run(view: View) -> Result<()> {
    let mut builder = EventLoop::<Event>::with_user_event();
    #[cfg(target_os = "macos")]
    if matches!(view, View::Preview { .. }) {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        builder.with_activation_policy(ActivationPolicy::Accessory);
    }
    let events = builder.build()?;
    let mut app = App {
        view,
        proxy: events.create_proxy(),
        web: None,
        window: None,
        loaded: false,
        measure_at: None,
        inputs: "[]".into(),
        frame: None,
        result: Err(anyhow::anyhow!("view closed")),
    };
    events.run_app(&mut app)?;
    app.result
}

impl App {
    fn open(&mut self, events: &ActiveEventLoop) -> Result<()> {
        let (width, height, title, editing) = match &self.view {
            View::Preview { width, height, .. } => (*width, *height, "", false),
            View::Editor { title, .. } => (900, 640, title.as_str(), true),
        };
        let window = events.create_window(
            Window::default_attributes()
                .with_title(title)
                .with_visible(editing)
                .with_active(editing)
                .with_inner_size(LogicalSize::new(width, height)),
        )?;
        let proxy = self.proxy.clone();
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
        #[cfg(target_os = "macos")]
        let base = WebViewBuilder::new();
        let mut builder = builder(base)
            .with_navigation_handler(|url| {
                matches!(
                    url.as_str(),
                    "about:blank" | "rtpreview://localhost/" | "http://rtpreview.localhost/"
                )
            })
            .with_on_page_load_handler(move |event, _| {
                if matches!(event, PageLoadEvent::Finished) {
                    let _ = proxy.send_event(Event::Loaded);
                }
            });
        match &mut self.view {
            View::Editor { .. } => {
                let sender = self.proxy.clone();
                builder = builder
                    .with_html(editor::PAGE)
                    .with_ipc_handler(move |message| {
                        let _ = sender.send_event(Event::Message(message.into_body()));
                    });
            }
            View::Preview { html, .. } => {
                // NavigateToString has a 2 MiB limit on Windows. Serve exactly
                // one in-memory document, without a listener or filesystem.
                let bytes = std::mem::take(html).into_bytes();
                builder = builder
                    .with_custom_protocol("rtpreview".into(), move |_, request| {
                        let ok = request.uri().path() == "/";
                        wry::http::Response::builder()
                            .status(if ok { 200 } else { 404 })
                            .header("Content-Type", "text/html; charset=utf-8")
                            .header("Cache-Control", "no-store")
                            .body(std::borrow::Cow::Owned(if ok {
                                bytes.clone()
                            } else {
                                Vec::new()
                            }))
                            .unwrap()
                    })
                    .with_url("rtpreview://localhost/");
            }
        }
        let web = builder.build(&window)?;
        #[cfg(windows)]
        win::configure(&web, editing)?;
        self.web = Some(web);
        self.window = Some(window);
        Ok(())
    }

    fn handle(&mut self, event: Event) -> Result<bool> {
        let web = self.web.as_ref().context("webview not ready")?;
        match event {
            Event::Loaded if !self.loaded => {
                self.loaded = true;
                match &self.view {
                    View::Editor { start, .. } => web.evaluate_script(start)?,
                    View::Preview { live, .. } => {
                        if *live {
                            let proxy = self.proxy.clone();
                            snapshot::read_inputs(move |batch| {
                                proxy.send_event(Event::Input(batch)).is_ok()
                            });
                        }
                        self.measure_at = Some(Instant::now() + Duration::from_millis(200))
                    }
                }
            }
            Event::Input(Some(events)) => {
                self.inputs = events;
                self.measure()?;
            }
            Event::Input(None) => return Ok(true),
            Event::Message(message) => {
                let View::Editor { zh, .. } = &self.view else {
                    anyhow::bail!("not a memo")
                };
                if message == "discard" {
                    return Ok(true);
                }
                if message == "close" {
                    web.evaluate_script("window.requestMemoClose()")?;
                    return Ok(false);
                }
                let sender = self.proxy.clone();
                if editor::resource_request(&message, move |script| {
                    let _ = sender.send_event(Event::Script(script));
                }) {
                    return Ok(false);
                }
                let reply = editor::save_request(&message).unwrap_or_else(|_| {
                    (
                        false,
                        if *zh {
                            "无法保存，请复制草稿。"
                        } else {
                            "Save failed. Copy your draft."
                        }
                        .into(),
                    )
                });
                if reply.0 {
                    if let Ok(data) = serde_json::from_str::<serde_json::Value>(&message) {
                        if let Some(title) = data["title"].as_str() {
                            self.window
                                .as_ref()
                                .unwrap()
                                .set_title(&format!("{} · Robotou", title.trim()));
                        }
                    }
                }
                web.evaluate_script(&format!(
                    "window.savedMemo(...{})",
                    serde_json::json!(reply)
                ))?;
            }
            Event::Script(script) => web.evaluate_script(&script)?,
            Event::Measured(value) => {
                let View::Preview { width, .. } = self.view else {
                    anyhow::bail!("not a preview")
                };
                let (metrics, height): (String, u32) = serde_json::from_str(&value)?;
                if metrics.is_empty() && matches!(self.view, View::Preview { live: true, .. }) {
                    io::stdout().write_all(b"\n")?;
                    io::stdout().flush()?;
                    return Ok(false);
                }
                ensure!(
                    height > 0
                        && height <= 10_000
                        && u64::from(height) * u64::from(width) <= MAX_PIXELS as u64
                );
                self.frame = Some((metrics, width, height));
                #[cfg(windows)]
                win::capture(web, width, height, self.proxy.clone())?;
                #[cfg(target_os = "macos")]
                mac::capture(web, width, height, self.proxy.clone())?;
            }
            Event::Image(bytes) => {
                let (metrics, width, height) = self.frame.take().context("no measurement")?;
                let bytes = bytes.context("no snapshot")?;
                let mut image =
                    image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)?
                        .into_rgba8();
                if image.dimensions() != (width, height) {
                    image = image::imageops::resize(
                        &image,
                        width,
                        height,
                        image::imageops::FilterType::Triangle,
                    );
                }
                let mut output = io::stdout().lock();
                snapshot::write_header(&mut output, &metrics, width as usize, height as usize)?;
                output.write_all(&image)?;
                output.flush()?;
                return Ok(!matches!(self.view, View::Preview { live: true, .. }));
            }
            _ => {}
        }
        Ok(false)
    }

    fn measure(&self) -> Result<()> {
        if let View::Preview {
            width,
            height,
            page,
            live,
            ..
        } = self.view
        {
            let js = if live {
                let script = snapshot::live_script(&self.inputs);
                format!("[{script},{height}]")
            } else {
                let script = snapshot::measure(width, page);
                format!("(()=>{{const data={script}; return [data,Math.min({},Math.max(1,document.documentElement.scrollHeight))]}})()", (15_000_000 / width).min(10_000))
            };
            let proxy = self.proxy.clone();
            self.web
                .as_ref()
                .context("no view")?
                .evaluate_script_with_callback(&js, move |result| {
                    let _ = proxy.send_event(Event::Measured(result));
                })?;
        }
        Ok(())
    }
    fn finish(&mut self, events: &ActiveEventLoop, result: Result<()>) {
        self.result = result;
        events.exit();
    }
}

impl ApplicationHandler<Event> for App {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.window.is_none() {
            if let Err(error) = self.open(events) {
                self.finish(events, Err(error));
            }
        }
    }
    fn user_event(&mut self, events: &ActiveEventLoop, event: Event) {
        match self.handle(event) {
            Ok(true) => self.finish(events, Ok(())),
            Err(error) => self.finish(events, Err(error)),
            Ok(false) => {}
        }
    }
    fn window_event(&mut self, events: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if matches!(event, WindowEvent::CloseRequested) {
            if let Some(web) = self
                .web
                .as_ref()
                .filter(|_| self.loaded && matches!(self.view, View::Editor { .. }))
            {
                let _ = web.evaluate_script("window.requestMemoClose()");
            } else {
                self.finish(events, Ok(()));
            }
        }
    }
    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        if let Some(at) = self.measure_at {
            if Instant::now() >= at {
                self.measure_at = None;
                events.set_control_flow(ControlFlow::Wait);
                if let Err(error) = self.measure() {
                    self.finish(events, Err(error));
                }
            } else {
                events.set_control_flow(ControlFlow::WaitUntil(at));
            }
        }
    }
}

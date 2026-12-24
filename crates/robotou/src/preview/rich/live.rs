//! A single outstanding request keeps the WebView and the desktop in step.
//! The page cannot initiate requests to the application.
use super::*;
use ratatui::crossterm::event::{KeyEventKind, KeyModifiers};
use serde_json::{json, Value};
use std::sync::mpsc::{RecvTimeoutError, SyncSender};

pub(super) struct Live {
    tx: SyncSender<Value>,
    focused: bool,
    pressed: bool,
}

impl Live {
    pub(super) fn new() -> (Self, Receiver<Value>) {
        let (tx, rx) = mpsc::sync_channel(128);
        (
            Self {
                tx,
                focused: false,
                pressed: false,
            },
            rx,
        )
    }
    pub(super) fn focus(&self) -> bool {
        self.focused
    }
    pub(super) fn blur(&mut self) {
        self.focused = false;
        self.pressed = false;
        self.send(json!({"t":"blur"}));
    }
    pub(super) fn send(&self, event: Value) {
        let _ = self.tx.try_send(event);
    }
    pub(super) fn key(&mut self, key: KeyEvent) -> Handled {
        if key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL | KeyModifiers::SUPER)
        {
            return Handled::No;
        }
        let name = match key.code {
            KeyCode::Char(c) => c.to_string(),
            KeyCode::Tab | KeyCode::BackTab => "Tab".into(),
            KeyCode::Esc => "Escape".into(),
            KeyCode::Up => "ArrowUp".into(),
            KeyCode::Down => "ArrowDown".into(),
            KeyCode::Left => "ArrowLeft".into(),
            KeyCode::Right => "ArrowRight".into(),
            KeyCode::Enter
            | KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown => format!("{:?}", key.code),
            _ => return Handled::No,
        };
        if key.kind != KeyEventKind::Release {
            if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
                self.focused = true;
            }
            self.send(json!({"t":"key","key":name,"shift":key.modifiers.contains(KeyModifiers::SHIFT)||key.code==KeyCode::BackTab}));
            if key.code == KeyCode::Esc {
                self.blur();
            }
        }
        Handled::Yes
    }
    pub(super) fn mouse(&mut self, event: MouseEvent, double: bool) -> Handled {
        let Some((w, h)) = robotou_core::graphics::cell_size() else {
            return Handled::No;
        };
        let (t, dx, dy) = match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.focused = true;
                self.pressed = true;
                ("down", 0, 0)
            }
            MouseEventKind::Drag(MouseButton::Left) if self.pressed => ("move", 0, 0),
            MouseEventKind::Up(MouseButton::Left) if self.pressed => {
                self.pressed = false;
                ("up", 0, 0)
            }
            MouseEventKind::ScrollDown => ("wheel", 0, 1),
            MouseEventKind::ScrollUp => ("wheel", 0, -1),
            MouseEventKind::ScrollLeft => ("wheel", -1, 0),
            MouseEventKind::ScrollRight => ("wheel", 1, 0),
            _ => return Handled::No,
        };
        let x = u32::from(event.column) * u32::from(w) + u32::from(w / 2);
        let y = u32::from(event.row.saturating_sub(1)) * u32::from(h) + u32::from(h / 2);
        self.send(json!({"t":t,"x":x,"y":y,"dx":dx*3*i32::from(w),"dy":dy*3*i32::from(h),"double":double}));
        Handled::Yes
    }
}

pub(super) fn run(
    data: Arc<[u8]>,
    request: RenderRequest,
    cancel: &AtomicBool,
    events: Receiver<Value>,
    frames: SyncSender<Result<Picture, String>>,
) -> Result<(), String> {
    let stopped = || t!("Rich preview renderer stopped.");
    let mut child = renderer()
        .and_then(|mut cmd| {
            cmd.args([
                "html-live",
                &request.0.to_string(),
                &request.1.to_string(),
                "1",
            ])
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        })
        .map_err(|_| stopped())?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let (beat, health) = mpsc::sync_channel(1);
    // The supervisor also handles a stuck script or a blocked pipe.
    std::thread::spawn(move || {
        let mut exchange = || -> Result<(), String> {
            input
                .write_all(&(data.len() as u32).to_le_bytes())
                .and_then(|_| input.write_all(&data))
                .map_err(|_| stopped())?;
            loop {
                if output.fill_buf().map_err(|_| stopped())?.first() == Some(&b'\n') {
                    output.consume(1);
                } else {
                    let picture = read_frame(&mut output)?;
                    if frames.send(Ok(picture)).is_err() {
                        return Ok(());
                    }
                }
                let _ = beat.try_send(());
                let mut batch = Vec::with_capacity(32);
                match events.recv_timeout(Duration::from_millis(120)) {
                    Ok(first) => batch.push(first),
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(RecvTimeoutError::Timeout) => {}
                }
                // Bound both input latency and the encoded size of one batch.
                // Pastes can contain 4096 six-byte JSON escapes. Flush
                // immediately after each paste to keep the pipe line <64 KiB.
                while batch.len() < 32 && batch.last().is_none_or(|v| v["t"] != "paste") {
                    let Ok(next) = events.try_recv() else { break };
                    batch.push(next);
                }
                let mut bytes = serde_json::to_vec(&batch).map_err(|_| stopped())?;
                bytes.push(b'\n');
                input.write_all(&bytes).map_err(|_| stopped())?;
            }
        };
        let _ = exchange();
    });
    let mut deadline = Instant::now() + Duration::from_secs(35);
    let result = loop {
        if cancel.load(Ordering::Acquire) {
            break Ok(());
        }
        if Instant::now() >= deadline {
            break Err(t!("Rich preview stopped."));
        }
        match health.recv_timeout(Duration::from_millis(50)) {
            Ok(()) => deadline = Instant::now() + Duration::from_secs(10),
            Err(RecvTimeoutError::Disconnected) => {
                break Err(t!("Cannot render HTML. Check the system WebView."))
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    };
    terminate(&mut child);
    result
}

//! Local-only selection overlay. Never send pixels through the workspace connection.
use robotou_core::{clipboard::Clipboard, i18n, t};
use robotou_otp_addon::tui::Screenshot;
use std::{
    io::Read,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
};
use zeroize::Zeroizing;

const TOOL: &str = concat!(
    include_str!("capture/stitch.py"),
    "\n",
    include_str!("capture/ocr.py"),
    "\n",
    include_str!("capture/overlay.py")
);
static ACTIVE: AtomicBool = AtomicBool::new(false);

pub enum Output {
    Message(String),
    Otp(Screenshot),
}
pub enum Source {
    Screen,
    Clipboard,
    File,
}
type Captured = Result<Output, String>;
fn otp(w: usize, h: usize, bytes: &[u8]) -> Captured {
    Screenshot::decode(w, h, bytes)
        .map(Output::Otp)
        .ok_or_else(|| t!("Select one valid OTP QR code."))
}
#[derive(Default)]
pub struct Capture(Option<Receiver<Captured>>);

impl Capture {
    pub fn start(&mut self, source: Source) -> anyhow::Result<()> {
        if self.0.is_some() || ACTIVE.swap(true, Ordering::AcqRel) {
            anyhow::bail!(t!("Finish the current screenshot first."));
        }
        let lang = i18n::current();
        let (tx, rx) = mpsc::channel();
        if let Err(error) = std::thread::Builder::new()
            .name("screen-capture".into())
            .spawn(move || {
                let result = i18n::with_lang(lang, || capture(lang, source));
                ACTIVE.store(false, Ordering::Release);
                let _ = tx.send(result);
            })
        {
            ACTIVE.store(false, Ordering::Release);
            return Err(error.into());
        }
        self.0 = Some(rx);
        Ok(())
    }

    pub fn poll(&mut self) -> Option<Captured> {
        let result = match self.0.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(t!("Screenshot failed.")),
        };
        self.0 = None;
        Some(result)
    }
}

fn capture(lang: i18n::Lang, source: Source) -> Captured {
    if matches!(source, Source::Clipboard) {
        let (w, h, pixels) = Clipboard::new()
            .image_rgba()
            .ok_or_else(|| t!("Copy a screenshot image first."))?;
        return otp(w, h, &Zeroizing::new(pixels));
    }
    let message = |s| Ok(Output::Message(s));
    let failed = || {
        t!("Screenshot failed. Check screen recording permission and Python with Tk and Pillow.")
    };
    let mut child = crate::preview::python_process("ROBOTOU_CAPTURE_PYTHON")
        .args([
            "-c",
            TOOL,
            lang.code(),
            if matches!(source, Source::File) {
                "file"
            } else {
                "screen"
            },
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| failed())?;
    // Keep stdin open. EOF dismisses the overlay if Robotou exits.
    let mut data = Zeroizing::new(Vec::new());
    let result = child
        .stdout
        .take()
        .unwrap()
        .take(100_000_010)
        .read_to_end(&mut data);
    let status = child.wait().map_err(|_| failed())?;
    if !status.success() || result.is_err() {
        return Err(failed());
    }
    match data.first() {
        None => message(String::new()),
        Some(b'E') if data.as_slice() == b"Esize" => Err(t!("Select a smaller screen area.")),
        Some(b'E') if data.as_slice() == b"Ebackend" => Err(t!(
            "Wayland capture needs grim, gnome-screenshot or Spectacle."
        )),
        Some(b'E') if data.as_slice() == b"Epermission" => Err(t!(
            "Cannot capture the screen. Check desktop permissions and the capture backend."
        )),
        Some(b'S') => message(t!("Screenshot saved")),
        Some(b'T') => {
            let text = std::str::from_utf8(&data[1..]).map_err(|_| failed())?;
            let copied = Clipboard::new().set(text);
            message(t!("OCR text copied") + &robotou_core::clipboard::copied_note(copied))
        }
        Some(b'I' | b'Q') if data.len() >= 9 => {
            let width = u32::from_be_bytes(data[1..5].try_into().unwrap()) as usize;
            let height = u32::from_be_bytes(data[5..9].try_into().unwrap()) as usize;
            if width.checked_mul(height).and_then(|n| n.checked_mul(4)) != Some(data.len() - 9)
                || data.len() == 9
            {
                return Err(failed());
            }
            if data[0] == b'Q' {
                return otp(width, height, &data[9..]);
            }
            if !Clipboard::new().set_image(width, height, &data[9..]) {
                return Err(t!("Cannot copy screenshot to the system clipboard."));
            }
            message(t!("Screenshot copied"))
        }
        _ => Err(failed()),
    }
}

impl crate::app::App {
    pub(crate) fn review_capture(&mut self, image: Screenshot) {
        use crate::app::Launcher;
        if !crate::addons::is_enabled("otp")
            || self.desk.parked
            || self.desk.otp_elsewhere
            || !matches!(self.mode, crate::modes::Mode::Normal)
            || (self.modal != Some(Launcher::Otp) && !self.allow_leave_focused())
        {
            self.alert(t!("Open OTP in this window and try again."));
            return;
        }
        self.open_modal(Launcher::Otp);
        let accepted = self
            .modal_pane()
            .and_then(|id| self.panes.get_mut(&id))
            .and_then(|p| {
                (p.as_mut() as &mut dyn std::any::Any)
                    .downcast_mut::<robotou_otp_addon::tui::OtpPane>()
            })
            .is_some_and(|p| p.review_screenshot(image));
        if !accepted {
            self.alert(t!("Finish the current OTP action first."));
        }
    }
}

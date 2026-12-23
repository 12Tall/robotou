//! Local-only selection overlay. Never send pixels through the workspace connection.
use robotou_core::{clipboard::Clipboard, i18n, t};
use std::{
    io::Read,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
};

const TOOL: &str = concat!(
    include_str!("capture/stitch.py"),
    "\n",
    include_str!("capture/ocr.py"),
    "\n",
    include_str!("capture/overlay.py")
);
static ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
pub struct Capture(Option<Receiver<Result<String, String>>>);

impl Capture {
    pub fn start(&mut self) -> anyhow::Result<()> {
        if ACTIVE.swap(true, Ordering::AcqRel) {
            anyhow::bail!(t!("Finish the current screenshot first."));
        }
        let lang = i18n::current();
        let (tx, rx) = mpsc::channel();
        if let Err(error) = std::thread::Builder::new()
            .name("screen-capture".into())
            .spawn(move || {
                let result = i18n::with_lang(lang, || capture(lang));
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

    pub fn poll(&mut self) -> Option<Result<String, String>> {
        let result = match self.0.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err(t!("Screenshot failed.")),
        };
        self.0 = None;
        Some(result)
    }
}

fn capture(lang: i18n::Lang) -> Result<String, String> {
    let failed = || {
        t!("Screenshot failed. Check screen recording permission and Python with Tk and Pillow.")
    };
    let mut child = crate::preview::python_process("ROBOTOU_CAPTURE_PYTHON")
        .args(["-c", TOOL, lang.code()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| failed())?;
    // Keep stdin open. EOF dismisses the overlay if Robotou exits.
    let mut data = Vec::new();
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
        None => Ok(String::new()),
        Some(b'E') if data == b"Ebackend" => Err(t!(
            "Wayland capture needs grim, gnome-screenshot or Spectacle."
        )),
        Some(b'E') if data == b"Epermission" => Err(t!(
            "Cannot capture the screen. Check desktop permissions and the capture backend."
        )),
        Some(b'S') => Ok(t!("Screenshot saved")),
        Some(b'T') => {
            let text = std::str::from_utf8(&data[1..]).map_err(|_| failed())?;
            let copied = Clipboard::new().set(text);
            Ok(t!("OCR text copied") + &robotou_core::clipboard::copied_note(copied))
        }
        Some(b'I') if data.len() >= 9 => {
            let width = u32::from_be_bytes(data[1..5].try_into().unwrap()) as usize;
            let height = u32::from_be_bytes(data[5..9].try_into().unwrap()) as usize;
            if width.checked_mul(height).and_then(|n| n.checked_mul(4)) != Some(data.len() - 9)
                || data.len() == 9
            {
                return Err(failed());
            }
            if !Clipboard::new().set_image(width, height, &data[9..]) {
                return Err(t!("Cannot copy screenshot to the system clipboard."));
            }
            Ok(t!("Screenshot copied"))
        }
        _ => Err(failed()),
    }
}

//! One-shot region capture for trusted local UI callers. No workspace, remote,
//! clipboard, plugin RPC, OCR or vault dependencies. Dropping a request cancels it.

#[cfg(any(target_os = "linux", windows, test))]
use std::io::Cursor;
#[cfg(any(target_os = "linux", windows))]
use std::io::Read;
#[cfg(any(target_os = "linux", windows))]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(any(target_os = "linux", windows, test))]
const MAX_BYTES: usize = 32 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Unavailable,
    Cancelled,
    TimedOut,
    TooLarge,
    Failed,
}

/// Packed top-down RGB or RGBA. Neither Debug nor Clone: screenshots can contain secrets.
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub channels: usize,
    pixels: Zeroizing<Vec<u8>>,
}

impl Image {
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    #[cfg(any(target_os = "linux", windows, test))]
    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let mut decoder = png::Decoder::new(Cursor::new(bytes));
        decoder.set_limits(png::Limits { bytes: MAX_BYTES });
        decoder.set_ignore_text_chunk(true);
        decoder.set_ignore_iccp_chunk(true);
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().map_err(|_| Error::Failed)?;
        let size = reader.output_buffer_size().ok_or(Error::TooLarge)?;
        if size > MAX_BYTES || reader.info().width.max(reader.info().height) > 8192 {
            return Err(Error::TooLarge);
        }
        let mut pixels = Zeroizing::new(vec![0; size]);
        let frame = reader.next_frame(&mut pixels).map_err(|_| Error::Failed)?;
        let channels = match frame.color_type {
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            _ => return Err(Error::Failed),
        };
        if frame.buffer_size() != size || frame.bit_depth != png::BitDepth::Eight {
            return Err(Error::Failed);
        }
        Ok(Self {
            width: frame.width as usize,
            height: frame.height as usize,
            channels,
            pixels,
        })
    }
}

struct Selection {
    cancel: Arc<AtomicBool>,
    deadline: Instant,
}

impl Selection {
    fn check(&self) -> Result<(), Error> {
        if self.cancel.load(Ordering::Acquire) {
            Err(Error::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(Error::TimedOut)
        } else {
            Ok(())
        }
    }

    // Drain concurrently: a desktop-sized PNG will not fit in an OS pipe.
    #[cfg(any(target_os = "linux", windows))]
    fn run(&self, cmd: &mut Command, limit: usize) -> Result<Zeroizing<Vec<u8>>, Error> {
        self.check()?;
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Error::Unavailable)?;
        let stdout = child.stdout.take().expect("piped stdout");
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            // Never reallocate a buffer holding a partial screenshot: only the
            // final allocation is wiped by Zeroizing. Reserve the overflow byte too.
            let mut data = Zeroizing::new(Vec::with_capacity(limit + 1));
            let result = match stdout.take(limit as u64 + 1).read_to_end(&mut data) {
                Ok(n) if n > limit => Err(Error::TooLarge),
                Ok(_) => Ok(data),
                Err(_) => Err(Error::Failed),
            };
            let _ = send.send(result);
        });
        let result = (|| {
            let data = loop {
                self.check()?;
                match receive.recv_timeout(Duration::from_millis(30)) {
                    Ok(result) => break result?,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Failed),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            };
            loop {
                self.check()?;
                if let Some(status) = child.try_wait().map_err(|_| Error::Failed)? {
                    return match status.code() {
                        Some(0) if !data.is_empty() => Ok(data),
                        // Only our own Windows picker reserves a status for cancellation.
                        // On Linux even a compositor/permission error can return 1.
                        #[cfg(windows)]
                        Some(1) if data.is_empty() => Err(Error::Cancelled),
                        #[cfg(windows)]
                        Some(3) => Err(Error::TooLarge),
                        _ => Err(Error::Failed),
                    };
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        })();
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    fn capture(&self) -> Result<Image, Error> {
        self.check()?;
        if ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
            .iter()
            .any(|key| std::env::var_os(key).is_some())
        {
            return Err(Error::Unavailable);
        }
        #[cfg(target_os = "linux")]
        return linux::capture(self);
        #[cfg(windows)]
        return windows::capture(self);
        #[cfg(not(any(target_os = "linux", windows)))]
        Err(Error::Unavailable)
    }
}

/// A single consumer owns both cancellation and the eventual result.
pub struct Request<T> {
    cancel: Arc<AtomicBool>,
    receive: mpsc::Receiver<Result<T, Error>>,
}

impl<T: Send + 'static> Request<T> {
    /// Only call on a local user gesture. Processing also happens off the UI thread.
    pub fn select(process: impl FnOnce(Image) -> T + Send + 'static) -> Self {
        Self::start(Selection::capture, process)
    }

    fn start(
        capture: impl FnOnce(&Selection) -> Result<Image, Error> + Send + 'static,
        process: impl FnOnce(Image) -> T + Send + 'static,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let selection = Selection {
            cancel: cancel.clone(),
            deadline: Instant::now() + TIMEOUT,
        };
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let result = capture(&selection).and_then(|image| {
                selection.check()?;
                let output = process(image);
                selection.check()?;
                Ok(output)
            });
            let _ = send.send(result);
        });
        Self { cancel, receive }
    }

    /// Poll until the first result, then discard the handle.
    pub fn poll(&self) -> Option<Result<T, Error>> {
        match self.receive.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(Error::Failed)),
        }
    }
}

impl<T> Drop for Request<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

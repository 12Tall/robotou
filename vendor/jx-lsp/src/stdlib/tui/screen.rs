use super::{MAX_COLS, MAX_ROWS, Result, Value};
use crate::tty::{Size, Terminal};
use std::io;

fn detect() -> Option<Terminal> {
    if std::env::var_os("TERM").is_some_and(|s| s == "dumb") {
        return None;
    }
    Terminal::detect(&io::stdin().lock(), &io::stdout().lock())
}
fn size(term: &Terminal) -> Size {
    let s = term.size();
    Size {
        cols: s.cols.min(MAX_COLS),
        rows: s.rows.min(MAX_ROWS),
    }
}
fn color() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|s| s.is_empty())
}
pub(super) fn info() -> Value {
    let term = detect();
    let s = term
        .as_ref()
        .map(size)
        .unwrap_or(Size { cols: 80, rows: 24 });
    Value::object(
        ["interactive", "cols", "rows", "color"]
            .map(str::to_owned)
            .into(),
        vec![
            Value::Bool(term.is_some()),
            Value::Int(s.cols as i32),
            Value::Int(s.rows as i32),
            Value::Bool(term.is_some() && color()),
        ],
    )
}

#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
pub(crate) use linux::{close, draw, open, read};
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
mod linux {
    use super::super::{
        event::{Event, decode},
        frame,
    };
    use super::*;
    use crate::host::{file, stream};
    use crate::tty::RawMode;
    use std::cell::RefCell;
    use std::io::Write;
    use std::time::{Duration, Instant};

    impl Event {
        pub fn value(self, size: Size) -> Value {
            use Value::{Int, Text};
            Value::object(
                ["kind", "key", "x", "y", "button", "cols", "rows"]
                    .map(str::to_owned)
                    .into(),
                vec![
                    Text(self.kind.into()),
                    Text(self.key.into()),
                    Int(self.x),
                    Int(self.y),
                    Int(self.button),
                    Int(size.cols as i32),
                    Int(size.rows as i32),
                ],
            )
        }
    }

    thread_local! {static SCREEN: RefCell<Option<Screen>>=const {RefCell::new(None)};}
    struct Screen {
        term: Terminal,
        _guard: RawMode,
        mouse: bool,
        color: bool,
        size: Size,
        previous: Vec<(String, u8)>,
        pending: Vec<u8>,
        last_byte: Instant,
    }
    fn emit(data: &str) -> Result<()> {
        let mut out = io::stdout().lock();
        out.write_all(data.as_bytes())
            .and_then(|_| out.flush())
            .map_err(|_| "terminal output failed")
    }
    impl Drop for Screen {
        fn drop(&mut self) {
            if self.mouse {
                let _ = emit("\x1b[?1002l\x1b[?1006l");
            }
            let _ = emit("\x1b[0m\x1b[?25h\x1b[?1049l");
        }
    }
    pub(crate) fn close() -> bool {
        SCREEN.with_borrow_mut(|slot| slot.take().is_some())
    }
    pub(crate) fn open(mouse: bool) -> Result<bool> {
        SCREEN.with_borrow_mut(|slot| {
            if slot.is_some() {
                return Err("screen already open");
            }
            let Some(term) = detect() else {
                return Ok(false);
            };
            let screen = Screen {
                _guard: term
                    .screen_raw()
                    .map_err(|_| "cannot set terminal input mode")?,
                size: size(&term),
                term,
                mouse,
                color: color(),
                previous: vec![],
                pending: vec![],
                last_byte: Instant::now(),
            };
            emit("\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H")?;
            if mouse {
                emit("\x1b[?1006h\x1b[?1002h")?
            }
            *slot = Some(screen);
            Ok(true)
        })
    }
    pub(crate) fn draw(text: &str, colors: &[u8]) -> Result<i32> {
        SCREEN.with_borrow_mut(|slot| {
            let s = slot.as_mut().ok_or("screen is not open")?;
            let (out, rows) =
                frame::diff(text, colors, s.size.cols, s.size.rows, s.color, &s.previous);
            if !out.is_empty() {
                emit(&out)?
            }
            s.previous = rows;
            Ok(out.len() as i32)
        })
    }

    pub(crate) fn read(ms: i32) -> Result<Value> {
        SCREEN.with_borrow_mut(|slot| {
            let s = slot.as_mut().ok_or("screen is not open")?;
            let until = Instant::now() + Duration::from_millis(ms as u64);
            let mut polled = false;
            loop {
                let current = size(&s.term);
                if s.size != current {
                    s.size = current;
                    s.previous.clear();
                    emit("\x1b[2J\x1b[H")?;
                    return Ok(Event::new("resize", "").value(current));
                }
                let delay = if s.pending == [27] { 80 } else { 250 };
                let gap = Duration::from_millis(delay).saturating_sub(s.last_byte.elapsed());
                if let Some((ev, used)) = decode(&s.pending, gap.is_zero(), s.mouse) {
                    s.pending.drain(..used);
                    return Ok(ev.value(current));
                }
                let remaining = until.saturating_duration_since(Instant::now());
                if polled && remaining.is_zero() {
                    return Ok(Event::new("timeout", "").value(current));
                }
                let mut wait = remaining.min(Duration::from_millis(50));
                if !s.pending.is_empty() {
                    wait = wait.min(gap)
                }
                polled = true;
                let ms = wait.as_nanos().div_ceil(1_000_000) as i32;
                match stream::stdin_ready(ms) {
                    Ok(false) => continue,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return Err("terminal poll failed"),
                    Ok(true) => {}
                }
                let mut buf = [0; 256];
                match file::read(0, &mut buf) {
                    Ok(0) => return Ok(Event::new("eof", "").value(current)),
                    Ok(n) => {
                        s.pending.extend(&buf[..n]);
                        s.last_byte = Instant::now()
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => return Err("terminal input failed"),
                }
            }
        })
    }
}

#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
pub(crate) fn close() -> bool {
    false
}
#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
pub(crate) fn open(_: bool) -> Result<bool> {
    Ok(false)
}
#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
pub(crate) fn draw(_: &str, _: &[u8]) -> Result<i32> {
    Err("screen is not open")
}
#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
pub(crate) fn read(_: i32) -> Result<Value> {
    Err("screen is not open")
}

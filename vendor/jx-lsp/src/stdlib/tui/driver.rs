//! Linux x86-64 terminal state shared by standalone ELF and both bootstrap runtimes.
//! Argument and result ownership stay with each host adapter.
extern crate alloc;
use self::alloc::{boxed::Box, vec::Vec};
use core::arch::asm;

#[path = "event.rs"]
mod event;
#[path = "frame.rs"]
mod frame;
mod layout {
    use super::alloc::string::String;
    include!("cells.rs");
}
pub(crate) use event::Event;
type Result<T> = core::result::Result<T, &'static str>;

#[repr(C)]
pub struct State<E> {
    pub env: E,
    screen: Option<Box<Screen>>,
}
impl<E: Default> Default for State<E> {
    fn default() -> Self {
        Self {
            env: E::default(),
            screen: None,
        }
    }
}
pub trait Environment {
    fn dumb(&self) -> bool;
    fn color(&self) -> bool;
}
#[repr(transparent)]
pub struct Entry(*const usize);
pub type Native = State<Entry>;

impl Entry {
    fn env(&self, key: &[u8]) -> Option<&[u8]> {
        // The ELF entry saved rsp before taking any calls. The kernel
        // supplies argc, argv, NULL, a NULL-terminated envp, then auxv.
        unsafe {
            let mut p = self.0.add(*self.0 + 2) as *const *const i8;
            while !(*p).is_null() {
                let ptr = (*p).cast::<u8>();
                let mut len = 0;
                // Avoid a compiler-generated call to libc strlen.
                while ptr.add(len).read_volatile() != 0 {
                    len += 1;
                }
                let entry = core::slice::from_raw_parts(ptr, len);
                if let Some(value) = entry.strip_prefix(key) {
                    return Some(value);
                }
                p = p.add(1);
            }
        }
        None
    }
}
impl Environment for Entry {
    fn dumb(&self) -> bool {
        self.env(b"TERM=") == Some(b"dumb")
    }
    fn color(&self) -> bool {
        self.env(b"NO_COLOR=").is_none_or(|v| v.is_empty())
    }
}
impl<E: Environment> State<E> {
    pub fn close(&mut self) -> bool {
        self.screen.take().is_some()
    }
    fn detect(&self) -> Option<Termios> {
        if self.env.dumb() {
            return None;
        }
        let mut t = Termios::default();
        if ioctl(1, TCGETS, &mut t) && ioctl(0, TCGETS, &mut t) {
            Some(t)
        } else {
            None
        }
    }
    fn open(&mut self, mouse: bool) -> Result<bool> {
        if self.screen.is_some() {
            return Err("screen already open");
        }
        let Some(original) = self.detect() else {
            return Ok(false);
        };
        let mut raw = original;
        // Same line discipline as tty::Terminal::screen_raw. Preserve
        // c_cflag (baud rate, parity and character size) on serial devices.
        raw.input &= !0o2753;
        raw.output &= !1;
        raw.local &= !0o100113;
        raw.cc[6] = 1; // VMIN
        raw.cc[5] = 0; // VTIME
        let mut screen = Box::new(Screen {
            original,
            active: false,
            mouse,
            color: self.env.color(),
            size: size(),
            previous: Vec::new(),
            pending: [0; 320],
            start: 0,
            end: 0,
            last: 0,
        });
        if !ioctl(0, TCSETS, &mut raw) {
            return Err("cannot set terminal input mode");
        }
        screen.active = true;
        emit("\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H")?;
        if mouse {
            emit("\x1b[?1006h\x1b[?1002h")?;
        }
        self.screen = Some(screen);
        Ok(true)
    }
}

// Linux's kernel termios layout has 19 control bytes on x86-64. Using
// TCGETS/TCSETS directly avoids any libc dependency or baud conversion.
#[derive(Default, Clone, Copy)]
#[repr(C)]
struct Termios {
    input: u32,
    output: u32,
    control: u32,
    local: u32,
    line: u8,
    cc: [u8; 19],
}
const TCGETS: usize = 0x5401;
const TCSETS: usize = 0x5402;
const EINTR: isize = -4;
const EAGAIN: isize = -11;
unsafe fn syscall(n: usize, a: usize, b: usize, c: usize) -> isize {
    let r: isize;
    unsafe {
        asm!("syscall",inlateout("rax") n=>r,in("rdi") a,in("rsi") b,in("rdx") c,
            lateout("rcx") _,lateout("r11") _,options(nostack));
    }
    r
}
fn ioctl<T>(fd: usize, request: usize, buffer: &mut T) -> bool {
    loop {
        let n = unsafe { syscall(16, fd, request, buffer as *mut T as usize) };
        if n != EINTR {
            return n == 0;
        }
    }
}
fn size() -> (usize, usize) {
    let mut win = [0u16; 4];
    if ioctl(1, 0x5413, &mut win) && win[0] != 0 && win[1] != 0 {
        (
            usize::from(win[1]).min(MAX_COLS),
            usize::from(win[0]).min(MAX_ROWS),
        )
    } else {
        (80, 24)
    }
}
fn emit(s: &str) -> Result<()> {
    let mut bytes = s.as_bytes();
    while !bytes.is_empty() {
        let n = unsafe { syscall(1, 1, bytes.as_ptr() as usize, bytes.len()) };
        if n == EINTR {
            continue;
        }
        if n <= 0 {
            return Err("terminal output failed");
        }
        bytes = &bytes[n as usize..];
    }
    Ok(())
}
fn now() -> Result<u64> {
    let mut ts = [0u64; 2];
    if unsafe { syscall(228, 1, ts.as_mut_ptr() as usize, 0) } != 0 {
        return Err("terminal poll failed");
    }
    Ok(ts[0] * 1_000_000_000 + ts[1])
}

struct Screen {
    original: Termios,
    active: bool,
    mouse: bool,
    color: bool,
    size: (usize, usize),
    previous: frame::Rows,
    // A partial escape sequence has at most 63 bytes. Each poll adds at
    // most 256 bytes. Keep any following events for the next read.
    pending: [u8; 320],
    start: usize,
    end: usize,
    last: u64,
}
impl Drop for Screen {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if self.mouse {
            let _ = emit("\x1b[?1002l\x1b[?1006l");
        }
        let _ = emit("\x1b[0m\x1b[?25h\x1b[?1049l");
        ioctl(0, TCSETS, &mut self.original);
    }
}

impl Screen {
    fn draw(&mut self, body: &str, colors: &[u8]) -> Result<u64> {
        let (data, rows) = frame::diff(
            body,
            colors,
            self.size.0,
            self.size.1,
            self.color,
            &self.previous,
        );
        emit(&data)?;
        self.previous = rows;
        Ok(data.len() as u64)
    }
    fn read(&mut self, ms: u64) -> Result<Event> {
        let until = now()? + ms * 1_000_000;
        let mut polled = false;
        loop {
            let current = size();
            if current != self.size {
                self.size = current;
                self.previous.clear();
                emit("\x1b[2J\x1b[H")?;
                return Ok(Event::new("resize", ""));
            }
            let t = now()?;
            let rest = &self.pending[self.start..self.end];
            let delay = if rest == [27] { 80 } else { 250 };
            let gap = (self.last + delay * 1_000_000).saturating_sub(t);
            if let Some((ev, n)) = event::decode(rest, gap == 0, self.mouse) {
                self.start += n;
                return Ok(ev);
            }
            let remaining = until.saturating_sub(t);
            if polled && remaining == 0 {
                return Ok(Event::new("timeout", ""));
            }
            let mut wait = remaining.min(50_000_000);
            if !rest.is_empty() {
                wait = wait.min(gap);
            }
            polled = true;
            // pollfd { fd: 0, events: POLLIN, revents: 0 }
            let mut fd = 1u64 << 32;
            let ready = unsafe {
                syscall(
                    7,
                    (&mut fd as *mut u64) as usize,
                    1,
                    wait.div_ceil(1_000_000) as usize,
                )
            };
            if ready == 0 || ready == EINTR {
                continue;
            }
            if ready < 0 {
                return Err("terminal poll failed");
            }
            self.end -= self.start;
            for i in 0..self.end {
                self.pending[i] = self.pending[i + self.start];
            }
            self.start = 0;
            let buf = &mut self.pending[self.end..];
            match unsafe { syscall(0, 0, buf.as_mut_ptr() as usize, buf.len().min(256)) } {
                EINTR | EAGAIN => continue,
                0 => return Ok(Event::new("eof", "")),
                n if n > 0 => {
                    self.end += n as usize;
                    self.last = now()?;
                }
                _ => return Err("terminal input failed"),
            }
        }
    }
}

macro_rules! registry {
    (widgets $widgets:tt screen { $($op:ident => $name:literal ($($arg:ident),*) -> $result:ident),+ $(,)? }) => {
        #[derive(Clone, Copy, PartialEq)]
        pub enum Op { $($op),+ }
        pub const OPS: &[(Op, &str, usize)] = &[$((Op::$op, $name, <[&str]>::len(&[$(stringify!($arg)),*]))),+];
    };
}
include!("registry.rs");
include!("limits.rs");

pub enum Input<'a> {
    Bool(bool),
    Int(i32),
    Text(&'a str),
    Invalid,
}
pub enum Response {
    Flag(bool),
    Count(i32),
    Info(bool, usize, usize, bool),
    Event(Event, (usize, usize)),
}
pub fn palette(len: usize, get: impl Fn(usize) -> Option<i32>) -> Result<Vec<u8>> {
    if len > MAX_ROWS {
        return Err("too many row colors");
    }
    (0..len)
        .map(|i| match get(i) {
            Some(n @ 0..=16) => Ok(n as u8),
            _ => Err("expected row color in 0..16"),
        })
        .collect()
}
impl<E: Environment> State<E> {
    pub fn call(
        &mut self,
        op: Op,
        input: Input<'_>,
        colors: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Response> {
        match (op, input) {
            (Op::Info, _) => {
                let active = self.detect().is_some();
                let (w, h) = if active { size() } else { (80, 24) };
                Ok(Response::Info(active, w, h, active && self.env.color()))
            }
            (Op::Open, Input::Bool(mouse)) => self.open(mouse).map(Response::Flag),
            (Op::Draw | Op::Styled, body) => {
                let palette = if op == Op::Styled {
                    colors()?
                } else {
                    Vec::new()
                };
                let body = match body {
                    Input::Text(t) if t.len() <= MAX_TEXT => t,
                    _ => return Err("expected text up to 128 KiB"),
                };
                let s = self.screen.as_mut().ok_or("screen is not open")?;
                Ok(Response::Count(s.draw(body, &palette)? as i32))
            }
            (Op::Read, Input::Int(ms)) => {
                if !(0..=60000).contains(&ms) {
                    return Err("timeout must be 0..60000 ms");
                }
                let s = self.screen.as_mut().ok_or("screen is not open")?;
                Ok(Response::Event(s.read(ms as u64)?, s.size))
            }
            (Op::Close, _) => Ok(Response::Flag(self.close())),
            _ => Err("invalid arguments"),
        }
    }
}

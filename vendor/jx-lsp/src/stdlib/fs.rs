// Shared by the VM and generated Rust. Keep the public error strings in
// sync with the standalone backend, which imports these same constants.
use super::file_io;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

pub const MAX_LIMIT: i32 = 16 * 1024 * 1024;
pub const MAX_PATH_BYTES: usize = 4095;
pub const INVALID_LIMIT: &str = "InvalidLimit";
pub const INVALID_PATH: &str = "InvalidPath";
pub const NOT_FOUND: &str = "NotFound";
pub const PERMISSION_DENIED: &str = "PermissionDenied";
pub const IO_ERROR: &str = "IoError";
pub const TOO_LARGE: &str = "TooLarge";
pub const INVALID_UTF8: &str = "InvalidUtf8";
pub const ALREADY_EXISTS: &str = "AlreadyExists";
pub const ARG_OUT_OF_RANGE: &str = "ArgOutOfRange";
pub const WOULD_BLOCK: &str = "WouldBlock";
pub const BROKEN_PIPE: &str = "BrokenPipe";

// The first slot is protected by the checked-binding pass. For writes it
// keeps the original text alive until the caller extracts its byte length.
type Pair = [Rc<str>; 2];
type ResultOf<T> = Result<T, &'static str>;

fn pair(result: ResultOf<impl Into<Rc<str>>>) -> Pair {
    match result {
        Ok(data) => [data.into(), "".into()],
        Err(error) => ["".into(), error.into()],
    }
}

fn validate_path(path: &str) -> ResultOf<()> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES || path.as_bytes().contains(&0) {
        Err(INVALID_PATH)
    } else {
        Ok(())
    }
}

pub fn join_path(base: &str, part: &str) -> Pair {
    pair((|| {
        validate_path(base)?;
        validate_path(part)?;
        if part.starts_with('/') {
            return Err(INVALID_PATH);
        }
        let joined = format!("{}/{part}", base.trim_end_matches('/'));
        validate_path(&joined)?;
        Ok(joined)
    })())
}

fn open_error(error: io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => NOT_FOUND,
        io::ErrorKind::PermissionDenied => PERMISSION_DENIED,
        _ => IO_ERROR,
    }
}

fn stream_error(error: io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::WouldBlock => WOULD_BLOCK,
        io::ErrorKind::BrokenPipe => BROKEN_PIPE,
        _ => IO_ERROR,
    }
}

fn retry<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match operation() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

// Never let the stream prefetch past the one extra byte used to detect
// overflow. A later readStdin call must see the remaining bytes.
fn read_bytes(mut reader: impl Read, limit: i32) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buf = [0u8; 8192];
    let max = limit as usize + 1;
    while bytes.len() < max {
        let want = buf.len().min(max - bytes.len());
        let n = retry(|| reader.read(&mut buf[..want]))?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    Ok(bytes)
}

fn decode(bytes: Vec<u8>, limit: i32) -> ResultOf<String> {
    if bytes.len() > limit as usize {
        return Err(TOO_LARGE);
    }
    String::from_utf8(bytes).map_err(|_| INVALID_UTF8)
}

fn read_file(path: &str, limit: i32) -> ResultOf<String> {
    if !(0..=MAX_LIMIT).contains(&limit) {
        return Err(INVALID_LIMIT);
    }
    validate_path(path)?;
    let file = file_io::open_read(path.as_ref()).map_err(open_error)?;
    let bytes = if retry(|| file_io::regular(&file)).unwrap_or(false) {
        read_bytes(&file, limit).map_err(|_| IO_ERROR)
    } else {
        Err(IO_ERROR)
    };
    file_io::close(file).map_err(|_| IO_ERROR)?;
    decode(bytes?, limit)
}

pub fn read_text(path: &str, limit: i32) -> Pair {
    pair(read_file(path, limit))
}

struct StandardInput;

impl Read for StandardInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        file_io::read(0, buf)
    }
}

pub fn read_stdin(limit: i32) -> Pair {
    pair(if (0..=MAX_LIMIT).contains(&limit) {
        read_bytes(StandardInput, limit)
            .map_err(stream_error)
            .and_then(|bytes| decode(bytes, limit))
    } else {
        Err(INVALID_LIMIT)
    })
}

fn check_size(text: &str) -> ResultOf<()> {
    if text.len() > MAX_LIMIT as usize {
        Err(TOO_LARGE)
    } else {
        Ok(())
    }
}

pub fn write_text_new(path: &str, text: &Rc<str>) -> Pair {
    pair((|| {
        validate_path(path)?;
        let (parent, name) = match path.rsplit_once('/') {
            Some(("", name)) => ("/", name),
            Some(pair) => pair,
            None => (".", path),
        };
        if matches!(name, "" | "." | "..") {
            return Err(INVALID_PATH);
        }
        check_size(text)?;
        publish(parent, name, text.as_bytes())?;
        Ok(text.clone())
    })())
}

// The Linux x86-64 syscall is available even when the musl runtime has no
// renameat2 wrapper. Never fall back to a check followed by ordinary rename.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn publish(parent: &str, name: &str, bytes: &[u8]) -> ResultOf<()> {
    use std::ffi::CString;
    let dir = file_io::directory(parent).map_err(open_error)?;
    let result = (|| {
        let dest = CString::new(name).map_err(|_| INVALID_PATH)?;
        for attempt in 0..64 {
            let tmp = format!(".jx-{}-{attempt}", std::process::id());
            if tmp == name {
                continue;
            }
            let tmp = CString::new(tmp).unwrap();
            let mut file = match retry(|| file_io::create(&dir, &tmp)) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(open_error(e)),
            };
            let written = file.write_all(bytes).map_err(|_| IO_ERROR);
            let closed = file_io::close(file).map_err(|_| IO_ERROR);
            let result = written.and(closed).and_then(|()| {
                retry(|| file_io::rename_new(&dir, &tmp, &dest)).map_err(|e| {
                    if e.kind() == io::ErrorKind::AlreadyExists {
                        ALREADY_EXISTS
                    } else {
                        open_error(e)
                    }
                })
            });
            if result.is_err() {
                let _ = retry(|| file_io::unlink(&dir, &tmp));
            }
            return result;
        }
        Err(IO_ERROR)
    })();
    result.and(file_io::close(dir).map_err(|_| IO_ERROR))
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn publish(_: &str, _: &str, _: &[u8]) -> ResultOf<()> {
    Err(IO_ERROR)
}

static STDERR_NEEDS_LF: AtomicBool = AtomicBool::new(false);

fn write_stream(fd: i32, text: &Rc<str>) -> ResultOf<Rc<str>> {
    check_size(text)?;
    if fd == 1 {
        // Keep earlier print calls in order. Do not leave a failed user
        // write buffered in Rust's stdout for a later implicit retry.
        io::stdout().flush().map_err(stream_error)?;
    }
    let mut rest = text.as_bytes();
    while !rest.is_empty() {
        let n = retry(|| file_io::write(fd, rest)).map_err(stream_error)?;
        if n == 0 {
            return Err(IO_ERROR);
        }
        if fd == 2 {
            STDERR_NEEDS_LF.store(rest[n - 1] != b'\n', Ordering::Relaxed);
        }
        rest = &rest[n..];
    }
    Ok(text.clone())
}

pub fn write_stdout(text: &Rc<str>) -> Pair {
    pair(write_stream(1, text))
}

pub fn write_stderr(text: &Rc<str>) -> Pair {
    pair(write_stream(2, text))
}

pub fn ensure_diagnostic_line() {
    if STDERR_NEEDS_LF.swap(false, Ordering::Relaxed) {
        let _ = io::stderr().write_all(b"\n");
    }
}

static ARGS: OnceLock<Vec<OsString>> = OnceLock::new();
static EXIT_CODE: AtomicU8 = AtomicU8::new(0);

// The driver initializes this even when no arguments were supplied. Only
// standalone Rust programs use the default process argument tail.
pub fn set_args(args: Vec<OsString>) {
    ARGS.set(args)
        .expect("program arguments already initialized");
}

fn args() -> &'static [OsString] {
    ARGS.get_or_init(|| std::env::args_os().skip(1).collect())
}

pub fn arg_count() -> i32 {
    args().len() as i32
}

pub fn arg(index: i32) -> Pair {
    pair(
        args()
            .get(index as usize)
            .ok_or(ARG_OUT_OF_RANGE)
            .and_then(|arg| arg.to_str().ok_or(INVALID_UTF8)),
    )
}

pub fn set_exit_code(code: i32) -> ResultOf<i32> {
    let code = u8::try_from(code).map_err(|_| "exit code must be in 0..255")?;
    EXIT_CODE.store(code, Ordering::Relaxed);
    Ok(0)
}

pub fn exit_code() -> u8 {
    EXIT_CODE.load(Ordering::Relaxed)
}

// Platform tools shared by the VM and generated Rust. Each directory entry
// is a single UTF-8 component. NUL cannot occur in a Linux file name.
pub const INVALID_NAME: &str = "InvalidName";
pub const NOT_EMPTY: &str = "NotEmpty";
pub const INVALID_ARGUMENT: &str = "InvalidArgument";
pub const SIGNALED: &str = "Signaled";
pub const MAX_ARGS: usize = 128;
pub const MAX_ARG_BYTES: usize = 65536;

pub fn edit_dir(path: &Rc<str>, create: bool) -> Pair {
    pair((|| {
        validate_path(path)?;
        let result = if create {
            let builder = &mut std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(builder, 0o700);
            builder.create(path.as_ref())
        } else {
            std::fs::remove_dir(path.as_ref())
        };
        result.map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists if create => ALREADY_EXISTS,
            io::ErrorKind::DirectoryNotEmpty => NOT_EMPTY,
            _ => open_error(e),
        })?;
        Ok(path.clone())
    })())
}

pub fn read_dir(path: &str, limit: i32) -> Pair {
    pair((|| {
        if !(0..=MAX_LIMIT).contains(&limit) {
            return Err(INVALID_LIMIT);
        }
        validate_path(path)?;
        let mut bytes = Vec::new();
        for entry in std::fs::read_dir(path).map_err(open_error)? {
            let name = entry.map_err(|_| IO_ERROR)?.file_name();
            let name = name.as_encoded_bytes();
            if !bytes.is_empty() {
                bytes.push(0);
            }
            if bytes.len() + name.len() > limit as usize {
                return Err(TOO_LARGE);
            }
            bytes.extend_from_slice(name);
        }
        decode(bytes, limit)
    })())
}

pub fn current_dir() -> Pair {
    pair((|| {
        let path = std::env::current_dir().map_err(open_error)?;
        if path.as_os_str().len() > MAX_PATH_BYTES {
            return Err(TOO_LARGE);
        }
        path.into_os_string()
            .into_string()
            .map_err(|_| INVALID_UTF8)
    })())
}

pub fn get_env(name: &str) -> Pair {
    pair((|| {
        if name.is_empty() || name.len() > MAX_PATH_BYTES || name.contains(['=', '\0']) {
            return Err(INVALID_NAME);
        }
        std::env::var_os(name)
            .ok_or(NOT_FOUND)?
            .into_string()
            .map_err(|_| INVALID_UTF8)
    })())
}

// The internal pair is two text handles. Reuse the byte-count projection
// for the bounded (0..255) exit status. No padding bytes escape the binding.
pub fn run_process(path: &str, args: &[Rc<str>]) -> Pair {
    pair((|| {
        validate_path(path)?;
        if !path.contains('/') {
            return Err(INVALID_PATH);
        }
        if args.len() > MAX_ARGS {
            return Err(TOO_LARGE);
        }
        let mut size = 0;
        for arg in args {
            size += arg.len() + 1;
            if size > MAX_ARG_BYTES {
                return Err(TOO_LARGE);
            }
            if arg.contains('\0') {
                return Err(INVALID_ARGUMENT);
            }
        }
        io::stdout().flush().map_err(stream_error)?;
        let code = spawn_wait(path, args)?;
        Ok("\0".repeat(code as usize))
    })())
}

#[cfg(target_os = "linux")]
fn spawn_wait(path: &str, args: &[Rc<str>]) -> ResultOf<u8> {
    use std::ffi::{CString, c_char, c_void};
    use std::ptr::null;
    unsafe extern "C" {
        fn posix_spawn(
            pid: *mut i32,
            path: *const c_char,
            actions: *const c_void,
            attr: *const c_void,
            argv: *const *const c_char,
            envp: *const *const c_char,
        ) -> i32;
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
    }
    // Call the named executable directly, without PATH search or a shell.
    let strings: Vec<_> = std::iter::once(path)
        .chain(args.iter().map(AsRef::as_ref))
        .map(|s| CString::new(s).unwrap())
        .collect();
    let argv: Vec<_> = strings.iter().map(|s| s.as_ptr()).chain([null()]).collect();
    let mut pid = 0;
    // SAFETY: all strings remain live, argv and the empty environment are
    // null-terminated. A successful call writes the new child PID.
    let error = unsafe {
        posix_spawn(
            &mut pid,
            argv[0],
            null(),
            null(),
            argv.as_ptr(),
            [null()].as_ptr(),
        )
    };
    if error != 0 {
        return Err(open_error(io::Error::from_raw_os_error(error)));
    }
    let mut status = 0;
    retry(|| {
        // SAFETY: wait only on the child just started, with writable status.
        if unsafe { waitpid(pid, &mut status, 0) } == pid {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    })
    .map_err(|_| IO_ERROR)?;
    if status & 127 != 0 {
        return Err(SIGNALED);
    }
    Ok((status >> 8) as u8)
}

#[cfg(not(target_os = "linux"))]
fn spawn_wait(_: &str, _: &[Rc<str>]) -> ResultOf<u8> {
    Err("Unsupported")
}

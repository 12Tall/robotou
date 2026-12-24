//! Software-rendered libmpv backend. `Player` holds raw pointers, so it is
//! automatically `!Send + !Sync`: create, use and drop it on one thread.

use std::ffi::{c_char, c_int, c_ulong, c_void, CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::ptr;
use std::sync::OnceLock;

use libloading::Library;

// mpv/client.h
const FORMAT_FLAG: c_int = 3;
const FORMAT_DOUBLE: c_int = 5;
const ERROR_OPTION_NOT_FOUND: c_int = -5;
const EVENT_NONE: c_int = 0;
const EVENT_SHUTDOWN: c_int = 1;
const EVENT_END_FILE: c_int = 7;
const EVENT_FILE_LOADED: c_int = 8;
const EVENT_VIDEO_RECONFIG: c_int = 17;
const EVENT_PLAYBACK_RESTART: c_int = 21;
const EVENT_PROPERTY_CHANGE: c_int = 22;
const END_EOF: c_int = 0;
const END_ERROR: c_int = 4;
const END_REDIRECT: c_int = 5;

// mpv/render.h
const PARAM_END: c_int = 0;
const PARAM_API_TYPE: c_int = 1;
const PARAM_BLOCK_FOR_TARGET_TIME: c_int = 12;
const PARAM_SW_SIZE: c_int = 17;
const PARAM_SW_FORMAT: c_int = 18;
const PARAM_SW_STRIDE: c_int = 19;
const PARAM_SW_POINTER: c_int = 20;
const UPDATE_FRAME: u64 = 1;

const MAX_DIM: u32 = 8192;

#[repr(C)]
struct Event {
    id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct EndFile {
    reason: c_int,
    error: c_int,
    playlist_entry_id: i64,
    playlist_insert_id: i64,
    playlist_insert_num_entries: c_int,
}

#[repr(C)]
struct Param {
    kind: c_int,
    data: *mut c_void,
}

/// 64-byte aligned storage, as recommended for the SW surface and stride.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Block([u8; 64]);

macro_rules! api {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Api {
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            _lib: Library,
        }
        impl Api {
            fn load() -> Result<Self, String> {
                // SAFETY: signatures match the libmpv 2.x headers. The copied
                // pointers stay valid because `_lib` is stored beside them.
                unsafe {
                    let lib = Library::new("libmpv.so.2")
                        .map_err(|e| format!("cannot load libmpv.so.2: {e}"))?;
                    $(let $name = *lib
                        .get::<unsafe extern "C" fn($($arg),*) $(-> $ret)?>(
                            concat!("mpv_", stringify!($name), "\0").as_bytes(),
                        )
                        .map_err(|e| format!("incompatible libmpv: {e}"))?;)*
                    Ok(Self { $($name,)* _lib: lib })
                }
            }
        }
    };
}

api! {
    stream_cb_add_ro: fn(*mut c_void,*const c_char,*mut c_void,super::blocks::Open)->c_int;
    client_api_version: fn() -> c_ulong;
    error_string: fn(c_int) -> *const c_char;
    create: fn() -> *mut c_void;
    initialize: fn(*mut c_void) -> c_int;
    terminate_destroy: fn(*mut c_void);
    set_option_string: fn(*mut c_void, *const c_char, *const c_char) -> c_int;
    command: fn(*mut c_void, *const *const c_char) -> c_int;
    get_property: fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int;
    observe_property: fn(*mut c_void, u64, *const c_char, c_int) -> c_int;
    wait_event: fn(*mut c_void, f64) -> *mut Event;
    render_context_create: fn(*mut *mut c_void, *mut c_void, *mut Param) -> c_int;
    render_context_update: fn(*mut c_void) -> u64;
    render_context_render: fn(*mut c_void, *mut Param) -> c_int;
    render_context_free: fn(*mut c_void);
}

impl Api {
    /// Kept in a static and never unloaded: libmpv's dependencies may leave
    /// thread-local destructors behind, which makes dlclose hazardous.
    fn get() -> Result<&'static Self, String> {
        static API: OnceLock<Result<Api, String>> = OnceLock::new();
        let api = API.get_or_init(Api::load).as_ref().map_err(Clone::clone)?;
        // SAFETY: takes no arguments and has no preconditions.
        if unsafe { (api.client_api_version)() } >> 16 != 2 {
            return Err("unsupported libmpv API version".into());
        }
        Ok(api)
    }

    fn check(&self, what: &str, code: c_int) -> Result<(), String> {
        if code >= 0 {
            return Ok(());
        }
        // SAFETY: returns a static NUL-terminated string for any code.
        let msg = unsafe { CStr::from_ptr((self.error_string)(code)) };
        Err(format!("{what}: {}", msg.to_string_lossy()))
    }
}

/// (name, value, required). Optional entries vary by mpv version or build.
const OPTIONS: &[(&str, &str, bool)] = &[
    #[cfg(test)]
    ("ao", "null", true),
    ("config", "no", true),
    ("tls-verify", "yes", true),
    ("demuxer-max-bytes", "32MiB", true),
    ("demuxer-max-back-bytes", "8MiB", true),
    ("vd-lavc-threads", "4", true),
    ("terminal", "no", true),
    ("load-scripts", "no", true),
    ("vo", "libmpv", true),
    ("force-window", "no", true),
    ("hwdec", "no", true),
    ("idle", "yes", true),
    ("pause", "yes", true),
    ("keep-open", "yes", true),
    ("osd-level", "0", true),
    ("sub-auto", "no", true),
    ("audio-file-auto", "no", true),
    ("resume-playback", "no", true),
    ("load-unsafe-playlists", "no", false),
    // Bypasses mpv's playlist, directory, EDL, CUE and archive demuxers.
    ("demuxer", "lavf", true),
    ("input-default-bindings", "no", true),
    ("audio-fallback-to-null", "yes", false),
    ("video-timing-offset", "0", false),
    ("network-timeout", "12", false),
    ("autoload-files", "no", false),
    ("autocreate-playlist", "no", false),
    ("cover-art-auto", "no", false),
    ("load-auto-profiles", "no", false),
    ("ytdl", "no", false),
    ("osc", "no", false),
    ("load-stats-overlay", "no", false),
    ("load-osd-console", "no", false),
    ("load-console", "no", false),
    ("load-commands", "no", false),
    ("load-select", "no", false),
    ("load-positioning", "no", false),
    ("load-context-menu", "no", false),
];

const FORMATS: &str = "matroska,mov,avi,mpeg,mpegts,mpegvideo,ogg,flv,asf,nut,mxf,rm,\
dv,ivf,obu,h264,hevc,yuv4mpegpipe,gif,wav,mp3,flac,aac,ac3,eac3,aiff";

const PROPERTIES: &[&str] = &[
    "pause",
    "volume",
    "mute",
    "speed",
    "time-pos",
    "percent-pos",
    "chapter",
    "aid",
    "vid",
    "sid",
    "sub-visibility",
    "sub-delay",
    "audio-delay",
    "loop-file",
    "video-rotate",
];

pub(super) struct Player {
    api: &'static Api,
    mpv: *mut c_void,
    render: *mut c_void,
    pixels: Vec<Block>,
}

impl Player {
    /// Starts loading, paused. Load errors and the first frame arrive via `poll`.
    pub(super) fn open(source: &str, network: bool, blocks: bool) -> Result<Self, String> {
        let target = if blocks {
            if !source.starts_with("rtmedia://track.") || network {
                return Err("invalid media block source".into());
            }
            cstring(source)?
        } else if network {
            http_url(source)?
        } else {
            local_file(source)?
        };
        let api = Api::get()?;
        // SAFETY: symbol is valid; null is handled below.
        let mpv = unsafe { (api.create)() };
        if mpv.is_null() {
            return Err("cannot create mpv (LC_NUMERIC must be \"C\")".into());
        }
        // From here on, Drop cleans up after any early return.
        let mut player = Self {
            api,
            mpv,
            render: ptr::null_mut(),
            pixels: Vec::new(),
        };

        for &(name, value, required) in OPTIONS {
            player.option(name, value, required)?;
        }
        // Only explicitly selected HTTP(S) streams may resolve nested playlist
        // segments. Their FFmpeg whitelist excludes local files and pipes.
        player.option(
            "access-references",
            if network { "yes" } else { "no" },
            true,
        )?;
        let (protocols, formats) = if network {
            (
                "http,https,httpproxy,tcp,tls,crypto",
                format!("{FORMATS},hls,webvtt"),
            )
        } else {
            (if blocks { "rtmedia" } else { "file" }, FORMATS.to_owned())
        };
        let demuxer = format!("protocol_whitelist=[{protocols}],format_whitelist=[{formats}]");
        player.option("demuxer-lavf-o", &demuxer, true)?;
        let mut stream = format!("protocol_whitelist=[{protocols}]");
        if network {
            // Limit retries to interrupted transfers. Never loop a completed VOD at EOF.
            stream.push_str(",reconnect=1,reconnect_streamed=1,reconnect_delay_max=3");
        }
        player.option("stream-lavf-o", &stream, true)?;

        // SAFETY: live handle, initialized exactly once.
        api.check("mpv initialization", unsafe { (api.initialize)(mpv) })?;

        if blocks {
            // SAFETY: the process owns the static callback table and stream until exit.
            api.check("media block stream", unsafe {
                (api.stream_cb_add_ro)(
                    mpv,
                    c"rtmedia".as_ptr(),
                    ptr::null_mut(),
                    super::blocks::open,
                )
            })?;
        }
        let mut params = [
            Param {
                kind: PARAM_API_TYPE,
                data: c"sw".as_ptr() as *mut c_void,
            },
            Param {
                kind: PARAM_END,
                data: ptr::null_mut(),
            },
        ];
        // SAFETY: params are terminated and outlive the call; mpv does not
        // write through the API type string.
        let code =
            unsafe { (api.render_context_create)(&mut player.render, mpv, params.as_mut_ptr()) };
        api.check("software renderer", code)?;

        // SAFETY: live handle and a static NUL-terminated name.
        let code = unsafe { (api.observe_property)(mpv, 0, c"eof-reached".as_ptr(), FORMAT_FLAG) };
        api.check("property observer", code)?;

        player.run(&[cstring("loadfile")?, target, cstring("replace")?])?;
        Ok(player)
    }

    /// Runs an allowlisted command, so callers cannot reach `run`, `loadfile`,
    /// script loading, or the protocol options.
    pub(super) fn command(&mut self, args: &[&str]) -> Result<(), String> {
        let allowed = match args {
            ["seek", _, ..] | ["frame-step"] | ["frame-back-step"] | ["stop"] => true,
            ["set" | "add" | "cycle" | "multiply", name, ..] => PROPERTIES.contains(name),
            _ => false,
        };
        if !allowed {
            return Err("player command not allowed".into());
        }
        let args = args
            .iter()
            .map(|a| cstring(a))
            .collect::<Result<Vec<_>, _>>()?;
        self.run(&args)
    }

    pub(super) fn number(&self, name: &str) -> Option<f64> {
        let name = CString::new(name).ok()?;
        let mut value = 0f64;
        // SAFETY: FORMAT_DOUBLE writes one f64 to a live, aligned location.
        let code = unsafe {
            (self.api.get_property)(
                self.mpv,
                name.as_ptr(),
                FORMAT_DOUBLE,
                (&mut value as *mut f64).cast(),
            )
        };
        (code >= 0 && value.is_finite()).then_some(value)
    }

    pub(super) fn flag(&self, name: &str) -> bool {
        let Ok(name) = CString::new(name) else {
            return false;
        };
        let mut value: c_int = 0;
        // SAFETY: FORMAT_FLAG writes one C int to a live, aligned location.
        let code = unsafe {
            (self.api.get_property)(
                self.mpv,
                name.as_ptr(),
                FORMAT_FLAG,
                (&mut value as *mut c_int).cast(),
            )
        };
        code >= 0 && value != 0
    }

    /// Drains events without blocking. `true` means redraw or refresh state.
    /// Each playback error is reported once. At EOF the last frame stays up and
    /// `flag("eof-reached")` becomes true.
    pub(super) fn poll(&mut self) -> Result<bool, String> {
        let mut changed = false;
        let mut failure = None;
        loop {
            // SAFETY: only this thread waits on the handle. The event is valid
            // until the next wait_event call, and no reference outlives this pass.
            let event = unsafe { &*(self.api.wait_event)(self.mpv, 0.0) };
            match event.id {
                EVENT_NONE => break,
                EVENT_SHUTDOWN => {
                    failure.get_or_insert_with(|| "player shut down".to_owned());
                    break;
                }
                EVENT_END_FILE if !event.data.is_null() => {
                    // SAFETY: END_FILE data points to mpv_event_end_file.
                    let end = unsafe { &*event.data.cast::<EndFile>() };
                    match end.reason {
                        END_ERROR => {
                            let error = self
                                .api
                                .check("playback failed", end.error)
                                .err()
                                .unwrap_or_else(|| "playback failed".into());
                            failure.get_or_insert(error);
                        }
                        END_REDIRECT => {
                            failure.get_or_insert_with(|| "playlists are not supported".into());
                        }
                        END_EOF => changed = true,
                        _ => {}
                    }
                }
                EVENT_FILE_LOADED
                | EVENT_VIDEO_RECONFIG
                | EVENT_PLAYBACK_RESTART
                | EVENT_PROPERTY_CHANGE => changed = true,
                _ => {}
            }
        }
        // SAFETY: render is non-null and live once `open` has succeeded.
        let update = unsafe { (self.api.render_context_update)(self.render) };
        match failure {
            Some(error) => Err(error),
            None => Ok(changed || update & UPDATE_FRAME != 0),
        }
    }

    /// Returns tightly packed, opaque RGBA (`w * h * 4` bytes), letterboxed by mpv.
    pub(super) fn render(&mut self, w: u32, h: u32) -> Result<Vec<u8>, String> {
        if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
            return Err("invalid render size".into());
        }
        let row = (w as usize).checked_mul(4).ok_or("render size overflow")?;
        let blocks = row.div_ceil(64);
        let mut stride = blocks * 64;
        let count = blocks
            .checked_mul(h as usize)
            .ok_or("render size overflow")?;
        let out_len = row.checked_mul(h as usize).ok_or("render size overflow")?;
        self.pixels.resize(count, Block([0; 64]));

        let mut size = [w as c_int, h as c_int];
        let mut block: c_int = 0;
        let mut params = [
            Param {
                kind: PARAM_SW_SIZE,
                data: size.as_mut_ptr().cast(),
            },
            Param {
                kind: PARAM_SW_FORMAT,
                data: c"rgb0".as_ptr() as *mut c_void,
            },
            Param {
                kind: PARAM_SW_STRIDE,
                data: (&mut stride as *mut usize).cast(),
            },
            Param {
                kind: PARAM_SW_POINTER,
                data: self.pixels.as_mut_ptr().cast(),
            },
            Param {
                kind: PARAM_BLOCK_FOR_TARGET_TIME,
                data: (&mut block as *mut c_int).cast(),
            },
            Param {
                kind: PARAM_END,
                data: ptr::null_mut(),
            },
        ];
        // SAFETY: the surface is exactly stride * h writable bytes, 64-byte
        // aligned. All parameters outlive this synchronous call, and mpv does
        // not keep the surface pointer or write to the format string.
        let code = unsafe { (self.api.render_context_render)(self.render, params.as_mut_ptr()) };
        self.api.check("render failed", code)?;

        // SAFETY: Block is 64 initialized bytes with no padding, and the
        // vector holds `count` of them.
        let bytes =
            unsafe { std::slice::from_raw_parts(self.pixels.as_ptr().cast::<u8>(), count * 64) };
        let mut out = Vec::with_capacity(out_len);
        for line in bytes.chunks_exact(blocks * 64) {
            out.extend_from_slice(&line[..row]);
        }
        for alpha in out[3..].iter_mut().step_by(4) {
            *alpha = 255;
        }
        Ok(out)
    }

    fn option(&mut self, name: &str, value: &str, required: bool) -> Result<(), String> {
        let (key, val) = (cstring(name)?, cstring(value)?);
        // SAFETY: live handle; mpv copies both strings.
        let code = unsafe { (self.api.set_option_string)(self.mpv, key.as_ptr(), val.as_ptr()) };
        if !required && code == ERROR_OPTION_NOT_FOUND {
            return Ok(());
        }
        self.api.check(&format!("mpv option {name}"), code)
    }

    fn run(&mut self, args: &[CString]) -> Result<(), String> {
        let mut argv: Vec<*const c_char> = args.iter().map(|a| a.as_ptr()).collect();
        argv.push(ptr::null());
        // SAFETY: argv is null-terminated and its strings outlive the call.
        let code = unsafe { (self.api.command)(self.mpv, argv.as_ptr()) };
        self.api.check("player command failed", code)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        // SAFETY: both pointers are owned and freed once. The render context
        // must be freed before the core; `api` is 'static.
        unsafe {
            if !self.render.is_null() {
                (self.api.render_context_free)(self.render);
            }
            (self.api.terminate_destroy)(self.mpv);
        }
    }
}

fn cstring(s: &str) -> Result<CString, String> {
    CString::new(s).map_err(|_| "argument contains a NUL byte".into())
}

fn http_url(source: &str) -> Result<CString, String> {
    let (scheme, rest) = source.split_once("://").ok_or("expected an HTTP(S) URL")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https")
        || rest.is_empty()
        || rest.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("expected an HTTP(S) URL".into());
    }
    cstring(&format!("{scheme}://{rest}"))
}

/// An absolute path cannot be mistaken for a URL or an mpv pseudo-protocol.
fn local_file(source: &str) -> Result<CString, String> {
    let path = std::fs::canonicalize(source)
        .map_err(|e| format!("cannot open media file: {}", e.kind()))?;
    if !path.is_file() {
        return Err("media source is not a regular file".into());
    }
    CString::new(path.as_os_str().as_bytes()).map_err(|_| "invalid media path".into())
}

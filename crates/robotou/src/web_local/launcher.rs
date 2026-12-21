use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{mpsc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// How a local web surface was opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMode {
    /// Opened in a Chromium-family app window.
    AppWindow(String),
    /// Opened through the platform's default browser launcher.
    SystemBrowser(String),
    /// No GUI or usable browser launcher was available.
    Unavailable(String),
}

/// Platform-dependent launcher behavior, injectable in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    MacOs,
    Unix,
}

impl Platform {
    fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Unix
        }
    }
}

/// Optional caller-owned environment overrides.
///
/// Mail can retain `ROBOTOU_MAIL_WEB_HEADLESS` and `ROBOTOU_MAIL_WEB_GUI`; FileWeb should pass
/// [`EnvOverrides::NONE`] so Mail-only environment variables do not affect it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvOverrides<'a> {
    pub force_headless: Option<&'a str>,
    pub force_gui: Option<&'a str>,
}

impl EnvOverrides<'static> {
    pub const NONE: Self = Self {
        force_headless: None,
        force_gui: None,
    };

    pub const MAIL: Self = Self {
        force_headless: Some("ROBOTOU_MAIL_WEB_HEADLESS"),
        force_gui: Some("ROBOTOU_MAIL_WEB_GUI"),
    };
}

/// Hook for locating an executable without invoking a shell.
pub type BinaryLookup<'a> = dyn Fn(&str) -> Option<String> + 'a;
/// Hook for launching an executable with an argv vector, without shell interpolation.
pub type CommandLauncher<'a> = dyn Fn(&str, &[String]) -> Result<(), String> + 'a;

/// Detects a local GUI without any product-specific environment overrides.
pub fn detect_gui_available() -> bool {
    detect_gui_available_with(|key| std::env::var(key).ok())
}

/// Testable GUI detection without product-specific overrides.
pub fn detect_gui_available_with<F>(env: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    detect_gui_available_with_overrides(Platform::current(), EnvOverrides::NONE, env)
}

/// Testable GUI detection with caller-owned override names.
pub fn detect_gui_available_with_overrides<F>(
    platform: Platform,
    overrides: EnvOverrides<'_>,
    env: F,
) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let truthy = |key: &str| {
        env(key).is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    };
    if overrides.force_headless.is_some_and(truthy) {
        return false;
    }
    if overrides.force_gui.is_some_and(truthy) {
        return true;
    }

    let non_empty = |key: &str| env(key).is_some_and(|value| !value.trim().is_empty());
    let over_ssh = non_empty("SSH_CONNECTION") || non_empty("SSH_CLIENT") || non_empty("SSH_TTY");
    match platform {
        Platform::Windows => !over_ssh,
        Platform::MacOs => !over_ssh || non_empty("DISPLAY"),
        Platform::Unix => non_empty("DISPLAY") || non_empty("WAYLAND_DISPLAY"),
    }
}

/// Opens `url` in app mode, then falls back to the platform browser launcher.
pub fn launch_app_window(url: &str) -> LaunchMode {
    let finder = |name: &str| find_binary_on_path(name);
    let launcher = |binary: &str, args: &[String]| spawn_detached(binary, args);
    launch_app_window_with(
        url,
        detect_gui_available(),
        Platform::current(),
        &finder,
        &launcher,
    )
}

/// Injectable launcher used by Mail and FileWeb adapters.
pub fn launch_app_window_with(
    url: &str,
    gui_available: bool,
    platform: Platform,
    find_binary: &BinaryLookup<'_>,
    spawn_command: &CommandLauncher<'_>,
) -> LaunchMode {
    if !gui_available {
        return LaunchMode::Unavailable(
            "no GUI display detected (headless or SSH session without DISPLAY/WAYLAND_DISPLAY)"
                .into(),
        );
    }

    let mut errors = Vec::new();
    for candidate in app_candidates(platform) {
        if let Some(resolved) = find_binary(candidate) {
            let args = vec![format!("--app={url}"), "--new-window".to_string()];
            match spawn_command(&resolved, &args) {
                Ok(()) => return LaunchMode::AppWindow(resolved),
                Err(error) => errors.push(format!("{resolved}: {error}")),
            }
        }
    }

    let (system_binary, system_args) = system_launcher(platform, url);
    if let Some(resolved) = find_binary(system_binary) {
        match spawn_command(&resolved, &system_args) {
            Ok(()) => return LaunchMode::SystemBrowser(resolved),
            Err(error) => errors.push(format!("{resolved}: {error}")),
        }
    } else {
        errors.push(format!("{system_binary}: not found on PATH"));
    }

    LaunchMode::Unavailable(format!(
        "could not launch browser window ({})",
        errors.join("; ")
    ))
}

fn app_candidates(platform: Platform) -> &'static [&'static str] {
    match platform {
        Platform::Windows => &["msedge", "chrome", "brave", "chromium"],
        Platform::MacOs => &[
            "google-chrome",
            "chromium",
            "microsoft-edge",
            "brave-browser",
        ],
        Platform::Unix => &[
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
            "microsoft-edge",
            "microsoft-edge-stable",
            "brave-browser",
            "brave",
        ],
    }
}

/// Only a browser executable, never a shell command or a desktop URL opener.
pub(crate) fn snapshot_browser() -> Option<(String, bool)> {
    if let Ok(path) = std::env::var("ROBOTOU_WEB_BROWSER") {
        let file = Path::new(&path);
        let firefox = file
            .file_name()?
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with("firefox");
        return (file.is_absolute() && is_executable_file(file)).then_some((path, firefox));
    }
    let chromium = app_candidates(Platform::current())
        .iter()
        .find_map(|name| find_binary_on_path(name));
    if let Some(binary) = chromium {
        return Some((binary, false));
    }
    if let Some(binary) = find_binary_on_path("firefox") {
        return Some((binary, true));
    }
    #[cfg(target_os = "macos")]
    for (path, firefox) in [
        (
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            false,
        ),
        ("/Applications/Firefox.app/Contents/MacOS/firefox", true),
    ] {
        if is_executable_file(Path::new(path)) {
            return Some((path.into(), firefox));
        }
    }
    None
}

fn system_launcher(platform: Platform, url: &str) -> (&'static str, Vec<String>) {
    match platform {
        Platform::Windows => (
            "rundll32",
            vec!["url.dll,FileProtocolHandler".into(), url.to_string()],
        ),
        Platform::MacOs => ("open", vec![url.to_string()]),
        Platform::Unix => ("xdg-open", vec![url.to_string()]),
    }
}

fn find_binary_on_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(target_os = "windows") {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".into())
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        vec![String::new()]
    };

    for directory in std::env::split_paths(&path) {
        for extension in &extensions {
            let candidate = if extension.is_empty()
                || name
                    .to_ascii_lowercase()
                    .ends_with(&extension.to_ascii_lowercase())
            {
                directory.join(name)
            } else {
                directory.join(format!("{name}{extension}"))
            };
            if is_executable_file(&candidate) {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        windows_browser_paths(name)
            .into_iter()
            .find(|extra| Path::new(extra).is_file())
    }
    #[cfg(not(target_os = "windows"))]
    None
}

#[cfg(target_os = "windows")]
fn windows_browser_paths(name: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let bases = [
        std::env::var("PROGRAMFILES").ok(),
        std::env::var("PROGRAMFILES(X86)").ok(),
        std::env::var("LOCALAPPDATA").ok(),
    ];
    let relative: &[&str] = match name {
        "msedge" => &["Microsoft\\Edge\\Application\\msedge.exe"],
        "chrome" => &["Google\\Chrome\\Application\\chrome.exe"],
        "brave" => &["BraveSoftware\\Brave-Browser\\Application\\brave.exe"],
        "chromium" => &["Chromium\\Application\\chrome.exe"],
        _ => &[],
    };
    for base in bases.into_iter().flatten() {
        for suffix in relative {
            paths.push(format!("{base}\\{suffix}"));
        }
    }
    paths
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

fn spawn_detached(binary: &str, args: &[String]) -> Result<(), String> {
    spawn_detached_with_reaper(binary, args, browser_reaper())
}

fn spawn_detached_with_reaper(
    binary: &str,
    args: &[String],
    reaper: Result<mpsc::Sender<std::process::Child>, String>,
) -> Result<(), String> {
    let reaper = reaper?;
    let mut child = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    let deadline = Instant::now() + Duration::from_millis(150);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("exited immediately with status {status}")),
            Ok(None) if Instant::now() >= deadline => {
                reaper
                    .send(child)
                    .map_err(|_| "browser process supervisor stopped unexpectedly".to_string())?;
                return Ok(());
            }
            Ok(None) => thread::sleep(Duration::from_millis(15)),
            Err(error) => return Err(format!("failed to check launcher process: {error}")),
        }
    }
}

fn browser_reaper() -> Result<mpsc::Sender<std::process::Child>, String> {
    static REAPER: OnceLock<Result<mpsc::Sender<std::process::Child>, String>> = OnceLock::new();
    REAPER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::channel::<std::process::Child>();
            thread::Builder::new()
                .name("web-browser-supervisor".into())
                .spawn(move || {
                    let mut children: Vec<std::process::Child> = Vec::new();
                    loop {
                        match receiver.recv_timeout(Duration::from_millis(50)) {
                            Ok(child) => children.push(child),
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                        children.retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_))));
                    }
                    for mut child in children {
                        let _ = child.wait();
                    }
                })
                .map(|_| sender)
                .map_err(|error| format!("failed to start browser supervisor: {error}"))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn candidate_order_is_stable_for_chromium_and_edge() {
        assert_eq!(
            app_candidates(Platform::Windows),
            ["msedge", "chrome", "brave", "chromium"]
        );
        assert_eq!(
            app_candidates(Platform::Unix),
            [
                "chromium",
                "chromium-browser",
                "google-chrome",
                "google-chrome-stable",
                "microsoft-edge",
                "microsoft-edge-stable",
                "brave-browser",
                "brave",
            ]
        );
    }

    #[test]
    fn app_launch_uses_argv_without_shell_interpolation() {
        let calls = Mutex::new(Vec::new());
        let url = "http://127.0.0.1:9/app#x; touch /tmp/not-run";
        let mode = launch_app_window_with(
            url,
            true,
            Platform::Unix,
            &|name| (name == "chromium").then(|| "/browser".into()),
            &|binary, args| {
                calls
                    .lock()
                    .unwrap()
                    .push((binary.to_string(), args.to_vec()));
                Ok(())
            },
        );
        assert_eq!(mode, LaunchMode::AppWindow("/browser".into()));
        assert_eq!(
            calls.into_inner().unwrap(),
            vec![(
                "/browser".into(),
                vec![format!("--app={url}"), "--new-window".into()]
            )]
        );
    }

    #[test]
    fn falls_back_to_the_system_browser() {
        let mode = launch_app_window_with(
            "http://127.0.0.1:9/",
            true,
            Platform::Unix,
            &|name| (name == "xdg-open").then(|| "/usr/bin/xdg-open".into()),
            &|_, args| {
                assert_eq!(args, ["http://127.0.0.1:9/"]);
                Ok(())
            },
        );
        assert_eq!(mode, LaunchMode::SystemBrowser("/usr/bin/xdg-open".into()));
    }

    #[test]
    fn headless_does_not_lookup_or_launch_a_browser() {
        let mode = launch_app_window_with(
            "http://127.0.0.1:9/",
            false,
            Platform::Unix,
            &|_| panic!("headless mode must not look up browsers"),
            &|_, _| panic!("headless mode must not launch browsers"),
        );
        assert!(matches!(mode, LaunchMode::Unavailable(_)));
    }

    #[cfg(unix)]
    #[test]
    fn supervisor_start_failure_prevents_browser_process_start() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("started");
        assert!(spawn_detached_with_reaper(
            "/bin/sh",
            &["-c".into(), format!("touch {}", marker.display())],
            Err("injected supervisor failure".into()),
        )
        .is_err());
        assert!(!marker.exists());
    }

    #[test]
    fn mail_overrides_are_opt_in() {
        let env = |key: &str| match key {
            "DISPLAY" => Some(":0".into()),
            "ROBOTOU_MAIL_WEB_HEADLESS" => Some("1".into()),
            _ => None,
        };
        assert!(detect_gui_available_with(env));
        assert!(!detect_gui_available_with_overrides(
            Platform::Unix,
            EnvOverrides::MAIL,
            env
        ));
    }
}

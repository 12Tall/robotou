use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use robotou_core::t;
use robotou_lsp::process::{Process, ProcessExit, Started};
use url::Url;

use super::hosts::{Source, Spawn};
use super::kinds::{detect, extension, hex, image_name, image_size, kind_from_extension, Kind};
use super::{Rule, Settings, FILE_LIMIT, TEXT_LIMIT};

const TIME_LIMIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(20);
const IMAGE_HEADER_LIMIT: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Preview {
    pub text: String,
    pub tool: String,
    pub html: bool,
    pub converted_here: bool,
    pub truncated: bool,
}

#[derive(Debug)]
enum RunError {
    Missing,
    Cancelled,
    TimedOut,
    Failed(String),
}

struct Limits<'a> {
    cancel: &'a AtomicBool,
    deadline: Instant,
}

impl<'a> Limits<'a> {
    fn new(cancel: &'a AtomicBool) -> Self {
        Self {
            cancel,
            deadline: Instant::now() + TIME_LIMIT,
        }
    }

    #[cfg(test)]
    fn for_test(cancel: &'a AtomicBool, duration: Duration) -> Self {
        Self {
            cancel,
            deadline: Instant::now() + duration,
        }
    }

    fn check(&self) -> Result<(), RunError> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(RunError::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(RunError::TimedOut)
        } else {
            Ok(())
        }
    }
}

fn start_tool(
    spawn: &Spawn,
    argv: &[String],
    cwd: &Path,
    limits: &Limits<'_>,
) -> Result<Started, RunError> {
    let spawn = Arc::clone(spawn);
    let argv = argv.to_vec();
    let cwd = cwd.to_path_buf();
    let (tx, rx) = mpsc::sync_channel(0);
    std::thread::spawn(move || {
        let result = spawn(&argv, &cwd);
        if let Err(mpsc::SendError(Ok(mut late))) = tx.send(result) {
            late.process.kill();
        }
    });
    loop {
        limits.check()?;
        match rx.recv_timeout(POLL) {
            Ok(Ok(started)) => return Ok(started),
            Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Err(RunError::Missing)
            }
            Ok(Err(error)) => return Err(RunError::Failed(error.to_string())),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(RunError::Failed(t!(
                    "preview tool start stopped unexpectedly"
                )))
            }
        }
    }
}

fn run_tool(
    spawn: &Spawn,
    argv: &[String],
    cwd: &Path,
    limits: &Limits<'_>,
) -> Result<(String, bool), RunError> {
    let mut started = start_tool(spawn, argv, cwd, limits)?;
    drop(started.stdin);
    let (out_tx, out_rx) = mpsc::channel();
    let mut stdout = started.stdout;
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut truncated = false;
        let mut buf = [0; 16 * 1024];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let room = TEXT_LIMIT.saturating_sub(out.len());
                    out.extend_from_slice(&buf[..n.min(room)]);
                    truncated |= n > room;
                    if truncated {
                        let _ = out_tx.send((out, true));
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = out_tx.send((out, truncated));
    });
    let (err_tx, err_rx) = mpsc::channel();
    if let Some(mut stderr) = started.stderr.take() {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.by_ref().take(64 * 1024).read_to_end(&mut bytes);
            let _ = err_tx.send(bytes);
        });
    } else {
        let _ = err_tx.send(Vec::new());
    }
    let mut output = None;
    let exit = loop {
        if let Err(error) = limits.check() {
            started.process.kill();
            return Err(error);
        }
        if output.is_none() {
            output = out_rx.try_recv().ok();
        }
        if output.as_ref().is_some_and(|(_, truncated)| *truncated) {
            started.process.kill();
            break ProcessExit {
                code: Some(0),
                error: None,
            };
        }
        match started.process.exit() {
            Ok(Some(exit)) if output.is_some() => break exit,
            Ok(_) => {}
            Err(error) => return Err(RunError::Failed(error.to_string())),
        }
        std::thread::sleep(POLL);
    };
    let (bytes, truncated) = output
        .or_else(|| out_rx.recv_timeout(Duration::from_millis(100)).ok())
        .unwrap_or_default();
    let stderr = err_rx
        .recv_timeout(Duration::from_millis(100))
        .unwrap_or_default();
    if !exit.success() {
        let stderr = clean_output(&stderr);
        let why = if !stderr.is_empty() {
            stderr
        } else if let Some(error) = exit.error {
            error
        } else if let Some(code) = exit.code {
            t!("exit status {code}", code)
        } else {
            t!("the tool failed")
        };
        return Err(RunError::Failed(why));
    }
    Ok((clean_output(&bytes), truncated))
}

fn clean_output(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next_if_eq(&'[').is_some() {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if matches!(c, '\n' | '\t') || (!c.is_control() && c != '\u{7f}') {
            out.push(c);
        }
    }
    out
}

fn limited_text(bytes: &[u8]) -> (String, bool) {
    let truncated = bytes.len() > TEXT_LIMIT;
    (
        clean_output(&bytes[..bytes.len().min(TEXT_LIMIT)]),
        truncated,
    )
}

fn command(rule: &Rule, file: &str) -> Vec<String> {
    rule.command
        .iter()
        .map(|word| word.replace("{file}", file))
        .collect()
}

fn words(program: &str, args: &[&str]) -> Vec<String> {
    let mut out = vec![program.to_string()];
    out.extend(args.iter().map(|s| s.to_string()));
    out
}

fn builtin_commands(kind: Kind, ext: &str, file: &str) -> Vec<(String, Vec<String>)> {
    match kind {
        Kind::Pdf => vec![
            (
                "pdftotext -layout".into(),
                words("pdftotext", &["-layout", "--", file, "-"]),
            ),
            (
                "mutool draw -F txt".into(),
                words("mutool", &["draw", "-F", "txt", "--", file]),
            ),
        ],
        Kind::Archive => {
            if matches!(ext, "zip" | "jar") {
                vec![
                    ("unzip -Z1".into(), words("unzip", &["-Z1", "--", file])),
                    ("bsdtar -tf".into(), words("bsdtar", &["-tf", file])),
                ]
            } else {
                vec![
                    ("tar -tf".into(), words("tar", &["-tf", file])),
                    ("bsdtar -tf".into(), words("bsdtar", &["-tf", file])),
                ]
            }
        }
        Kind::Office => {
            let mut list = vec![(
                "pandoc".into(),
                words("pandoc", &["--to=plain", "--", file]),
            )];
            let legacy = match ext {
                "doc" | "rtf" => Some(("catdoc", vec!["catdoc", "--", file])),
                "xls" => Some(("xls2csv", vec!["xls2csv", file])),
                "ppt" => Some(("catppt", vec!["catppt", file])),
                _ => None,
            };
            if let Some((name, argv)) = legacy {
                list.push((name.into(), argv.into_iter().map(String::from).collect()));
            }
            list
        }
        Kind::Image | Kind::Binary => {
            vec![("file".into(), words("file", &["-b", "--", file]))]
        }
        _ => Vec::new(),
    }
}

const HOST_OFFICE_SCRIPT: &str = r#"set -eu
tmp=$(mktemp -d "${TMPDIR:-/tmp}/robotou-office.XXXXXX")
cleanup() {
    status=$?
    trap - EXIT HUP INT TERM
    rm -rf "$tmp" || :
    exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir "$tmp/out" "$tmp/profile"
input=$1
name=${input##*/}
pdf=$tmp/out/${name%.*}.pdf
for office in soffice libreoffice; do
    command -v "$office" >/dev/null 2>&1 || continue
    "$office" --headless --nologo --nodefault --nofirststartwizard --norestore --safe-mode \
        "-env:UserInstallation=file://$tmp/profile" --convert-to pdf --outdir "$tmp/out" "$input" >/dev/null 2>&1 || continue
    [ -f "$pdf" ] || continue
    if command -v pdftotext >/dev/null 2>&1; then
        if pdftotext -layout -- "$pdf" -; then
            exit 0
        else
            exit $?
        fi
    fi
    if command -v mutool >/dev/null 2>&1; then
        if mutool draw -F txt -- "$pdf"; then
            exit 0
        else
            exit $?
        fi
    fi
    exit 69
done
exit 127
"#;

fn host_libreoffice(source: &Source, limits: &Limits<'_>) -> Result<Option<Preview>, RunError> {
    if source.host_windows {
        return Ok(None);
    }
    let argv = vec![
        "/bin/sh".into(),
        "-c".into(),
        HOST_OFFICE_SCRIPT.into(),
        "robotou-office".into(),
        source.tool_path.clone(),
    ];
    match run_tool(&source.primary, &argv, &source.cwd, limits) {
        Ok((text, truncated)) => Ok(Some(Preview {
            text,
            tool: t!("LibreOffice → PDF text"),
            html: false,
            converted_here: false,
            truncated,
        })),
        Err(RunError::Missing) => Ok(None),
        Err(error) => Err(error),
    }
}

fn libreoffice(
    spawn: &Spawn,
    file: &Path,
    limits: &Limits<'_>,
) -> Result<Option<Preview>, RunError> {
    limits.check()?;
    let dir = tempfile::Builder::new()
        .prefix("robotou-office-")
        .tempdir()
        .map_err(|e| RunError::Failed(e.to_string()))?;
    let profile = dir.path().join("profile");
    let profile = Url::from_directory_path(&profile)
        .map_err(|_| RunError::Failed(t!("cannot name the LibreOffice profile")))?;
    let outdir = dir.path().to_string_lossy().into_owned();
    let file_text = file.to_string_lossy().into_owned();
    let mut programs = Vec::new();
    #[cfg(target_os = "macos")]
    programs.push("/Applications/LibreOffice.app/Contents/MacOS/soffice".into());
    #[cfg(windows)]
    {
        for base in [
            std::env::var_os("PROGRAMFILES"),
            std::env::var_os("PROGRAMFILES(X86)"),
        ]
        .into_iter()
        .flatten()
        {
            programs.push(
                PathBuf::from(base)
                    .join("LibreOffice/program/soffice.exe")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    programs.extend(["soffice".to_string(), "libreoffice".to_string()]);
    let mut found = false;
    let mut failure = None;
    for program in programs {
        let argv = vec![
            program,
            "--headless".into(),
            "--nologo".into(),
            "--nodefault".into(),
            "--nofirststartwizard".into(),
            "--norestore".into(),
            "--safe-mode".into(),
            format!("-env:UserInstallation={profile}"),
            "--convert-to".into(),
            "pdf".into(),
            "--outdir".into(),
            outdir.clone(),
            file_text.clone(),
        ];
        match run_tool(spawn, &argv, dir.path(), limits) {
            Ok(_) => found = true,
            Err(RunError::Missing) => continue,
            Err(RunError::Failed(why)) => {
                failure = Some(why);
                continue;
            }
            Err(error) => return Err(error),
        }
        let pdf = dir
            .path()
            .join(file.file_name().unwrap_or_default())
            .with_extension("pdf");
        if !pdf.is_file() {
            failure = Some(t!("LibreOffice did not create its PDF output"));
            continue;
        }
        let pdf_text = pdf.to_string_lossy().into_owned();
        for (tool, argv) in builtin_commands(Kind::Pdf, "pdf", &pdf_text) {
            match run_tool(spawn, &argv, dir.path(), limits) {
                Ok((text, truncated)) => {
                    return Ok(Some(Preview {
                        text,
                        tool: format!("LibreOffice → {tool}"),
                        html: false,
                        converted_here: false,
                        truncated,
                    }));
                }
                Err(RunError::Missing) => {}
                Err(RunError::Failed(why)) => failure = Some(format!("{tool}: {why}")),
                Err(error) => return Err(error),
            }
        }
    }
    if found {
        Err(RunError::Failed(failure.unwrap_or_else(|| {
            t!("LibreOffice converted the file, but no PDF text tool was found")
        })))
    } else if let Some(failure) = failure {
        Err(RunError::Failed(failure))
    } else {
        Ok(None)
    }
}

fn no_tool(kind: Kind) -> String {
    match kind {
        Kind::Pdf => {
            t!("No PDF text tool was found. Install poppler (pdftotext) or MuPDF (mutool).")
        }
        Kind::Office => {
            t!("No Office text tool was found. Install LibreOffice, pandoc, or catdoc.")
        }
        Kind::Archive => t!("No archive listing tool was found. Install unzip or tar/libarchive."),
        Kind::Image => t!("No image metadata tool was found. Install the file utility."),
        _ => t!("No tool was found to describe this file. Install the file utility."),
    }
}

fn stopped(error: RunError) -> Result<Preview, String> {
    Err(match error {
        RunError::Cancelled => t!("preview stopped"),
        RunError::TimedOut => t!("preview stopped after the 60 second limit"),
        RunError::Missing => t!("preview tool was not found"),
        RunError::Failed(why) => why,
    })
}

fn wait_for_read(
    path: PathBuf,
    read: impl FnOnce() -> io::Result<Vec<u8>> + Send + 'static,
    limits: &Limits<'_>,
) -> Result<Vec<u8>, String> {
    let (tx, rx) = mpsc::sync_channel(0);
    std::thread::spawn(move || {
        let _ = tx.send(read());
    });
    loop {
        limits
            .check()
            .map_err(|error| stopped(error).unwrap_err())?;
        match rx.recv_timeout(POLL) {
            Ok(Ok(bytes)) => return Ok(bytes),
            Ok(Err(error)) => {
                return Err(t!(
                    "cannot read {path}: {e}",
                    path = path.display(),
                    e = error
                ))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(t!(
                    "cannot read {path}: the read stopped",
                    path = path.display()
                ))
            }
        }
    }
}

fn read_source(source: &Source, limit: u64, limits: &Limits<'_>) -> Result<Vec<u8>, String> {
    let read = Arc::clone(&source.read);
    wait_for_read(source.path.clone(), move || read(limit), limits)
}

fn read_image_header(source: &Source, limits: &Limits<'_>) -> Result<Vec<u8>, String> {
    if source.remote {
        return read_source(source, IMAGE_HEADER_LIMIT, limits);
    }
    let path = source.path.clone();
    wait_for_read(
        source.path.clone(),
        move || {
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take(IMAGE_HEADER_LIMIT)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        },
        limits,
    )
}

fn fetched_copy(
    source: &Source,
    bytes: &[u8],
    limits: &Limits<'_>,
) -> Result<(tempfile::TempDir, PathBuf), String> {
    limits
        .check()
        .map_err(|error| stopped(error).unwrap_err())?;
    let dir = tempfile::Builder::new()
        .prefix("robotou-preview-")
        .tempdir()
        .map_err(|e| t!("cannot make a temporary folder: {e}", e))?;
    let copy = dir.path().join(source.path.file_name().unwrap_or_default());
    std::fs::write(&copy, bytes).map_err(|e| e.to_string())?;
    Ok((dir, copy))
}

pub(super) fn convert(
    source: &Source,
    settings: &Settings,
    cancel: &AtomicBool,
) -> Result<Preview, String> {
    let limits = Limits::new(cancel);
    convert_with_limits(source, settings, &limits)
}

fn convert_with_limits(
    source: &Source,
    settings: &Settings,
    limits: &Limits<'_>,
) -> Result<Preview, String> {
    let ext = extension(&source.path);
    let rule = settings.rule(&source.path);
    let mut failure = None;
    if let Some(rule) = rule {
        match run_tool(
            &source.primary,
            &command(rule, &source.tool_path),
            &source.cwd,
            limits,
        ) {
            Ok((text, truncated)) => {
                return Ok(Preview {
                    text,
                    tool: rule.command.first().cloned().unwrap_or_default(),
                    html: rule.html,
                    converted_here: false,
                    truncated,
                });
            }
            Err(RunError::Missing) => {}
            Err(RunError::Failed(why)) => failure = Some(why),
            Err(error) => return stopped(error),
        }
    }

    let extension_kind = kind_from_extension(&source.path);
    let need_initial_bytes = extension_kind.is_none()
        || matches!(extension_kind, Some(Kind::Html | Kind::Image))
        || (source.remote && rule.is_some());
    let mut bytes = if need_initial_bytes {
        match if extension_kind == Some(Kind::Image) {
            read_image_header(source, limits)
        } else {
            read_source(source, FILE_LIMIT, limits)
        } {
            Ok(bytes) => bytes,
            Err(_) if extension_kind == Some(Kind::Image) => Vec::new(),
            Err(error) => return Err(error),
        }
    } else {
        Vec::new()
    };

    let mut local_copy = None;
    if let Some(rule) = rule.filter(|_| source.remote) {
        if bytes.is_empty() {
            bytes = read_source(source, FILE_LIMIT, limits)?;
        }
        let (dir, copy) = fetched_copy(source, &bytes, limits)?;
        let copy_text = copy.to_string_lossy().into_owned();
        match run_tool(
            &source.local,
            &command(rule, &copy_text),
            dir.path(),
            limits,
        ) {
            Ok((text, truncated)) => {
                return Ok(Preview {
                    text,
                    tool: rule.command.first().cloned().unwrap_or_default(),
                    html: rule.html,
                    converted_here: true,
                    truncated,
                });
            }
            Err(RunError::Missing) => {}
            Err(RunError::Failed(why)) => failure = Some(why),
            Err(error) => return stopped(error),
        }
        local_copy = Some((dir, copy));
    }

    let detected = extension_kind.unwrap_or_else(|| detect(&source.path, &bytes));
    match detected {
        Kind::Html => {
            let (text, truncated) = limited_text(&bytes);
            return Ok(Preview {
                text,
                tool: t!("robotou HTML renderer"),
                html: true,
                converted_here: source.remote,
                truncated,
            });
        }
        Kind::Text => {
            let (text, truncated) = limited_text(&bytes);
            return Ok(Preview {
                text,
                tool: t!("plain text"),
                html: false,
                converted_here: source.remote,
                truncated,
            });
        }
        Kind::Image if image_size(&bytes).is_some() => {
            let (width, height) = image_size(&bytes).unwrap_or_default();
            return Ok(Preview {
                text: t!(
                    "{kind}\n{width} × {height} pixels\n{bytes} bytes",
                    kind = image_name(&bytes, &ext),
                    width,
                    height,
                    bytes = source.size.unwrap_or(bytes.len() as u64)
                ),
                tool: t!("robotou image header"),
                html: false,
                converted_here: source.remote,
                truncated: false,
            });
        }
        _ => {}
    }

    if detected == Kind::Office {
        let office = if source.remote {
            host_libreoffice(source, limits)
        } else {
            libreoffice(&source.primary, &source.path, limits)
        };
        match office {
            Ok(Some(preview)) => return Ok(preview),
            Ok(None) => {}
            Err(RunError::Missing) => {}
            Err(RunError::Failed(why)) => failure = Some(why),
            Err(error) => return stopped(error),
        }
    }

    let commands = builtin_commands(detected, &ext, &source.tool_path);
    for (tool, argv) in &commands {
        match run_tool(&source.primary, argv, &source.cwd, limits) {
            Ok((mut text, truncated)) => {
                if detected == Kind::Binary {
                    text.push_str("\n\n");
                    text.push_str(&hex(&bytes));
                } else if detected == Kind::Image {
                    if let Some(size) = source
                        .size
                        .or((!bytes.is_empty()).then_some(bytes.len() as u64))
                    {
                        text.push('\n');
                        text.push_str(&t!("{bytes} bytes", bytes = size));
                    }
                }
                return Ok(Preview {
                    text,
                    tool: tool.clone(),
                    html: false,
                    converted_here: false,
                    truncated,
                });
            }
            Err(RunError::Missing) => {}
            Err(RunError::Failed(why)) => failure = Some(format!("{tool}: {why}")),
            Err(error) => return stopped(error),
        }
    }

    if source.remote && !commands.is_empty() {
        if bytes.is_empty() || (detected != Kind::Image && local_copy.is_none()) {
            bytes = read_source(source, FILE_LIMIT, limits)?;
        }
        let (dir, copy) = match local_copy {
            Some(copy) => copy,
            None => fetched_copy(source, &bytes, limits)?,
        };
        if detected == Kind::Office {
            match libreoffice(&source.local, &copy, limits) {
                Ok(Some(mut preview)) => {
                    preview.converted_here = true;
                    return Ok(preview);
                }
                Ok(None) | Err(RunError::Missing) => {}
                Err(RunError::Failed(why)) => failure = Some(why),
                Err(error) => return stopped(error),
            }
        }
        let copy_text = copy.to_string_lossy().into_owned();
        for (tool, argv) in builtin_commands(detected, &ext, &copy_text) {
            match run_tool(&source.local, &argv, dir.path(), limits) {
                Ok((mut text, truncated)) => {
                    if detected == Kind::Binary {
                        text.push_str("\n\n");
                        text.push_str(&hex(&bytes));
                    } else if detected == Kind::Image {
                        if let Some(size) = source
                            .size
                            .or((!bytes.is_empty()).then_some(bytes.len() as u64))
                        {
                            text.push('\n');
                            text.push_str(&t!("{bytes} bytes", bytes = size));
                        }
                    }
                    return Ok(Preview {
                        text,
                        tool,
                        html: false,
                        converted_here: true,
                        truncated,
                    });
                }
                Err(RunError::Missing) => {}
                Err(RunError::Failed(why)) => failure = Some(why),
                Err(error) => return stopped(error),
            }
        }
    }

    if detected == Kind::Binary {
        return Ok(Preview {
            text: hex(&bytes),
            tool: t!("robotou hex preview"),
            html: false,
            converted_here: source.remote,
            truncated: false,
        });
    }
    Err(failure.unwrap_or_else(|| no_tool(detected)))
}

struct ChildProcess(std::process::Child);

impl Process for ChildProcess {
    fn ended(&mut self) -> io::Result<bool> {
        self.0.try_wait().map(|status| status.is_some())
    }

    fn exit(&mut self) -> io::Result<Option<ProcessExit>> {
        self.0.try_wait().map(|status| {
            status.map(|status| ProcessExit {
                code: status.code().and_then(|code| u32::try_from(code).ok()),
                error: (!status.success()).then(|| status.to_string()),
            })
        })
    }

    fn kill(&mut self) {
        #[cfg(unix)]
        {
            let pid = self.0.id().to_string();
            let _ = Command::new("/bin/kill")
                .args(["-KILL", &format!("-{pid}")])
                .status();
        }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &self.0.id().to_string()])
                .status();
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn direct_spawner(search_path: Option<OsString>) -> Spawn {
    Arc::new(move |argv, cwd| {
        let Some(program) = argv.first() else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty command"));
        };
        let mut command = Command::new(program);
        command
            .args(&argv[1..])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(path) = &search_path {
            command.env("PATH", path);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn()?;
        Ok(Started {
            stdout: Box::new(
                child
                    .stdout
                    .take()
                    .ok_or_else(|| io::Error::other("no stdout"))?,
            ),
            stdin: Box::new(
                child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("no stdin"))?,
            ),
            stderr: child
                .stderr
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
            process: Box::new(ChildProcess(child)),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::hosts::remote_source;
    use std::fs;

    #[cfg(unix)]
    fn tool(dir: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(path, permissions).unwrap();
    }

    #[cfg(unix)]
    fn path_with_system_tools(dir: &Path) -> OsString {
        let mut paths = vec![dir.to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        std::env::join_paths(paths).unwrap()
    }

    #[cfg(unix)]
    fn host_office_command(tools: &Path, temp: &Path, input: &Path) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", HOST_OFFICE_SCRIPT, "robotou-office"])
            .arg(input)
            .env("PATH", path_with_system_tools(tools))
            .env("TMPDIR", temp);
        command
    }

    #[cfg(unix)]
    fn assert_host_office_temp_removed(temp: &Path) {
        let left = fs::read_dir(temp)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert!(
            left.is_empty(),
            "host office temporary files remain: {left:?}"
        );
    }

    #[cfg(unix)]
    fn host_office_fixture(pdf_converter: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("temp");
        fs::create_dir(&temp).unwrap();
        tool(
            dir.path(),
            "soffice",
            "while [ \"$1\" != --outdir ]; do shift; done; out=$2; shift 2; file=$1; name=${file##*/}; touch \"$out/${name%.*}.pdf\"",
        );
        tool(dir.path(), "pdftotext", pdf_converter);
        let input = dir.path().join("report.odt");
        fs::write(&input, b"PK\x03\x04").unwrap();
        (dir, temp, input)
    }

    #[cfg(unix)]
    #[test]
    fn fake_pdf_tool_is_chosen_and_strange_names_are_one_argument() {
        let dir = tempfile::tempdir().unwrap();
        tool(dir.path(), "pdftotext", "printf 'PDF:%s' \"$3\"");
        let path = dir.path().join("-$ weird ' name.pdf");
        fs::write(&path, b"%PDF-1.4\n").unwrap();
        let spawn = direct_spawner(Some(dir.path().as_os_str().to_os_string()));
        let source = Source::local(path.clone(), spawn);
        let preview = convert(&source, &Settings::default(), &AtomicBool::new(false)).unwrap();
        assert!(preview.text.contains(path.to_string_lossy().as_ref()));
        assert_eq!(preview.tool, "pdftotext -layout");
    }

    #[cfg(unix)]
    #[test]
    fn custom_html_runs_before_builtins_and_escapes_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        tool(dir.path(), "mine", "printf '\x1b[31m<h1>own</h1>\x1b[0m'");
        let path = dir.path().join("x.pdf");
        fs::write(&path, b"%PDF-1.4\n").unwrap();
        let source = Source::local(
            path,
            direct_spawner(Some(dir.path().as_os_str().to_os_string())),
        );
        let settings =
            Settings::from_toml("[preview.pdf]\ncommand=['mine','{file}']\nhtml=true\n").unwrap();
        let preview = convert(&source, &settings, &AtomicBool::new(false)).unwrap();
        assert_eq!(preview.text, "<h1>own</h1>");
        assert!(preview.html);
    }

    #[cfg(unix)]
    #[test]
    fn too_much_output_is_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        tool(
            dir.path(),
            "pdftotext",
            "while :; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n'; done",
        );
        let path = dir.path().join("x.pdf");
        fs::write(&path, b"%PDF-1.4\n").unwrap();
        let source = Source::local(
            path,
            direct_spawner(Some(dir.path().as_os_str().to_os_string())),
        );
        let preview = convert(&source, &Settings::default(), &AtomicBool::new(false)).unwrap();
        assert!(preview.truncated);
        assert!(preview.text.len() <= TEXT_LIMIT);
    }

    #[cfg(unix)]
    #[test]
    fn a_silent_failed_tool_uses_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        tool(dir.path(), "pdftotext", "exit 1");
        tool(dir.path(), "mutool", "printf second");
        let path = dir.path().join("x.pdf");
        fs::write(&path, b"%PDF-1.4\n").unwrap();
        let source = Source::local(
            path,
            direct_spawner(Some(dir.path().as_os_str().to_os_string())),
        );
        let preview = convert(&source, &Settings::default(), &AtomicBool::new(false)).unwrap();
        assert_eq!(preview.tool, "mutool draw -F txt");
        assert_eq!(preview.text, "second");
    }

    #[cfg(unix)]
    #[test]
    fn libreoffice_output_keeps_all_dots_in_the_name() {
        let dir = tempfile::tempdir().unwrap();
        tool(
            dir.path(),
            "soffice",
            "while [ \"$1\" != --outdir ]; do shift; done; out=$2; shift 2; file=$1; name=${file##*/}; touch \"$out/${name%.*}.pdf\"",
        );
        tool(dir.path(), "pdftotext", "printf office-text");
        let path = dir.path().join("report.v1.odt");
        fs::write(&path, b"PK\x03\x04").unwrap();
        let source = Source::local(
            path,
            direct_spawner(Some(path_with_system_tools(dir.path()))),
        );
        let preview = convert(&source, &Settings::default(), &AtomicBool::new(false)).unwrap();
        assert_eq!(preview.text, "office-text");
        assert!(preview.tool.starts_with("LibreOffice"));
    }

    #[cfg(unix)]
    #[test]
    fn host_libreoffice_is_tried_before_pandoc() {
        let dir = tempfile::tempdir().unwrap();
        tool(
            dir.path(),
            "soffice",
            "while [ \"$1\" != --outdir ]; do shift; done; out=$2; shift 2; file=$1; name=${file##*/}; touch \"$out/${name%.*}.pdf\"",
        );
        tool(dir.path(), "pdftotext", "printf host-office");
        tool(dir.path(), "pandoc", "printf wrong");
        let mut source = remote_source(
            PathBuf::from("copy.odt"),
            "/host/report.v1.odt".into(),
            direct_spawner(Some(path_with_system_tools(dir.path()))),
            direct_spawner(Some(dir.path().as_os_str().to_os_string())),
            Arc::new(|_| Ok(b"PK\x03\x04".to_vec())),
        );
        source.cwd = dir.path().to_path_buf();
        let preview = convert(&source, &Settings::default(), &AtomicBool::new(false)).unwrap();
        assert_eq!(preview.text, "host-office");
        assert!(!preview.converted_here);
    }

    #[cfg(unix)]
    #[test]
    fn host_office_script_removes_its_folder_after_success() {
        let (dir, temp, input) = host_office_fixture("printf office-text");

        let output = host_office_command(dir.path(), &temp, &input)
            .output()
            .unwrap();

        assert!(output.status.success(), "{:?}", output.status);
        assert_eq!(output.stdout, b"office-text");
        assert_host_office_temp_removed(&temp);
    }

    #[cfg(unix)]
    #[test]
    fn host_office_script_removes_its_folder_after_converter_failure() {
        let (dir, temp, input) = host_office_fixture("exit 23");

        let status = host_office_command(dir.path(), &temp, &input)
            .status()
            .unwrap();

        assert_eq!(status.code(), Some(23));
        assert_host_office_temp_removed(&temp);
    }

    #[cfg(unix)]
    #[test]
    fn host_office_script_removes_its_folder_after_a_signal() {
        use std::os::unix::process::CommandExt;

        let (dir, temp, input) = host_office_fixture(
            "printf started > \"$ROBOTOU_TEST_STARTED\"; while :; do sleep 1; done",
        );
        let started = dir.path().join("started");
        let mut command = host_office_command(dir.path(), &temp, &input);
        command
            .env("ROBOTOU_TEST_STARTED", &started)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = command.spawn().unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while !started.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started.exists());
        assert!(fs::read_dir(&temp).unwrap().next().is_some());

        let status = Command::new("/bin/kill")
            .args(["-TERM", "--", &format!("-{}", child.id())])
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!child.wait().unwrap().success());
        assert_host_office_temp_removed(&temp);
    }

    #[cfg(unix)]
    #[test]
    fn a_remote_custom_converter_is_retried_here_before_builtins() {
        let host = tempfile::tempdir().unwrap();
        let here = tempfile::tempdir().unwrap();
        tool(here.path(), "mine", "printf custom-here");
        tool(here.path(), "pdftotext", "printf builtin-here");
        let source = remote_source(
            PathBuf::from("copy.pdf"),
            "/host/copy.pdf".into(),
            direct_spawner(Some(host.path().as_os_str().to_os_string())),
            direct_spawner(Some(here.path().as_os_str().to_os_string())),
            Arc::new(|_| Ok(b"%PDF-1.4\n".to_vec())),
        );
        let settings = Settings::from_toml("[preview.pdf]\ncommand=['mine','{file}']").unwrap();
        let preview = convert(&source, &settings, &AtomicBool::new(false)).unwrap();
        assert_eq!(preview.text, "custom-here");
        assert!(preview.converted_here);
    }

    #[test]
    fn plain_text_uses_the_same_eight_mib_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.txt");
        fs::write(&path, vec![b'x'; 9_000_000]).unwrap();
        let preview = convert(
            &Source::local(path, direct_spawner(None)),
            &Settings::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(preview.text.len(), TEXT_LIMIT);
        assert!(preview.truncated);
    }

    #[cfg(unix)]
    #[test]
    fn image_reads_are_bounded_before_the_metadata_tool() {
        let dir = tempfile::tempdir().unwrap();
        tool(
            dir.path(),
            "file",
            "printf 'TIFF image data, width=2, height=2'",
        );
        let (seen, limit) = mpsc::channel();
        let mut source = remote_source(
            PathBuf::from("large.tiff"),
            "/host/large.tiff".into(),
            direct_spawner(Some(dir.path().as_os_str().to_os_string())),
            direct_spawner(Some(dir.path().as_os_str().to_os_string())),
            Arc::new(move |requested| {
                seen.send(requested).unwrap();
                Err(io::Error::new(io::ErrorKind::FileTooLarge, "large"))
            }),
        );
        source.cwd = dir.path().to_path_buf();
        let preview = convert(&source, &Settings::default(), &AtomicBool::new(false)).unwrap();
        assert_eq!(limit.recv().unwrap(), IMAGE_HEADER_LIMIT);
        assert!(preview.text.contains("width=2, height=2"));
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_image_headers_fall_back_to_file() {
        let dir = tempfile::tempdir().unwrap();
        tool(
            dir.path(),
            "file",
            "printf 'TIFF image data, width=2, height=2'",
        );
        let path = dir.path().join("small.tiff");
        fs::write(&path, b"II*\0not-enough-for-size").unwrap();
        let preview = convert(
            &Source::local(
                path,
                direct_spawner(Some(dir.path().as_os_str().to_os_string())),
            ),
            &Settings::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(preview.text.contains("width=2, height=2"));
        assert_eq!(preview.tool, "file");
    }

    #[test]
    fn the_deadline_also_covers_a_blocked_file_read() {
        let source = remote_source(
            PathBuf::from("copy.dat"),
            "/host/copy.dat".into(),
            direct_spawner(None),
            direct_spawner(None),
            Arc::new(|_| {
                std::thread::sleep(Duration::from_millis(250));
                Ok(b"late".to_vec())
            }),
        );
        let cancel = AtomicBool::new(false);
        let limits = Limits::for_test(&cancel, Duration::from_millis(60));
        let start = Instant::now();
        let error = convert_with_limits(&source, &Settings::default(), &limits).unwrap_err();
        assert!(error.contains("60 second limit"));
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[cfg(unix)]
    #[test]
    fn one_deadline_covers_tool_fallbacks() {
        let dir = tempfile::tempdir().unwrap();
        tool(dir.path(), "pdftotext", "sleep 0.12; exit 1");
        tool(dir.path(), "mutool", "sleep 0.12; printf late");
        let path = dir.path().join("x.pdf");
        fs::write(&path, b"%PDF-1.4\n").unwrap();
        let source = Source::local(
            path,
            direct_spawner(Some(path_with_system_tools(dir.path()))),
        );
        let cancel = AtomicBool::new(false);
        let limits = Limits::for_test(&cancel, Duration::from_millis(180));
        let error = convert_with_limits(&source, &Settings::default(), &limits).unwrap_err();
        assert!(error.contains("60 second limit"));
    }

    #[test]
    fn real_libreoffice_and_pdftotext_work_when_installed() {
        if Command::new("soffice").arg("--version").output().is_err()
            || Command::new("pdftotext").arg("-v").output().is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let source_text = dir.path().join("source.txt");
        fs::write(&source_text, "hello from office\n").unwrap();
        let profile = Url::from_directory_path(dir.path().join("make-profile")).unwrap();
        let status = Command::new("soffice")
            .args([
                "--headless",
                &format!("-env:UserInstallation={profile}"),
                "--convert-to",
                "odt",
                "--outdir",
                dir.path().to_str().unwrap(),
                source_text.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let document = dir.path().join("source.odt");
        assert!(document.is_file());
        let preview = convert(
            &Source::local(document, direct_spawner(None)),
            &Settings::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(preview.tool.starts_with("LibreOffice → pdftotext"));
        assert!(preview.text.contains("hello from office"));
    }

    #[test]
    fn no_pdf_tool_names_the_packages_that_provide_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.pdf");
        fs::write(&path, b"%PDF-1.4\n").unwrap();
        // Not an empty PATH: Windows also looks in the PATH of this process.
        let source = Source::local(
            path,
            Arc::new(|_, _| Err(io::Error::from(io::ErrorKind::NotFound))),
        );
        let error = convert(&source, &Settings::default(), &AtomicBool::new(false)).unwrap_err();
        assert!(
            error.contains("poppler") && error.contains("MuPDF"),
            "{error}"
        );
    }
}

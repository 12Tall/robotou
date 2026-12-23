//! `robotou update`: replaces this binary with the latest stable release (or an explicit preview) for this
//! platform. The download is checked against
//! the SHA-256 digest GitHub lists for it, and the new binary must run (`--version`) before it
//! takes the old one's place. At start, a release build also looks for a newer one once a day and
//! says so (or, with `[update] auto = true`, installs it for the next start).
//!
//! A build knows its commit from `ROBOTOU_COMMIT`, which the release workflow sets; a local build
//! has none and is only replaced with `robotou update --force`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use robotou_core::t;
use semver::Version;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Where releases come from.
const REPO: &str = "12Tall/robotou";

/// The commit this binary was built from, when a release workflow built it.
pub const BUILD_COMMIT: Option<&str> = option_env!("ROBOTOU_COMMIT");

// Preview packages have no stable build commit. Keep local builds protected even
// when their Cargo version happens to match a published preview.
fn preview_build() -> bool {
    option_env!("ROBOTOU_PREVIEW") == Some("1")
}

/// How often the start-up check asks GitHub.
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// The release target of this platform, the one in the asset names; `None` where no binary is
/// published.
pub fn target() -> Option<&'static str> {
    match (
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "musl"),
    ) {
        ("linux", "x86_64", false) => Some("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64", false) => Some("aarch64-unknown-linux-gnu"),
        ("linux", "x86_64", true) => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64", true) => Some("aarch64-unknown-linux-musl"),
        ("macos", "x86_64", _) => Some("x86_64-apple-darwin"),
        ("macos", "aarch64", _) => Some("aarch64-apple-darwin"),
        ("windows", "x86_64", _) => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

/// The newest published build for a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The commit it was built from.
    pub commit: String,
    pub asset: String,
    pub url: String,
    /// Hex SHA-256 of the asset.
    pub sha256: String,
    /// When it was published, `YYYY-MM-DD`, when GitHub says.
    pub date: Option<String>,
}

impl Release {
    pub fn short(&self) -> &str {
        &self.commit[..self.commit.len().min(7)]
    }

    /// Whether it is the build running now.
    pub fn is_current(&self) -> bool {
        BUILD_COMMIT.is_some_and(|built| built == self.commit)
    }
}

fn stable_tag(json: &Value) -> Result<&str> {
    let tag = json["tag_name"].as_str().unwrap_or_default();
    let mut parts = tag.strip_prefix('v').unwrap_or_default().split('.');
    if json["draft"] == true
        || json["prerelease"] == true
        || !(0..3).all(|_| {
            parts
                .next()
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        })
        || parts.next().is_some()
    {
        bail!(t!("unreadable answer from GitHub"));
    }
    Ok(tag)
}

fn commit_sha(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn asset_name(target: &str) -> String {
    let extension = if target.contains("-windows-") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("robotou-{target}.{extension}")
}

/// Both channels pin the download URL to a validated tag, repository and target.
fn parse_asset(json: &Value, tag: &str, target: &str) -> Result<Release> {
    let commit =
        commit_sha(&json["target_commitish"]).context(t!("the release names no commit"))?;
    let name = asset_name(target);
    let asset = json["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["name"] == name)
        .with_context(|| t!("the release has no build for {target}", target))?;
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|d| d.len() == 64 && d.chars().all(|c| c.is_ascii_hexdigit()))
        .context(t!("the release lists no SHA-256 for its download"))?;
    let url = format!("https://github.com/{REPO}/releases/download/{tag}/{name}");
    if asset["browser_download_url"] != url {
        bail!(t!("the release lists no download link"));
    }
    let date = json["published_at"]
        .as_str()
        .or_else(|| json["created_at"].as_str())
        .and_then(|d| d.get(..10))
        .filter(|d| d.chars().all(|c| c.is_ascii_digit() || c == '-'))
        .map(str::to_string);
    Ok(Release {
        commit: commit.to_ascii_lowercase(),
        asset: name,
        url,
        sha256: sha256.to_ascii_lowercase(),
        date,
    })
}

/// The changes between two builds: the titles of the commits, newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    pub titles: Vec<String>,
    /// How many commits there are; more than `titles` when GitHub lists only some.
    pub total: usize,
}

/// Reads GitHub's comparison of two commits (`/compare/{from}...{to}`).
pub fn parse_changes(json: &Value) -> Result<Changes> {
    let commits = json["commits"]
        .as_array()
        .context(t!("unreadable answer from GitHub"))?;
    let titles: Vec<String> = commits
        .iter()
        .rev()
        .filter_map(|c| c["commit"]["message"].as_str())
        .filter_map(|m| m.lines().next())
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    let total = json["total_commits"]
        .as_u64()
        .map_or(titles.len(), |n| n as usize)
        .max(titles.len());
    Ok(Changes { titles, total })
}

/// What changed from commit `from` to commit `to`, by GitHub.
pub fn changes(from: &str, to: &str) -> Result<Changes> {
    let url = format!("https://api.github.com/repos/{REPO}/compare/{from}...{to}");
    let json: Value = agent()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .with_context(|| t!("cannot reach {url}", url))?
        .body_mut()
        .read_json()
        .context(t!("unreadable answer from GitHub"))?;
    parse_changes(&json)
}

/// The newest build and, when this one is a release build behind it, what changed since.
#[derive(Debug, Clone)]
pub struct Available {
    pub release: Release,
    pub changes: Option<Changes>,
}

/// Asks GitHub for the newest build and the changes since this one (those are left out when they
/// cannot be had).
pub fn available() -> Result<Available, String> {
    let release = latest().map_err(|e| format!("{e:#}"))?;
    let changes = match BUILD_COMMIT {
        Some(built) if !release.is_current() => changes(built, &release.commit)
            .map_err(|e| tracing::info!("update changes: {e:#}"))
            .ok(),
        _ => None,
    };
    Ok(Available { release, changes })
}

/// The short commit of this build, or "a local build".
pub fn this_build() -> String {
    match BUILD_COMMIT {
        Some(commit) => commit[..commit.len().min(7)].to_string(),
        None => t!("a local build"),
    }
}

/// The file that keeps the build that ran last, for telling what is new after an update.
fn last_build_path() -> Option<PathBuf> {
    robotou_core::config::data_dir().map(|d| d.join("last-build"))
}

/// Records `current` as the build that runs, in `file`; returns the build that ran before when it
/// was another one (none the first time).
pub fn note_build(file: &Path, current: &str) -> Option<String> {
    let before = std::fs::read_to_string(file)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if before.as_deref() != Some(current) {
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(file, current);
    }
    before.filter(|b| b != current)
}

/// After an update: what changed since the build that ran before, fetched on a thread. `None`
/// when this build ran last time too, or on its first start, or for a local build.
pub fn whats_new_in_background() -> Option<std::sync::mpsc::Receiver<(String, Changes)>> {
    let current = BUILD_COMMIT?;
    let before = note_build(&last_build_path()?, current)?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("robotou-whats-new".into())
        .spawn(move || match changes(&before, current) {
            Ok(changes) => {
                let _ = tx.send((before, changes));
            }
            Err(err) => tracing::info!("what's new: {err:#}"),
        })
        .ok()?;
    Some(rx)
}

fn agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(300)))
            .user_agent(format!("robotou/{}", env!("CARGO_PKG_VERSION")))
            .build(),
    )
}

/// Asks GitHub for the latest stable release of this platform.
pub fn latest() -> Result<Release> {
    latest_for(target().context(t!("no robotou build is published for this platform"))?)
}

fn release_json(path: &str) -> Result<Value> {
    let url = format!("https://api.github.com/repos/{REPO}/{path}");
    agent()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .with_context(|| t!("cannot reach {url}", url))?
        .body_mut()
        .read_json()
        .context(t!("unreadable answer from GitHub"))
}

/// A release created from an existing tag can name a branch as its target.
/// Resolve the immutable tag, never the current tip of that branch.
fn resolve_release(
    mut json: Value,
    tag: &str,
    target: &str,
    get: impl Fn(&str) -> Result<Value>,
) -> Result<Release> {
    if commit_sha(&json["target_commitish"]).is_none() {
        let commit = get(&format!("commits/{tag}"))?;
        json["target_commitish"] = commit["sha"].clone();
    }
    parse_asset(&json, tag, target)
}

fn latest_with(target: &str, get: impl Fn(&str) -> Result<Value>) -> Result<Release> {
    let json = get("releases/latest")?;
    let tag = stable_tag(&json)?.to_owned();
    resolve_release(json, &tag, target, get)
}

/// GitHub's latest endpoint omits previews. Ignore drafts, stable releases and
/// other platforms. Never fall back to a different asset after validation fails.
fn preview_with(target: &str, get: impl Fn(&str) -> Result<Value>) -> Result<(Version, Release)> {
    let name = asset_name(target);
    // Bound both the size of each response and the number of API requests.
    let mut best: Option<(Version, Value)> = None;
    for page in 1..=10 {
        let json = get(&format!("releases?per_page=20&page={page}"))?;
        let entries = json
            .as_array()
            .context(t!("unreadable answer from GitHub"))?;
        let candidate = entries
            .iter()
            .filter_map(|entry| {
                if entry["draft"] != false || entry["prerelease"] != true {
                    return None;
                }
                let tag = entry["tag_name"].as_str()?;
                let version = Version::parse(tag.strip_prefix('v')?).ok()?;
                if version.pre.is_empty()
                    || !version.build.is_empty()
                    || !entry["assets"]
                        .as_array()?
                        .iter()
                        .any(|asset| asset["name"] == name)
                {
                    return None;
                }
                Some((version, entry))
            })
            .max_by(|a, b| a.0.cmp(&b.0));
        if let Some((version, entry)) = candidate {
            if best.as_ref().is_none_or(|(v, _)| version > *v) {
                best = Some((version, entry.clone()));
            }
        }
        if entries.len() < 20 {
            break;
        }
    }
    let (version, entry) = best.with_context(|| t!("no published preview for {target}", target))?;
    let release = resolve_release(entry, &format!("v{version}"), target, get)?;
    Ok((version, release))
}

/// Shared by local updates and remote server installation.
pub fn latest_for(target: &str) -> Result<Release> {
    latest_with(target, release_json)
}

/// What `robotou update` printed, line by line, as it went.
pub type Say<'a> = &'a mut dyn FnMut(&str);

/// `robotou update`: installs the latest stable release unless it is the one running
/// (or, without `force`, unless this is a local build). With `check`, only says what it would do.
pub fn run(check: bool, force: bool, preview: bool, say: Say) -> Result<()> {
    if preview {
        let target = target().context(t!("no robotou build is published for this platform"))?;
        let (version, release) = preview_with(target, release_json)?;
        let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
        say(&t!(
            "preview v{version} ({commit}), running v{current}",
            version,
            commit = release.short(),
            current
        ));
        if !force && (release.is_current() || version <= current) {
            say(&t!("no newer preview available"));
            return Ok(());
        }
        if !force && BUILD_COMMIT.is_none() && !preview_build() {
            say(&t!(
                "local build: use robotou update --preview --force to replace it"
            ));
            return Ok(());
        }
        if check {
            say(if force {
                "robotou update --preview --force"
            } else {
                "robotou update --preview"
            });
            return Ok(());
        }
        return install_here(&release, say);
    }
    let release = latest()?;
    let current = BUILD_COMMIT.map(|c| &c[..c.len().min(7)]);
    match current {
        Some(_) if release.is_current() && !force => {
            say(&t!(
                "robotou is up to date ({release})",
                release = release.short()
            ));
            if let (false, Ok(exe)) = (check, std::env::current_exe()) {
                ensure_on_path(&exe, say);
            }
            return Ok(());
        }
        None if preview_build() && !force => {
            say(&t!("preview build: use robotou update --preview to update or robotou update --force for stable"));
            return Ok(());
        }
        None if !force => {
            say(&format!(
                "this robotou was built locally, not by a release; the latest stable release is {}. \
                 robotou update --force installs it over this one",
                release.short()
            ));
            return Ok(());
        }
        _ => {}
    }
    if check {
        let this = this_build();
        say(&t!(
            "a newer robotou is available: {release} (this is {this}); robotou update installs it",
            release = release.short(),
            this
        ));
        if let Some(date) = &release.date {
            say(&t!("published {date}", date));
        }
        if let Some(built) = BUILD_COMMIT {
            if let Ok(changes) = changes(built, &release.commit) {
                say(&t!(
                    "{count} change(s) since this build:",
                    count = changes.total
                ));
                for title in &changes.titles {
                    say(&format!("  • {title}"));
                }
            }
        }
        return Ok(());
    }
    install_here(&release, say)
}

fn notify_running(say: Say) {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    if crate::instance::enabled() && crate::instance::notify_install() {
        say(&t!("The running workspace will restart when ready."));
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    let _ = say;
}

fn install_here(release: &Release, say: Say) -> Result<()> {
    let exe = std::env::current_exe().context(t!("cannot tell where this robotou is"))?;
    say(&format!(
        "downloading {} ({})…",
        release.asset,
        release.short()
    ));
    install(release, &exe)?;
    notify_running(say);
    say(&t!(
        "updated {exe} to {release}",
        exe = exe.display(),
        release = release.short()
    ));
    ensure_on_path(&exe, say);
    Ok(())
}

/// Marks the line robotou adds to a startup file, so it is added once (`install.sh` uses it too).
const PATH_MARKER: &str = "# robotou: on PATH";

/// Puts the folder of `exe` on PATH for new shells when it is not there yet, as the install
/// scripts do: a marked line in the shell's startup file, or on Windows the user PATH.
/// `ROBOTOU_NO_MODIFY_PATH=1` leaves things alone.
fn ensure_on_path(exe: &Path, say: Say) {
    let Some(dir) = exe.parent() else {
        return;
    };
    let on_path =
        std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d == dir));
    if on_path {
        return;
    }
    if std::env::var("ROBOTOU_NO_MODIFY_PATH").is_ok_and(|v| v == "1") {
        say(&t!(
            "note: {dir} is not on your PATH (ROBOTOU_NO_MODIFY_PATH=1)",
            dir = dir.display()
        ));
        return;
    }
    match add_to_path(dir) {
        Ok(Some(place)) => say(&t!(
            "added {dir} to PATH in {place}; open a new terminal to use it",
            dir = dir.display(),
            place
        )),
        Ok(None) => {}
        Err(e) => say(&t!(
            "note: {dir} is not on your PATH and could not be added: {e}",
            dir = dir.display(),
            e = format!("{e:#}")
        )),
    }
}

#[cfg(windows)]
fn add_to_path(dir: &Path) -> Result<Option<String>> {
    // The user PATH in the registry, as install.ps1 sets it; PowerShell does the registry work.
    let script =
        "$d = $env:ROBOTOU_DIR; $p = [Environment]::GetEnvironmentVariable('Path', 'User'); \
         if (-not (($p -split ';') -contains $d)) { [Environment]::SetEnvironmentVariable('Path', \
         ($(if ($p) { \"$p;\" } else { '' }) + $d), 'User'); 'added' }";
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("ROBOTOU_DIR", dir)
        .output()
        .context(t!("cannot run powershell"))?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let added = String::from_utf8_lossy(&out.stdout).contains("added");
    Ok(added.then(|| t!("your user PATH")))
}

#[cfg(not(windows))]
fn add_to_path(dir: &Path) -> Result<Option<String>> {
    let home = std::env::var_os("HOME").context(t!("HOME is not set"))?;
    let shell = std::env::var("SHELL").unwrap_or_default();
    let (rc, line) = path_line(Path::new(&home), &shell, dir);
    if add_line_once(&rc, &line, dir)? {
        Ok(Some(rc.display().to_string()))
    } else {
        Ok(None)
    }
}

/// The startup file for `shell` (a path such as `/bin/zsh`) under `home`, and the line that puts
/// `dir` on PATH there.
#[cfg_attr(windows, allow(dead_code))]
fn path_line(home: &Path, shell: &str, dir: &Path) -> (PathBuf, String) {
    let dir = dir.display();
    let export = format!("export PATH=\"{dir}:$PATH\" {PATH_MARKER}");
    match shell.rsplit('/').next().unwrap_or("") {
        "zsh" => (home.join(".zshrc"), export),
        "bash" => (home.join(".bashrc"), export),
        "fish" => (
            home.join(".config/fish/conf.d/robotou.fish"),
            format!("fish_add_path -g \"{dir}\" {PATH_MARKER}"),
        ),
        _ => (home.join(".profile"), export),
    }
}

/// Appends `line` to `rc` unless a marked line for `dir` is there already. Returns whether it
/// was added.
#[cfg_attr(windows, allow(dead_code))]
fn add_line_once(rc: &Path, line: &str, dir: &Path) -> Result<bool> {
    let text = std::fs::read_to_string(rc).unwrap_or_default();
    let dir = dir.display().to_string();
    if text
        .lines()
        .any(|l| l.contains(PATH_MARKER) && l.contains(&dir))
    {
        return Ok(false);
    }
    if let Some(parent) = rc.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| t!("cannot create {parent}", parent = parent.display()))?;
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(rc)
        .with_context(|| t!("cannot write {rc}", rc = rc.display()))?;
    writeln!(file, "\n{line}").with_context(|| t!("cannot write {rc}", rc = rc.display()))?;
    Ok(true)
}

/// Most a download may be.
const DOWNLOAD_LIMIT: u64 = 200 * 1024 * 1024;

/// Downloads `release` and checks it against its SHA-256.
/// [`download`], telling `on` the bytes read so far and the size when known; `on` returning
/// false stops it.
fn download_with(
    release: &Release,
    on: &mut dyn FnMut(u64, Option<u64>) -> bool,
) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut response = agent()
        .get(&release.url)
        .call()
        .with_context(|| t!("cannot download {url}", url = release.url))?;
    let total = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let mut reader = response.body_mut().as_reader();
    let mut bytes = Vec::with_capacity(total.unwrap_or(0).min(DOWNLOAD_LIMIT) as usize);
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut chunk)
            .context(t!("the download broke off"))?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..n]);
        if bytes.len() as u64 > DOWNLOAD_LIMIT {
            bail!(t!("the download broke off"));
        }
        if !on(bytes.len() as u64, total) {
            bail!(t!("stopped"));
        }
    }
    verify(&bytes, &release.sha256)?;
    Ok(bytes)
}

/// Unpacks the downloaded `bytes` of `release` in `work`, with `tar`.
fn unpack(asset: &str, bytes: &[u8], work: &Path) -> Result<()> {
    let archive = work.join(asset);
    std::fs::write(&archive, bytes)?;
    // tar unpacks both: GNU/BSD tar the .tar.gz, and Windows' own tar (bsdtar) the .zip.
    let status = Command::new("tar")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(work)
        .status()
        .context(t!("cannot run tar to unpack the download"))?;
    if !status.success() {
        bail!(t!("tar could not unpack {asset}", asset));
    }
    Ok(())
}

/// The robotou binary of `release` (a build for another platform, such as a host's), checked
/// against the release's SHA-256, and the hex SHA-256 of the binary itself.
/// `on` is told how far the download is (see [`download_with`]).
pub fn binary_for_host_with(
    release: &Release,
    on: &mut dyn FnMut(u64, Option<u64>) -> bool,
) -> Result<(Vec<u8>, String)> {
    let bytes = download_with(release, on)?;
    binary_in_archive(&release.asset, &bytes)
}

/// The robotou binary in the release archive `asset` (its bytes), and its hex SHA-256.
fn binary_in_archive(asset: &str, bytes: &[u8]) -> Result<(Vec<u8>, String)> {
    let binary = if asset.ends_with(".zip") {
        // A Windows host's build: read here, since tar on Linux may not read a zip.
        exe_in_zip(bytes, "robotou.exe")?
    } else {
        let work = tempfile::Builder::new()
            .prefix("robotou-host-")
            .tempdir()
            .context(t!("cannot make a temporary folder"))?;
        unpack(asset, bytes, work.path())?;
        let file = find(work.path(), "robotou")
            .with_context(|| t!("no {name} in the download", name = "robotou"))?;
        std::fs::read(&file)?
    };
    let digest = hex(&Sha256::digest(&binary));
    Ok((binary, digest))
}

/// The file `name` (in any folder) of the zip archive `bytes`.
fn exe_in_zip(bytes: &[u8], name: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .context(t!("cannot read the zip archive"))?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let path = entry.name()?.replace('\\', "/");
        if path.rsplit('/').next() == Some(name) {
            let mut binary = Vec::new();
            entry.read_to_end(&mut binary)?;
            return Ok(binary);
        }
    }
    bail!(t!("no {name} in the download", name))
}

/// Downloads `release`, checks it, and puts its binary in place of `exe`.
pub fn install(release: &Release, exe: &Path) -> Result<()> {
    install_with(release, exe, &mut |_, _| true)
}

/// [`install`], telling `on` how far the download is (see [`download_with`]).
pub fn install_with(
    release: &Release,
    exe: &Path,
    on: &mut dyn FnMut(u64, Option<u64>) -> bool,
) -> Result<()> {
    let bytes = download_with(release, on)?;
    install_archive(&release.asset, &bytes, exe)
}

/// Unpacks the release archive `asset` (its bytes), checks that its robotou runs here, and puts
/// it in place of `exe`.
fn install_archive(asset: &str, bytes: &[u8], exe: &Path) -> Result<()> {
    let dir = exe.parent().context(t!("the binary has no folder"))?;
    // Swapping only the executable invalidates the enclosing app's signature.
    #[cfg(target_os = "macos")]
    if dir.ends_with("Contents/MacOS") && dir.join("../Info.plist").is_file() {
        bail!(t!(
            "Replace Robotou.app with the new app bundle to update it."
        ));
    }
    // Unpacked next to the binary, so the final rename stays on one file system.
    let work = tempfile::Builder::new()
        .prefix(".robotou-update-")
        .tempdir_in(dir)
        .with_context(|| t!("cannot write in {dir} (is it yours?)", dir = dir.display()))?;
    unpack(asset, bytes, work.path())?;
    let name = exe_name();
    let fresh = find(work.path(), name).with_context(|| t!("no {name} in the download", name))?;
    let output = Command::new(&fresh)
        .arg("--version")
        .output()
        .context(t!("the downloaded robotou does not run here"))?;
    if !output.status.success() || !output.stdout.starts_with(b"robotou ") {
        bail!(t!(
            "the downloaded robotou does not run here; nothing was changed"
        ));
    }
    replace(exe, &fresh)
}

/// The SHA-256 that a `SHA256SUMS` file (as `sha256sum` writes it) lists for the file `name`.
pub fn listed_sum(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (sum, file) = line.trim().split_once(char::is_whitespace)?;
        let file = file.trim_start();
        let file = file.strip_prefix('*').unwrap_or(file);
        (file == name && sum.len() == 64 && sum.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| sum.to_ascii_lowercase())
    })
}

/// Reads a release archive copied here, checking it against the `SHA256SUMS` beside it when
/// there is one (`say` tells which); its file name and bytes.
fn read_copied(archive: &Path, say: Say) -> Result<(String, Vec<u8>)> {
    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !name.starts_with("robotou-") || !(name.ends_with(".tar.gz") || name.ends_with(".zip")) {
        bail!(t!(
            "{name} is not a robotou release archive (robotou-<target>.tar.gz or .zip)",
            name
        ));
    }
    let bytes = std::fs::read(archive)
        .with_context(|| t!("cannot read {path}", path = archive.display()))?;
    let sums = archive.with_file_name("SHA256SUMS");
    match std::fs::read_to_string(&sums) {
        Ok(text) => {
            let expected = listed_sum(&text, &name).with_context(|| {
                t!(
                    "{sums} does not list {name}; nothing was changed",
                    sums = sums.display(),
                    name
                )
            })?;
            verify(&bytes, &expected)?;
            say(&t!(
                "checked {name} against {sums}",
                name,
                sums = sums.display()
            ));
        }
        Err(_) => say(&t!(
            "no SHA256SUMS beside {name}, so it is not checked against the release's sums",
            name
        )),
    }
    Ok((name, bytes))
}

/// The robotou binary for a host whose build is `target`, from a release archive copied here
/// (see [`read_copied`]), and its hex SHA-256.
pub fn binary_from_copy(archive: &Path, target: &str, say: Say) -> Result<(Vec<u8>, String)> {
    let (name, bytes) = read_copied(archive, say)?;
    if !name.contains(target) {
        bail!(t!(
            "{name} is not the build this host needs: robotou-{target}",
            name,
            target
        ));
    }
    binary_in_archive(&name, &bytes)
}

/// `robotou update --from <archive>`: installs a release archive copied from elsewhere, with no
/// internet. With the release's `SHA256SUMS` beside it, the archive must match it; the new
/// binary must run before it takes this one's place. With `check`, only checks it.
pub fn install_from(archive: &Path, exe: &Path, check: bool, say: Say) -> Result<()> {
    let (name, bytes) = read_copied(archive, say)?;
    if check {
        return Ok(());
    }
    install_archive(&name, &bytes, exe)?;
    notify_running(say);
    say(&t!("updated {exe} from {name}", exe = exe.display(), name));
    Ok(())
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "robotou.exe"
    } else {
        "robotou"
    }
}

/// The file called `name` in `dir` or one folder down (the archive has one folder).
fn find(dir: &Path, name: &str) -> Option<PathBuf> {
    let direct = dir.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join(name))
        .find(|path| path.is_file())
}

/// Puts `fresh` where `exe` is. On Unix the rename replaces the file in one step, and the
/// running process keeps the old one open. Windows does not let a running program's file be
/// replaced, but it can be renamed: it moves aside to `robotou.exe.old`, removed at the next
/// start.
fn replace(exe: &Path, fresh: &Path) -> Result<()> {
    let staged = exe.with_extension("new");
    std::fs::copy(fresh, &staged)
        .with_context(|| t!("cannot write {staged}", staged = staged.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    {
        let old = old_path(exe);
        let _ = std::fs::remove_file(&old);
        std::fs::rename(exe, &old)
            .with_context(|| t!("cannot move {exe} aside", exe = exe.display()))?;
    }
    if let Err(err) = std::fs::rename(&staged, exe) {
        #[cfg(windows)]
        let _ = std::fs::rename(old_path(exe), exe);
        let _ = std::fs::remove_file(&staged);
        return Err(err).with_context(|| t!("cannot replace {exe}", exe = exe.display()));
    }
    Ok(())
}

#[cfg(windows)]
fn old_path(exe: &Path) -> PathBuf {
    exe.with_extension("exe.old")
}

/// Removes what an update on Windows left: the binary it replaced.
pub fn clean_up() {
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(old_path(&exe));
    }
}

/// Refuses `bytes` unless their SHA-256 is `expected` (hex).
fn verify(bytes: &[u8], expected: &str) -> Result<()> {
    let got = hex(&Sha256::digest(bytes));
    if got != expected {
        bail!(t!("the download does not match its SHA-256 (got {got}, expected {expected}); nothing was changed", got, expected));
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `[update]` of `config.toml`: `check` (default true) looks for a newer build once a day at
/// start; `auto` (default false) also installs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateSettings {
    pub check: bool,
    pub auto: bool,
    /// After connecting to a host whose robotou server is older than the newest build.
    pub server: ServerUpdates,
}

/// `[update] server`: what happens to a host's robotou server older than the newest build, once
/// connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerUpdates {
    /// The confirm box offers the upgrade (the default): nothing is downloaded unasked.
    Ask,
    /// Upgraded without asking when it runs no terminals (`true`); else offered.
    Always,
    /// Left alone (`false`).
    Never,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        UpdateSettings {
            check: true,
            auto: false,
            server: ServerUpdates::Ask,
        }
    }
}

pub fn settings_from_toml(text: &str) -> Result<UpdateSettings, String> {
    let table: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut settings = UpdateSettings::default();
    let Some(update) = table.get("update") else {
        return Ok(settings);
    };
    let update = update
        .as_table()
        .ok_or_else(|| t!("[update] must be a table"))?;
    for (key, value) in update {
        if key == "server" {
            settings.server = match (value.as_bool(), value.as_str()) {
                (Some(true), _) | (_, Some("always")) => ServerUpdates::Always,
                (Some(false), _) | (_, Some("never")) => ServerUpdates::Never,
                (_, Some("ask")) => ServerUpdates::Ask,
                _ => return Err(t!("[update] server must be ask, always or never")),
            };
            continue;
        }
        let on = value
            .as_bool()
            .ok_or_else(|| t!("[update] {key} must be true or false", key))?;
        match key.as_str() {
            "check" => settings.check = on,
            "auto" => settings.auto = on,
            _ => {
                return Err(t!(
                    "[update] has no setting {key} (check, auto, server)",
                    key
                ))
            }
        }
    }
    Ok(settings)
}

/// The file that records when the start-up check last asked GitHub.
fn stamp_path() -> Option<PathBuf> {
    robotou_core::config::data_dir().map(|d| d.join("update-check"))
}

/// Whether the start-up check is due: a release build, checks on, and none in the last day.
fn due(settings: UpdateSettings) -> bool {
    if BUILD_COMMIT.is_none() || target().is_none() || !(settings.check || settings.auto) {
        return false;
    }
    let Some(stamp) = stamp_path() else {
        return false;
    };
    let last = std::fs::metadata(&stamp).and_then(|m| m.modified()).ok();
    last.is_none_or(|t| SystemTime::now().duration_since(t).unwrap_or_default() >= CHECK_EVERY)
}

/// The start-up check, on a thread of its own: the message to show when there is a newer build
/// (or it was installed), or `None`. Never blocks the start.
pub fn check_in_background(
    settings: UpdateSettings,
) -> Option<std::sync::mpsc::Receiver<(String, bool)>> {
    if !due(settings) {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("robotou-update".into())
        .spawn(move || {
            if let Some(stamp) = stamp_path() {
                if let Some(dir) = stamp.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::write(&stamp, b"");
            }
            let release = match latest() {
                Ok(release) if !release.is_current() => release,
                Ok(_) => return,
                Err(err) => {
                    tracing::info!("update check: {err:#}");
                    return;
                }
            };
            let mut installed = false;
            let message = if settings.auto {
                match std::env::current_exe()
                    .map_err(anyhow::Error::from)
                    .and_then(|exe| install(&release, &exe))
                {
                    Ok(()) => {
                        installed = true;
                        t!("robotou was updated to {release}; preparing to restart", release = release.short())
                    },
                    Err(err) => t!(
                        "update to {release} failed: {err}",
                        release = release.short(),
                        err = format!("{err:#}")
                    ),
                }
            } else {
                t!(
                    "a newer robotou is available ({release}): Help › Check for updates shows what changed",
                    release = release.short()
                )
            };
            let _ = tx.send((message, installed));
        })
        .ok()?;
    Some(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn native_preview_uses_the_published_archive() {
        #[cfg(target_os = "macos")]
        let expected = format!("{}-apple-darwin", std::env::consts::ARCH);
        #[cfg(windows)]
        let expected = "x86_64-pc-windows-msvc".to_owned();
        let target = target().unwrap();
        assert_eq!(target, expected);
        let suffix = if cfg!(windows) { "zip" } else { "tar.gz" };
        let name = format!("robotou-{target}.{suffix}");
        let tag = "v0.10.0-preview.1";
        let mut entry = preview(tag);
        entry["assets"][0]["name"] = json!(name);
        entry["assets"][0]["browser_download_url"] = json!(format!(
            "https://github.com/12Tall/robotou/releases/download/{tag}/{name}"
        ));
        let (_, release) = preview_with(target, |_| Ok(json!([entry]))).unwrap();
        assert_eq!(release.asset, name);
    }

    /// The Windows build is read from its zip here, whatever tar this machine has.
    #[test]
    fn a_windows_build_is_read_from_its_zip() {
        use std::io::Write;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("robotou/README.md", options).unwrap();
            zip.write_all(b"readme").unwrap();
            zip.start_file("robotou/robotou.exe", options).unwrap();
            zip.write_all(&b"MZ binary ".repeat(100)).unwrap();
            zip.finish().unwrap();
        }
        let bytes = buf.into_inner();
        assert_eq!(
            exe_in_zip(&bytes, "robotou.exe").unwrap(),
            b"MZ binary ".repeat(100)
        );
        assert!(exe_in_zip(&bytes, "robotou").is_err());
        assert!(exe_in_zip(b"not a zip", "robotou.exe").is_err());
    }

    /// The real stable release for a host: downloaded, checked and unpacked.
    #[test]
    #[ignore = "downloads the latest stable release from GitHub"]
    fn the_stable_release_for_a_linux_host_comes_unpacked_and_checked() {
        let release = latest_for("x86_64-unknown-linux-gnu").unwrap();
        let (binary, digest) = binary_for_host_with(&release, &mut |_, _| true).unwrap();
        assert!(binary.starts_with(b"\x7fELF"), "an ELF binary");
        assert_eq!(digest, hex(&Sha256::digest(&binary)));
    }
    use serde_json::json;

    #[test]
    fn the_path_line_goes_to_the_shells_startup_file_once() {
        let home = crate::test_temp::dir("path");
        let dir = Path::new("/opt/robo bin");
        let (rc, line) = path_line(&home, "/usr/bin/zsh", dir);
        assert_eq!(rc, home.join(".zshrc"));
        assert_eq!(
            line,
            "export PATH=\"/opt/robo bin:$PATH\" # robotou: on PATH"
        );
        assert_eq!(path_line(&home, "/bin/bash", dir).0, home.join(".bashrc"));
        assert_eq!(path_line(&home, "", dir).0, home.join(".profile"));
        let (fish, fish_line) = path_line(&home, "/usr/bin/fish", dir);
        assert!(fish.ends_with("conf.d/robotou.fish"));
        assert!(fish_line.starts_with("fish_add_path -g \"/opt/robo bin\""));

        assert!(
            add_line_once(&fish, &fish_line, dir).unwrap(),
            "made with its folders"
        );
        assert!(add_line_once(&rc, &line, dir).unwrap());
        assert!(!add_line_once(&rc, &line, dir).unwrap(), "not twice");
        let text = std::fs::read_to_string(&rc).unwrap();
        assert_eq!(text.matches(PATH_MARKER).count(), 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    fn parse_release(json: &Value, target: &str) -> Result<Release> {
        parse_asset(json, stable_tag(json)?, target)
    }

    fn answer() -> Value {
        json!({
            "tag_name": "v0.1.0",
            "draft": false,
            "prerelease": false,
            "target_commitish": "7248187dc0a4f7d3f675cfb92ade424bbe4f161e",
            "assets": [
                {
                    "name": "robotou-x86_64-pc-windows-msvc.zip",
                    "digest": format!("sha256:{}", "a".repeat(64)),
                    "browser_download_url": "https://github.com/12Tall/robotou/releases/download/v0.1.0/robotou-x86_64-pc-windows-msvc.zip"
                },
                {
                    "name": "robotou-x86_64-unknown-linux-gnu.tar.gz",
                    "digest": format!("sha256:{}", "B".repeat(64)),
                    "browser_download_url": "https://github.com/12Tall/robotou/releases/download/v0.1.0/robotou-x86_64-unknown-linux-gnu.tar.gz"
                }
            ]
        })
    }

    #[test]
    fn preview_selection_pins_the_tag_and_compares_numeric_versions_across_pages() {
        let linux = "x86_64-unknown-linux-gnu";
        let mut later = preview("v0.10.0-linux.10");
        later["target_commitish"] = json!("main");
        let (version, release) = preview_with(linux, |path| match path {
            "releases?per_page=20&page=1" => Ok(json!(vec![preview("v0.10.0-linux.9"); 20])),
            "releases?per_page=20&page=2" => Ok(json!([later, preview("v0.9.0-linux.20")])),
            "commits/v0.10.0-linux.10" => Ok(json!({"sha": "a".repeat(40)})),
            _ => panic!("unexpected request: {path}"),
        })
        .unwrap();
        assert_eq!(version.to_string(), "0.10.0-linux.10");
        assert_eq!(release.short(), "aaaaaaa");
        assert_eq!(release.sha256, "b".repeat(64));
    }

    fn preview(tag: &str) -> Value {
        let mut entry = answer();
        entry["tag_name"] = json!(tag);
        entry["prerelease"] = json!(true);
        for asset in entry["assets"].as_array_mut().unwrap() {
            let url = asset["browser_download_url"].as_str().unwrap();
            asset["browser_download_url"] = json!(url.replace("v0.1.0", tag));
        }
        entry
    }

    #[test]
    fn previews_skip_drafts_stable_malformed_tags_and_missing_platforms() {
        let mut draft = preview("v3.0.0-linux.1");
        draft["draft"] = json!(true);
        let mut other = preview("v2.0.0-linux.1");
        other["assets"].as_array_mut().unwrap().pop();
        let mut unmarked = preview("v1.0.0-linux.2");
        unmarked["prerelease"] = json!(false);
        let skipped = json!([
            draft,
            other,
            unmarked,
            answer(),
            preview("v1.1.1"),
            preview("v1.0.0-a/b")
        ]);
        let linux = "x86_64-unknown-linux-gnu";
        assert!(preview_with(linux, |_| Ok(skipped.clone())).is_err());
        let mut entries = skipped;
        entries
            .as_array_mut()
            .unwrap()
            .push(preview("v0.10.0-linux.1"));
        let (version, _) = preview_with(linux, |_| Ok(entries.clone())).unwrap();
        assert_eq!(version.to_string(), "0.10.0-linux.1");
    }

    #[test]
    fn a_bad_preview_asset_stops_the_update() {
        for field in ["digest", "browser_download_url"] {
            let mut invalid = preview("v0.10.0-linux.2");
            invalid["assets"][1][field] = json!("wrong");
            assert!(preview_with("x86_64-unknown-linux-gnu", |_| {
                Ok(json!([invalid, preview("v0.10.0-linux.1")]))
            })
            .is_err());
        }
    }

    #[test]
    fn stable_updates_resolve_the_tag_not_a_moving_branch() {
        let release = latest_with("x86_64-pc-windows-msvc", |path| match path {
            "releases/latest" => {
                let mut data = answer();
                data["target_commitish"] = json!("main");
                Ok(data)
            }
            "commits/v0.1.0" => Ok(json!({ "sha": "a".repeat(40) })),
            _ => panic!("unexpected request: {path}"),
        })
        .unwrap();
        assert_eq!(release.short(), "aaaaaaa");
        assert_eq!(release.asset, "robotou-x86_64-pc-windows-msvc.zip");
    }

    #[test]
    fn unstable_or_mismatched_assets_are_not_installed() {
        for (field, value) in [
            ("tag_name", json!("nightly")),
            ("tag_name", json!("v0.1.0-rc1")),
            ("tag_name", json!("v0.1.1")),
            ("prerelease", json!(true)),
            ("draft", json!(true)),
        ] {
            let mut data = answer();
            data[field] = value;
            assert!(parse_release(&data, "x86_64-unknown-linux-gnu").is_err());
        }
    }

    #[test]
    fn the_release_gives_this_targets_download_and_digest() {
        let release = parse_release(&answer(), "x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(release.asset, "robotou-x86_64-unknown-linux-gnu.tar.gz");
        assert_eq!(release.sha256, "b".repeat(64));
        assert_eq!(release.short(), "7248187");
        let err = parse_release(&answer(), "riscv64gc-unknown-linux-gnu").unwrap_err();
        assert!(err.to_string().contains("no build for"), "{err}");
        assert_eq!(release.date, None);
        let mut dated = answer();
        dated["published_at"] = json!("2026-12-10T03:04:05Z");
        let release = parse_release(&dated, "x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(release.date.as_deref(), Some("2026-12-10"));
    }

    /// A SHA256SUMS line as sha256sum writes it, in text or binary mode.
    #[test]
    fn sums_files_list_their_files() {
        let a = "a".repeat(64);
        let text = format!(
            "{a}  robotou-x.tar.gz\n{}  *robotou-y.zip\n",
            "B".repeat(64)
        );
        assert_eq!(listed_sum(&text, "robotou-x.tar.gz"), Some(a));
        assert_eq!(listed_sum(&text, "robotou-y.zip"), Some("b".repeat(64)));
        assert_eq!(listed_sum(&text, "robotou-z.zip"), None);
        assert_eq!(
            listed_sum("short  robotou-x.tar.gz", "robotou-x.tar.gz"),
            None
        );
    }

    /// A copied archive whose name or sum is wrong changes nothing; a right one gives the host
    /// its binary.
    #[cfg(unix)]
    #[test]
    fn a_copied_archive_is_checked_before_anything_changes() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("robotou");
        std::fs::write(&exe, b"old").unwrap();
        let folder = dir.path().join("robotou-x86_64-unknown-linux-musl");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("robotou"), b"#!/bin/sh\necho robotou 9\n").unwrap();
        let archive = dir.path().join("robotou-x86_64-unknown-linux-musl.tar.gz");
        let status = Command::new("tar")
            .arg("czf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .arg("robotou-x86_64-unknown-linux-musl")
            .status()
            .unwrap();
        assert!(status.success());
        let bytes = std::fs::read(&archive).unwrap();
        let mut said = Vec::new();

        // Not a release archive by name.
        let other = dir.path().join("something.tar.gz");
        std::fs::write(&other, &bytes).unwrap();
        let err = install_from(&other, &exe, false, &mut |l| said.push(l.to_string())).unwrap_err();
        assert!(
            err.to_string().contains("not a robotou release archive"),
            "{err}"
        );

        // Listed with another sum.
        let sums = dir.path().join("SHA256SUMS");
        std::fs::write(
            &sums,
            format!(
                "{}  robotou-x86_64-unknown-linux-musl.tar.gz\n",
                "0".repeat(64)
            ),
        )
        .unwrap();
        let err =
            install_from(&archive, &exe, false, &mut |l| said.push(l.to_string())).unwrap_err();
        assert!(err.to_string().contains("nothing was changed"), "{err}");
        // Not listed at all.
        std::fs::write(&sums, "").unwrap();
        let err =
            install_from(&archive, &exe, false, &mut |l| said.push(l.to_string())).unwrap_err();
        assert!(err.to_string().contains("does not list"), "{err}");
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");

        // Listed right: a host of that target gets its binary; another target does not.
        std::fs::write(
            &sums,
            format!(
                "{}  robotou-x86_64-unknown-linux-musl.tar.gz\n",
                hex(&Sha256::digest(&bytes))
            ),
        )
        .unwrap();
        let (binary, digest) = binary_from_copy(&archive, "x86_64-unknown-linux-musl", &mut |l| {
            said.push(l.to_string())
        })
        .unwrap();
        assert!(binary.starts_with(b"#!/bin/sh"));
        assert_eq!(digest, hex(&Sha256::digest(&binary)));
        assert!(said
            .iter()
            .any(|l| l.starts_with("checked robotou-x86_64-unknown-linux-musl.tar.gz")));
        let err =
            binary_from_copy(&archive, "aarch64-unknown-linux-musl", &mut |_| {}).unwrap_err();
        assert!(
            err.to_string().contains("not the build this host needs"),
            "{err}"
        );
    }

    /// GitHub lists the oldest commit first; the box shows the newest first, by title.
    #[test]
    fn the_changes_are_commit_titles_newest_first() {
        let json = json!({
            "total_commits": 3,
            "commits": [
                {"commit": {"message": "One confirm box asks before risky actions (#277)\n\nbody"}},
                {"commit": {"message": "Long work shows its progress (#278)"}},
            ]
        });
        let changes = parse_changes(&json).unwrap();
        assert_eq!(
            changes.titles,
            vec![
                "Long work shows its progress (#278)".to_string(),
                "One confirm box asks before risky actions (#277)".to_string(),
            ]
        );
        assert_eq!(changes.total, 3);
        assert!(parse_changes(&json!({"message": "Not Found"})).is_err());
    }

    /// The build that ran last is told once, when another one starts.
    #[test]
    fn the_build_before_is_told_once_after_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data/last-build");
        assert_eq!(note_build(&file, "aaa"), None);
        assert_eq!(note_build(&file, "aaa"), None);
        assert_eq!(note_build(&file, "bbb"), Some("aaa".to_string()));
        assert_eq!(note_build(&file, "bbb"), None);
    }

    #[test]
    fn a_release_without_a_digest_or_from_elsewhere_is_refused() {
        let mut json = answer();
        json["assets"][1]["digest"] = Value::Null;
        assert!(parse_release(&json, "x86_64-unknown-linux-gnu").is_err());
        let mut json = answer();
        json["assets"][1]["browser_download_url"] = json!("https://example.com/robotou.tar.gz");
        assert!(parse_release(&json, "x86_64-unknown-linux-gnu").is_err());
        let mut json = answer();
        json["target_commitish"] = json!("main");
        assert!(parse_release(&json, "x86_64-unknown-linux-gnu").is_err());
    }

    #[test]
    fn update_settings_default_to_checking_and_are_validated() {
        assert_eq!(settings_from_toml("").unwrap(), UpdateSettings::default());
        assert_eq!(
            settings_from_toml("[update]\ncheck = false\nauto = true\n").unwrap(),
            UpdateSettings {
                check: false,
                auto: true,
                server: ServerUpdates::Ask
            }
        );
        let server = |text: &str| settings_from_toml(&format!("[update]\nserver = {text}\n"));
        assert_eq!(server("true").unwrap().server, ServerUpdates::Always);
        assert_eq!(server("\"always\"").unwrap().server, ServerUpdates::Always);
        assert_eq!(server("false").unwrap().server, ServerUpdates::Never);
        assert_eq!(server("\"never\"").unwrap().server, ServerUpdates::Never);
        assert_eq!(server("\"ask\"").unwrap().server, ServerUpdates::Ask);
        assert!(server("\"sometimes\"").is_err());
        assert!(settings_from_toml("[update]\nauto = \"yes\"\n").is_err());
        assert!(settings_from_toml("[update]\nnightly = true\n").is_err());
    }

    #[test]
    fn a_download_must_match_its_digest() {
        let sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(verify(b"hello", sha).is_ok());
        let err = verify(b"hellO", sha).unwrap_err().to_string();
        assert!(err.contains("nothing was changed"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn the_new_binary_takes_the_old_ones_place() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("robotou");
        std::fs::write(&exe, "old").unwrap();
        let fresh = dir.path().join("fresh");
        std::fs::write(&fresh, "#!/bin/sh\necho robotou 9.9.9\n").unwrap();
        replace(&exe, &fresh).unwrap();
        assert!(std::fs::read_to_string(&exe)
            .unwrap()
            .contains("robotou 9.9.9"));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&exe).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(!exe.with_extension("new").exists());
    }
}

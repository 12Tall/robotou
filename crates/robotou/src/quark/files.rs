//! Paths in the client drive are independent of workspace roots and SSH paths.
//! Only this layer resolves user-visible names to cloud ids.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(crate) const PREFIX: &str = "quark:/";
pub(super) const MAX_DOCUMENT: usize = 2 * 1024 * 1024;

pub(super) fn resolve(
    drive: &dyn Drive,
    path: &str,
    stop: &AtomicBool,
) -> Result<(Folder, Option<Entry>)> {
    let relative = path.strip_prefix(PREFIX).ok_or(Error::Protocol)?;
    let mut folder = Folder::new();
    if relative.is_empty() {
        return Ok((folder, None));
    }
    let mut parts = relative
        .strip_suffix('/')
        .unwrap_or(relative)
        .split('/')
        .peekable();
    let end = Instant::now() + Duration::from_secs(90);
    while let Some(name) = parts.next() {
        if !drive::normal_name(name) || folder.len() >= drive::MAX_DEPTH {
            return Err(Error::Protocol);
        }
        let parent = folder.last().map_or("0", |p| p.0.as_str());
        let mut matches = drive
            .browse(parent, stop, end)?
            .into_iter()
            .filter(|e| e.name == name);
        let entry = matches.next().ok_or(Error::Changed)?;
        if matches.next().is_some() || folder.iter().any(|(id, _)| *id == entry.id) {
            return Err(Error::Changed);
        }
        if !entry.dir {
            if parts.peek().is_some() || path.ends_with('/') {
                return Err(Error::Changed);
            }
            return Ok((folder, Some(entry)));
        }
        folder.push((entry.id, entry.name));
    }
    Ok((folder, None))
}

fn bytes(drive: &dyn Drive, entry: &Entry, stop: &AtomicBool) -> Result<Vec<u8>> {
    if entry.dir || entry.size > MAX_DOCUMENT as u64 {
        return Err(Error::Limit);
    }
    let staged = drive::stage(drive, entry.clone(), stop)?;
    std::fs::read(staged.source).map_err(|_| Error::Local)
}

pub(super) fn text(drive: &dyn Drive, entry: &Entry, stop: &AtomicBool) -> Result<String> {
    String::from_utf8(bytes(drive, entry, stop)?)
        .ok()
        .filter(|s| !s.contains('\0'))
        .ok_or(Error::Text)
}

// The revision is opaque to plugins. Never expose a cloud ID or a download URL.
fn revision(item: &Entry) -> String {
    let bytes = serde_json::to_vec(&(&item.id, &item.version, &item.name, item.size)).unwrap();
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn request(
    drive: &dyn Drive,
    method: &str,
    path: &str,
    params: &Value,
    stop: &AtomicBool,
) -> Result<Value> {
    let mut file = None;
    let target = if method == "files/write" {
        let (dir, name) = path.rsplit_once('/').ok_or(Error::Protocol)?;
        if !drive::normal_name(name) {
            return Err(Error::Protocol);
        }
        file = Some(name);
        &path[..dir.len() + 1]
    } else {
        path
    };
    let (folder, entry) = resolve(drive, target, stop)?;
    let parent = folder.last().map_or("0", |p| p.0.as_str());
    let end = Instant::now() + Duration::from_secs(90);
    let result = match (method, entry) {
        ("files/list", None) => {
            let entries = drive
                .browse(parent, stop, end)?
                .into_iter()
                .map(|mut e| {
                    if !drive::normal_name(&e.name) {
                        return Err(Error::Protocol);
                    }
                    if e.dir {
                        e.name.push('/');
                    }
                    Ok(e.name)
                })
                .collect::<Result<Vec<_>>>()?;
            json!({"entries":entries})
        }
        ("files/read", Some(item)) => {
            let version = revision(&item);
            match params
                .get("encoding")
                .and_then(Value::as_str)
                .unwrap_or("utf8")
            {
                "base64" => {
                    json!({"base64":STANDARD.encode(bytes(drive,&item,stop)?),"version":version})
                }
                "utf8" => json!({"text":text(drive,&item,stop)?,"version":version}),
                _ => return Err(Error::Protocol),
            }
        }
        ("files/write", None) => {
            let name = file.ok_or(Error::Protocol)?;
            let data = match (params.get("text"), params.get("base64")) {
                (Some(Value::String(s)), None) => s.as_bytes().to_vec(),
                (None, Some(Value::String(s))) => {
                    STANDARD.decode(s).map_err(|_| Error::Protocol)?
                }
                _ => return Err(Error::Protocol),
            };
            if data.len() > MAX_DOCUMENT {
                return Err(Error::Limit);
            }
            let previous = if let Some(version) = params.get("version") {
                let item = drive
                    .browse(parent, stop, end)?
                    .into_iter()
                    .find(|e| !e.dir && e.name == name && version.as_str() == Some(&revision(e)))
                    .ok_or(Error::Changed)?;
                Some(item)
            } else {
                None
            };
            let item = recovery::save(drive, stop, &folder, name, previous.as_ref(), &data)?;
            json!({"version":revision(&item)})
        }
        _ => return Err(Error::Protocol),
    };
    if result.to_string().len() > 14 * 1024 * 1024 {
        return Err(Error::Limit);
    }
    Ok(result)
}

// Keep both pane and plugin workers bounded, including cancelled requests
// which may still be finishing the recovery step of a cloud write.
struct Slot;
static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Drop for Slot {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Release);
    }
}

pub(super) fn perform(
    drive: &dyn Drive,
    op: &robotou_core::quark_files::Operation,
) -> Result<Value> {
    let field = match op.method.as_str() {
        "files/list" => "dir",
        "files/read" | "files/write" => "path",
        _ => return Err(Error::Protocol),
    };
    let path = op.params[field].as_str().ok_or(Error::Protocol)?;
    request(drive, &op.method, path, &op.params, &op.cancel)
}

pub(crate) fn submit(op: robotou_core::quark_files::Operation) {
    if !crate::addons::is_enabled("quark") {
        return op.finish(Err(tr("Quark Drive is disabled.").into()));
    }
    let webapi = match backend(&crate::persist::user_config_text()) {
        Ok(Backend::Native) => false,
        Ok(Backend::WebApi) => true,
        _ => return op.finish(Err(Error::Backend.text().into())),
    };
    let count = ACTIVE.fetch_add(1, Ordering::AcqRel);
    let slot = Slot;
    if count >= 8 {
        return op.finish(Err(Error::Limit.text().into()));
    }
    // Thread creation failure closes the reply channel.
    let _ = std::thread::Builder::new()
        .name("quark-files".into())
        .spawn(move || {
            let _slot = slot;
            if op.cancel.load(Ordering::Acquire) {
                return;
            }
            let result = drive::connect(webapi).and_then(|d| perform(d.as_ref(), &op));
            op.finish(result.map_err(|e| e.text().to_owned()));
        });
}

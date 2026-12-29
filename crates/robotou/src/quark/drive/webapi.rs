//! Adapt the bundled plugin to the shared drive contract.
use super::*;
use robotou_quark_addon::{Client, Failure};
use serde_json::json;

impl From<Failure> for Error {
    fn from(e: Failure) -> Self {
        match e {
            Failure::WebSetup => Self::WebSetup,
            Failure::WebLogin => Self::WebLogin,
            Failure::WebRequest => Self::WebRequest,
            Failure::Local => Self::Local,
            Failure::Limit => Self::Limit,
            Failure::Protocol => Self::Protocol,
            Failure::Changed => Self::Changed,
            Failure::Exists => Self::Exists,
            Failure::Interrupted => Self::Interrupted,
        }
    }
}

impl Drive for Client {
    fn browse(&self, parent: &str, stop: &AtomicBool, end: Instant) -> Result<Vec<Entry>> {
        if !valid_id(parent) {
            return Err(Error::Protocol);
        }
        let rows = self.call(
            json!({"op":"list","fid":parent,"limit":MAX_ROWS}),
            stop,
            end,
        )?;
        let Value::Array(rows) = rows else {
            return Err(Error::Protocol);
        };
        let count = rows.len() as u64;
        entries_from_rows(rows.into_iter().map(Ok), parent, count)
    }

    fn download(&self, item: &Entry, dir: &Path, stop: &AtomicBool, end: Instant) -> Result<()> {
        if !valid_id(&item.id) || !normal_name(&item.name) || item.dir || item.size > MAX_COPY {
            return Err(Error::Protocol);
        }
        let data = self.call(
            json!({"op":"get","fid":item.id,"name":item.name,"size":item.size,
            "path":dir.join("payload").to_str().ok_or(Error::Local)?}),
            stop,
            end,
        )?;
        let [updated, hash]: [Value; 2] =
            serde_json::from_value(data).map_err(|_| Error::Protocol)?;
        if format!("{updated}:{hash}") != item.version {
            return Err(Error::Changed);
        }
        fs::rename(dir.join("payload"), dir.join(&item.name)).map_err(|_| Error::Local)
    }

    fn change(
        &self,
        parent: &str,
        op: Change<'_>,
        stop: &AtomicBool,
        end: Instant,
    ) -> Result<String> {
        if !valid_id(parent) {
            return Err(Error::Protocol);
        }
        let source_ok = |id: &str| valid_id(id) && id != "0" && id != parent;
        let request = match op {
            Change::Folder(name) if normal_name(name) => {
                json!({"op":"mkdir","fid":parent,"name":name})
            }
            Change::Rename(old, name) if source_ok(&old.id) && normal_name(name) => {
                json!({"op":"rename","fid":parent,"source":old.id,"name":name})
            }
            Change::Move(id) if source_ok(id) => json!({"op":"move","fid":parent,"source":id}),
            Change::Upload(path)
                if path.is_absolute()
                    && path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(normal_name) =>
            {
                let meta = fs::symlink_metadata(path).map_err(|_| Error::Local)?;
                if !meta.is_file() || meta.len() > MAX_COPY {
                    return Err(Error::Limit);
                }
                json!({"op":"upload","fid":parent,"path":path.to_str().ok_or(Error::Local)?})
            }
            _ => return Err(Error::Protocol),
        };
        self.call(request, stop, end)?
            .as_str()
            .filter(|s| source_ok(s))
            .map(str::to_owned)
            .ok_or(Error::Protocol)
    }
}

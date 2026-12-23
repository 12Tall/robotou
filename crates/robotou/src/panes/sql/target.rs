//! Decode connection strings once, before workspace resolution. SQLite itself
//! only sees a filename; URI options cannot silently alter the open flags.
use anyhow::{bail, Result};
use robotou_core::t;

pub(crate) struct Target {
    pub path: String,
    pub read_only: bool,
}

fn invalid() -> anyhow::Error {
    anyhow::anyhow!(t!("Use a SQLite path, sqlite://path, file:path or Data Source=path. Only read-only options are supported."))
}

pub(crate) fn parse(input: &str, remote: bool, create: bool) -> Result<Target> {
    let raw = input.trim();
    let prefix = raw.split_once(':').map(|(s, _)| s.to_ascii_lowercase());
    let mut read_only = false;
    let path = match prefix.as_deref() {
        Some(scheme @ ("sqlite" | "file")) => {
            let mut body = &raw[scheme.len() + 1..];
            if let Some(rest) = body.strip_prefix("//") {
                body = if scheme == "file" && !rest.starts_with('/') {
                    rest.strip_prefix("localhost")
                        .filter(|path| path.starts_with('/'))
                        .ok_or_else(invalid)?
                } else {
                    rest
                };
            }
            if body.contains('#') {
                return Err(invalid());
            }
            if let Some((name, query)) = body.split_once('?') {
                if !query.eq_ignore_ascii_case("mode=ro") {
                    return Err(invalid());
                }
                read_only = true;
                body = name;
            }
            let decoded = crate::file_web::assets::percent_decode(body).map_err(|_| invalid())?;
            #[cfg(windows)]
            let decoded = if decoded.starts_with('/') && decoded.as_bytes().get(2) == Some(&b':') {
                decoded[1..].to_string()
            } else {
                decoded
            };
            decoded
        }
        _ if raw.split_once('=').is_some_and(|(key, _)| {
            matches!(
                key.trim().to_ascii_lowercase().as_str(),
                "data source" | "datasource" | "filename"
            )
        }) =>
        {
            let mut fields = raw.split(';');
            let (_, path) = fields
                .next()
                .and_then(|s| s.split_once('='))
                .ok_or_else(invalid)?;
            for field in fields.map(str::trim).filter(|s| !s.is_empty()) {
                let (key, value) = field.split_once('=').ok_or_else(invalid)?;
                match (
                    key.trim().to_ascii_lowercase().as_str(),
                    value.trim().to_ascii_lowercase().as_str(),
                ) {
                    ("mode", "readonly") | ("read only", "true") => read_only = true,
                    ("version", "3") => {}
                    _ => return Err(invalid()),
                }
            }
            path.trim().to_owned()
        }
        _ if raw
            .split_once("://")
            .is_some_and(|(scheme, _)| !scheme.contains(['/', '\\'])) =>
        {
            return Err(invalid())
        }
        _ => {
            return Ok(Target {
                path: input.to_owned(),
                read_only: false,
            })
        }
    };
    if path.is_empty()
        || path == ":memory:"
        || path.starts_with("//")
        || path.starts_with(r"\\")
        || path.contains(['\0', '\r', '\n'])
        || path.contains("://")
        || path.split('/').next().is_some_and(|s| s.contains('@'))
        || create
    {
        return Err(invalid());
    }
    if remote && read_only {
        bail!(t!(
            "Use a workspace file path for a remote SQLite connection."
        ));
    }
    Ok(Target { path, read_only })
}

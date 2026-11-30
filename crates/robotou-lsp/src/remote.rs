//! Language servers on a remote host (M7.5). The server runs on the host, behind `ssh`, and sees
//! the project at its host path; the editor works on local copies in a cache. A [`UriMap`]
//! rewrites every `file:` URI (and plain root path) in the messages: cache to host on the way
//! out, host to cache on the way back, so neither side needs to know about the other.

use std::path::Path;

use serde_json::Value;

use crate::convert::path_to_uri;

/// The two names of one project root: in the local cache and on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UriMap {
    local_uri: String,
    remote_uri: String,
    local_path: String,
    remote_path: String,
}

impl UriMap {
    /// The map between the local directory `local_root` and the host's POSIX `remote_root`.
    pub fn new(local_root: &Path, remote_root: &str) -> Option<UriMap> {
        let local_uri = path_to_uri(local_root)?.trim_end_matches('/').to_string();
        // Built by hand rather than from a local path, so a POSIX host path works from any client.
        let mut url = url::Url::parse("file:///").ok()?;
        url.set_path(remote_root);
        let remote_uri = url.to_string().trim_end_matches('/').to_string();
        Some(UriMap {
            local_uri,
            remote_uri,
            local_path: local_root
                .to_string_lossy()
                .trim_end_matches(['/', '\\'])
                .to_string(),
            remote_path: remote_root.trim_end_matches('/').to_string(),
        })
    }

    /// A message for the server: cache names become host names.
    pub fn to_remote(&self, message: Value) -> Value {
        rewrite(
            message,
            &[
                (&self.local_uri, &self.remote_uri),
                (&self.local_path, &self.remote_path),
            ],
        )
    }

    /// A message from the server: host names become cache names.
    pub fn to_local(&self, message: Value) -> Value {
        rewrite(
            message,
            &[
                (&self.remote_uri, &self.local_uri),
                (&self.remote_path, &self.local_path),
            ],
        )
    }
}

/// `text` with the first matching prefix replaced, when it is the prefix itself or continues
/// with a path separator.
fn swap(text: &str, pairs: &[(&String, &String)]) -> Option<String> {
    for (from, to) in pairs {
        if let Some(rest) = text.strip_prefix(from.as_str()) {
            if rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\') {
                return Some(format!("{to}{rest}"));
            }
        }
    }
    None
}

/// `value` with every string, and every object key (a `WorkspaceEdit` is keyed by URI),
/// rewritten.
fn rewrite(value: Value, pairs: &[(&String, &String)]) -> Value {
    match value {
        Value::String(text) => Value::String(swap(&text, pairs).unwrap_or(text)),
        Value::Array(items) => Value::Array(items.into_iter().map(|v| rewrite(v, pairs)).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, v)| (swap(&key, pairs).unwrap_or(key), rewrite(v, pairs)))
                .collect(),
        ),
        other => other,
    }
}

// Unix paths in the fixtures; the mapping code itself is the same everywhere.
#[cfg(all(test, unix))]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn uris_and_root_paths_are_swapped_both_ways_and_nothing_else() {
        let map = UriMap::new(Path::new("/cache/dev/home/deb/my p"), "/home/deb/my p").unwrap();
        let local = json!({
            "rootUri": "file:///cache/dev/home/deb/my%20p",
            "rootPath": "/cache/dev/home/deb/my p",
            "textDocument": {"uri": "file:///cache/dev/home/deb/my%20p/src/a.rs"},
            "changes": {"file:///cache/dev/home/deb/my%20p/src/b.rs": [{"newText": "x"}]},
            "other": "file:///cache/dev/home/deb/my%20project/src/c.rs",
            "text": "/cache/dev/home/deb/my p is mentioned in prose"
        });
        let remote = map.to_remote(local.clone());
        assert_eq!(remote["rootUri"], "file:///home/deb/my%20p");
        assert_eq!(remote["rootPath"], "/home/deb/my p");
        assert_eq!(
            remote["textDocument"]["uri"],
            "file:///home/deb/my%20p/src/a.rs"
        );
        assert!(remote["changes"]
            .as_object()
            .unwrap()
            .contains_key("file:///home/deb/my%20p/src/b.rs"));
        // A sibling whose name only starts the same is left alone, and so is prose.
        assert_eq!(remote["other"], local["other"]);
        assert_eq!(remote["text"], local["text"]);
        assert_eq!(map.to_local(remote), local);
    }
}

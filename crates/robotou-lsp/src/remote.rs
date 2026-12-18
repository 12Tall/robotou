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
    /// Other spellings of the host root a Windows host's programs use (`file:///c%3A/p`,
    /// `C:\p`, …), taken back too: URIs, and paths with their separator.
    remote_uris_also: Vec<String>,
    remote_paths_also: Vec<(String, char)>,
}

impl UriMap {
    /// The map between the local directory `local_root` and the host's `remote_root`: a POSIX
    /// path, or a Windows one as SFTP names it (`/C:/p`), which the host is sent as `C:/p`.
    pub fn new(local_root: &Path, remote_root: &str) -> Option<UriMap> {
        let local_uri = path_to_uri(local_root)?.trim_end_matches('/').to_string();
        // Built by hand rather than from a local path, so a POSIX host path works from any client.
        let mut url = url::Url::parse("file:///").ok()?;
        url.set_path(remote_root);
        let remote_uri = url.to_string().trim_end_matches('/').to_string();
        let remote_root = remote_root.trim_end_matches('/');
        let b = remote_root.as_bytes();
        let drive = b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':';
        let (mut remote_uris_also, mut remote_paths_also) = (Vec::new(), Vec::new());
        let remote_path = if drive {
            let letter = remote_root[1..2].to_string();
            let rest = &remote_root[3..];
            let tail = remote_uri
                .strip_prefix(&format!("file:///{letter}:"))
                .unwrap_or_default()
                .to_string();
            for l in [letter.to_ascii_uppercase(), letter.to_ascii_lowercase()] {
                for colon in [":", "%3A", "%3a"] {
                    let uri = format!("file:///{l}{colon}{tail}");
                    if uri != remote_uri && !remote_uris_also.contains(&uri) {
                        remote_uris_also.push(uri);
                    }
                }
                remote_paths_also.push((format!("{l}:{}", rest.replace('/', "\\")), '\\'));
                remote_paths_also.push((format!("{l}:{rest}"), '/'));
            }
            remote_root[1..].to_string()
        } else {
            remote_root.to_string()
        };
        remote_paths_also.retain(|(p, _)| *p != remote_path);
        Some(UriMap {
            local_uri,
            remote_uri,
            local_path: local_root
                .to_string_lossy()
                .trim_end_matches(['/', '\\'])
                .to_string(),
            remote_path,
            remote_uris_also,
            remote_paths_also,
        })
    }

    /// A message for the server: cache names become host names.
    pub fn to_remote(&self, message: Value) -> Value {
        let sep = std::path::MAIN_SEPARATOR;
        rewrite(
            message,
            &[
                Pair::uri(&self.local_uri, &self.remote_uri),
                Pair::path(&self.local_path, &self.remote_path, (sep, '/')),
            ],
        )
    }

    /// A message from the server: host names become cache names.
    pub fn to_local(&self, message: Value) -> Value {
        let sep = std::path::MAIN_SEPARATOR;
        let mut pairs = vec![
            Pair::uri(&self.remote_uri, &self.local_uri),
            Pair::path(&self.remote_path, &self.local_path, ('/', sep)),
        ];
        for uri in &self.remote_uris_also {
            pairs.push(Pair::uri(uri, &self.local_uri));
        }
        for (path, from) in &self.remote_paths_also {
            pairs.push(Pair::path(path, &self.local_path, (*from, sep)));
        }
        rewrite(message, &pairs)
    }
}

/// One prefix to swap. For a plain path, the rest of the path also changes separator (`from`
/// to `to`): a cache path on Windows (`C:\\…\\src\\a.rs`) becomes `/home/…/src/a.rs` on
/// the host, and back. URIs always use `/`.
struct Pair<'a> {
    from: &'a str,
    to: &'a str,
    separators: Option<(char, char)>,
}

impl<'a> Pair<'a> {
    fn uri(from: &'a str, to: &'a str) -> Pair<'a> {
        Pair {
            from,
            to,
            separators: None,
        }
    }

    fn path(from: &'a str, to: &'a str, separators: (char, char)) -> Pair<'a> {
        Pair {
            from,
            to,
            separators: (separators.0 != separators.1).then_some(separators),
        }
    }
}

/// `text` with the first matching prefix replaced, when it is the prefix itself or continues
/// with a path separator.
fn swap(text: &str, pairs: &[Pair<'_>]) -> Option<String> {
    for pair in pairs {
        if let Some(rest) = text.strip_prefix(pair.from) {
            if rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\') {
                let rest = match pair.separators {
                    Some((from, to)) => rest.replace(from, &to.to_string()),
                    None => rest.to_string(),
                };
                return Some(format!("{}{rest}", pair.to));
            }
        }
    }
    None
}

/// `value` with every string, and every object key (a `WorkspaceEdit` is keyed by URI),
/// rewritten.
fn rewrite(value: Value, pairs: &[Pair<'_>]) -> Value {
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

#[cfg(test)]
mod tests {
    // Only the UriMap fixtures require a Unix client cache path.
    #[cfg(unix)]
    use serde_json::json;

    use super::*;

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn a_windows_host_root_is_sent_with_its_drive_and_taken_back_in_any_spelling() {
        let map = UriMap::new(Path::new("/cache/w/C:/work/p"), "/C:/work/p").unwrap();
        let out = map.to_remote(json!({
            "rootUri": "file:///cache/w/C:/work/p",
            "program": "/cache/w/C:/work/p/target/app.exe",
        }));
        assert_eq!(out["rootUri"], "file:///C:/work/p");
        assert_eq!(out["program"], "C:/work/p/target/app.exe");
        for uri in [
            "file:///C:/work/p/src/a.rs",
            "file:///c:/work/p/src/a.rs",
            "file:///c%3A/work/p/src/a.rs",
        ] {
            assert_eq!(
                map.to_local(json!(uri)),
                json!("file:///cache/w/C:/work/p/src/a.rs"),
                "{uri}"
            );
        }
        for path in [
            r"C:\work\p\src\a.rs",
            "c:/work/p/src/a.rs",
            "C:/work/p/src/a.rs",
        ] {
            assert_eq!(
                map.to_local(json!(path)),
                json!("/cache/w/C:/work/p/src/a.rs"),
                "{path}"
            );
        }
        // A sibling is left alone.
        assert_eq!(
            map.to_local(json!("file:///c:/work/px/a.rs")),
            json!("file:///c:/work/px/a.rs")
        );
    }

    #[test]
    fn a_windows_cache_path_changes_separators_on_the_way_and_back() {
        let to_host = [Pair::path(r"C:\cache\p", "/home/deb/p", ('\\', '/'))];
        assert_eq!(
            swap(r"C:\cache\p\src\a.rs", &to_host).as_deref(),
            Some("/home/deb/p/src/a.rs")
        );
        let to_cache = [Pair::path("/home/deb/p", r"C:\cache\p", ('/', '\\'))];
        assert_eq!(
            swap("/home/deb/p/src/a.rs", &to_cache).as_deref(),
            Some(r"C:\cache\p\src\a.rs")
        );
        // On Unix both separators are `/`: a backslash in a name is left alone.
        let unix = [Pair::path("/cache/p", "/home/deb/p", ('/', '/'))];
        assert_eq!(
            swap(r"/cache/p/odd\name", &unix).as_deref(),
            Some(r"/home/deb/p/odd\name")
        );
    }
}

use url::{ParseError, Url};

pub(super) const MAX_TEXT_BYTES: usize = 256 * 1024;
const MAX_ENTRIES: usize = 1024;
const MAX_SOURCE_BYTES: usize = 2048;
const MAX_LABEL_BYTES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Playlist {
    Hls {
        init: Option<String>,
        segments: Vec<String>,
    },
    Entries(Vec<Entry>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    pub title: String,
    pub source: String,
}

pub(super) fn parse(text: &str) -> Result<Playlist, String> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!(
            "playlist exceeds maximum size of {MAX_TEXT_BYTES} bytes"
        ));
    }

    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let lines = split_and_validate_lines(text)?;

    if lines.iter().any(|line| line.starts_with("#EXT-X-")) {
        parse_hls(&lines)
    } else {
        parse_m3u(&lines)
    }
}

fn split_and_validate_lines(text: &str) -> Result<Vec<&str>, String> {
    let mut lines = Vec::new();
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(bad) = line.chars().find(|c| c.is_control()) {
            return Err(format!(
                "control character (U+{:04X}) is not allowed in playlist",
                bad as u32
            ));
        }
        lines.push(line);
    }
    Ok(lines)
}

fn parse_m3u(lines: &[&str]) -> Result<Playlist, String> {
    let mut entries = Vec::new();
    let mut pending_title: Option<String> = None;

    for &raw in lines {
        let line = raw.trim();
        if line.is_empty() || line == "#EXTM3U" {
            continue;
        }

        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            if pending_title.is_some() {
                return Err("consecutive #EXTINF directives without media source".to_string());
            }
            pending_title = Some(parse_extinf_title(rest)?);
            continue;
        }

        if line.starts_with('#') {
            continue;
        }

        if entries.len() >= MAX_ENTRIES {
            return Err(format!("playlist exceeds maximum of {MAX_ENTRIES} entries"));
        }

        let source = validate_m3u_source(line)?;
        let title = pending_title.take().unwrap_or_default();
        entries.push(Entry { title, source });
    }

    if pending_title.is_some() {
        return Err("dangling #EXTINF directive without media source".to_string());
    }
    if entries.is_empty() {
        return Err("playlist contains no entries".to_string());
    }

    Ok(Playlist::Entries(entries))
}

fn parse_hls(lines: &[&str]) -> Result<Playlist, String> {
    let mut has_target_duration = false;
    let mut init = None;
    let mut segments = Vec::new();
    let mut pending_extinf = false;

    for &raw in lines {
        let line = raw.trim();
        if line.is_empty() || line == "#EXTM3U" {
            continue;
        }

        if line.starts_with("#EXT-X-KEY") || line.starts_with("#EXT-X-SESSION-KEY") {
            return Err("encrypted local HLS playlists (#EXT-X-KEY) are unsupported".to_string());
        }
        if line.starts_with("#EXT-X-STREAM-INF")
            || line.starts_with("#EXT-X-I-FRAME-STREAM-INF")
            || line.starts_with("#EXT-X-MEDIA:")
        {
            return Err(
                "master or nested local HLS playlists (#EXT-X-STREAM-INF/#EXT-X-MEDIA) are unsupported"
                    .to_string(),
            );
        }
        if line.starts_with("#EXT-X-MAP") {
            let name = line
                .strip_prefix("#EXT-X-MAP:URI=\"")
                .and_then(|s| s.strip_suffix('"'))
                .ok_or("invalid init map")?;
            if init.is_some()
                || !segments.is_empty()
                || pending_extinf
                || name.contains('"')
                || !name.to_ascii_lowercase().ends_with(".mp4")
                || name.len() > MAX_SOURCE_BYTES
            {
                return Err("expected one relative MP4 init map before segments".into());
            }
            validate_relative_path(name)?;
            init = Some(name.to_owned());
            continue;
        }
        if line.starts_with("#EXT-X-BYTERANGE") || line.starts_with("#EXT-X-PART") {
            return Err(
                "local HLS playlists with byte-ranges or partial segments are unsupported"
                    .to_string(),
            );
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            let secs: u64 = rest
                .trim()
                .parse()
                .map_err(|_| "malformed #EXT-X-TARGETDURATION".to_string())?;
            if secs == 0 {
                return Err("#EXT-X-TARGETDURATION must be greater than zero".to_string());
            }
            has_target_duration = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            if pending_extinf {
                return Err("consecutive #EXTINF directives in HLS playlist".to_string());
            }
            let _ = parse_extinf_title(rest)?;
            pending_extinf = true;
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        if segments.len() >= MAX_ENTRIES {
            return Err(format!(
                "HLS playlist exceeds maximum of {MAX_ENTRIES} segments"
            ));
        }

        if !pending_extinf {
            return Err("missing segment duration".into());
        }
        if init.is_some() {
            validate_relative_path(line)?;
            if line.len() > MAX_SOURCE_BYTES || !line.to_ascii_lowercase().ends_with(".m4s") {
                return Err("invalid fragmented MP4 segment".into());
            }
        } else {
            validate_hls_ts_segment(line)?;
        }
        pending_extinf = false;
        segments.push(line.to_owned());
    }

    if pending_extinf {
        return Err("dangling #EXTINF directive in HLS playlist".to_string());
    }
    if !has_target_duration {
        return Err("local HLS media playlist is missing #EXT-X-TARGETDURATION".to_string());
    }
    if segments.is_empty() {
        return Err("local HLS media playlist contains no segments".to_string());
    }

    Ok(Playlist::Hls { init, segments })
}

fn parse_extinf_title(rest: &str) -> Result<String, String> {
    let (duration_str, title_raw) = match rest.split_once(',') {
        Some((dur, title)) => (dur.trim(), title.trim()),
        None => (rest.trim(), ""),
    };

    let duration: f64 = duration_str
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .parse()
        .map_err(|_| "malformed #EXTINF duration".to_string())?;
    if !duration.is_finite() {
        return Err("non-finite #EXTINF duration".to_string());
    }

    Ok(truncate_utf8(title_raw, MAX_LABEL_BYTES))
}

pub(super) fn validate_m3u_source(source: &str) -> Result<String, String> {
    if source.chars().any(char::is_control) || source.contains('\\') {
        return Err("invalid source".into());
    }
    if source.len() > MAX_SOURCE_BYTES {
        return Err(format!(
            "source exceeds maximum length of {MAX_SOURCE_BYTES} bytes"
        ));
    }
    if source.starts_with("//") {
        return Err("protocol-relative URLs are not allowed".to_string());
    }

    match Url::parse(source) {
        Ok(url) => {
            if !matches!(url.scheme(), "http" | "https") {
                return Err(format!("unsupported URL scheme: {}", url.scheme()));
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err("credentials in URLs are not allowed".to_string());
            }
            if url.host_str().is_none() {
                return Err("URL is missing a host".to_string());
            }
            let lower = source.to_ascii_lowercase();
            if !lower.starts_with("http://") && !lower.starts_with("https://") {
                return Err("malformed HTTP/HTTPS URL".to_string());
            }
            Ok(url.to_string())
        }
        Err(ParseError::RelativeUrlWithoutBase) => {
            validate_relative_path(source)?;
            Ok(source.to_string())
        }
        Err(_) => Err("malformed source URL or path".to_string()),
    }
}

fn validate_hls_ts_segment(segment: &str) -> Result<(), String> {
    if segment.len() > MAX_SOURCE_BYTES {
        return Err(format!(
            "segment path exceeds maximum length of {MAX_SOURCE_BYTES} bytes"
        ));
    }
    if segment.starts_with("//") || segment.contains("://") {
        return Err("URLs are not allowed in local HLS playlists".to_string());
    }
    if let Ok(url) = Url::parse(segment) {
        return Err(format!(
            "URLs or schemes ({}) are not allowed in local HLS playlists",
            url.scheme()
        ));
    }

    validate_relative_path(segment)?;

    let lower = segment.to_ascii_lowercase();
    if lower.ends_with(".m3u") || lower.ends_with(".m3u8") {
        return Err("nested playlists are unsupported in local HLS".to_string());
    }
    if !lower.ends_with(".ts") {
        return Err("local HLS only supports relative .ts media segments".to_string());
    }

    Ok(())
}

fn validate_relative_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("empty relative path".to_string());
    }
    if path.starts_with('/') || path.starts_with('\\') {
        return Err("absolute paths are not allowed".to_string());
    }
    if path.contains('\\') || path.contains(':') {
        return Err("invalid path separator or scheme-like prefix".to_string());
    }
    if path.contains('?') || path.contains('#') {
        return Err("query strings and fragments are not allowed in relative paths".to_string());
    }

    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err("relative path must be simple and non-escaping".to_string());
        }
    }

    Ok(())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_m3u_with_bom_crlf_comments_and_mixed_sources() {
        let input = "\u{FEFF}#EXTM3U\r\n\
                     # comment line\r\n\
                     #EXTINF:180,Track One\r\n\
                     audio/track1.mp3\r\n\
                     https://example.com/stream/live.ogg\r\n\
                     #EXTINF:-1,Radio Two\r\n\
                     http://example.invalid/radio\r\n";

        let parsed = parse(input).expect("valid M3U");
        assert_eq!(
            parsed,
            Playlist::Entries(vec![
                Entry {
                    title: "Track One".to_string(),
                    source: "audio/track1.mp3".to_string(),
                },
                Entry {
                    title: String::new(),
                    source: "https://example.com/stream/live.ogg".to_string(),
                },
                Entry {
                    title: "Radio Two".to_string(),
                    source: "http://example.invalid/radio".to_string(),
                },
            ])
        );
    }

    #[test]
    fn parses_simple_local_hls_media_playlist() {
        let input = "#EXTM3U\n\
                     #EXT-X-VERSION:3\n\
                     #EXT-X-TARGETDURATION:10\n\
                     #EXTINF:10.0,\n\
                     segments/part0.ts\n\
                     #EXTINF:8.5,\n\
                     segments/part1.ts\n\
                     #EXT-X-ENDLIST\n";

        assert!(matches!(parse(input),Ok(Playlist::Hls{init:None,segments}) if segments.len()==2));
    }

    #[test]
    fn rejects_unsupported_hls_features() {
        let encrypted =
            "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXT-X-KEY:METHOD=AES-128,URI=\"k.bin\"\nseg0.ts\n";
        assert!(parse(encrypted).is_err());

        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nlow.m3u8\n";
        assert!(parse(master).is_err());

        let remote_seg = "#EXTM3U\n#EXT-X-TARGETDURATION:10\nhttps://example.com/seg0.ts\n";
        assert!(parse(remote_seg).is_err());

        let escaping_seg = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n../seg0.ts\n";
        assert!(parse(escaping_seg).is_err());
    }

    #[test]
    fn rejects_credentials_unsafe_schemes_and_protocol_relative() {
        for bad in [
            "https://user:pass@example.com/a.mp3",
            "https://user@example.com/a.mp3",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/plain,hello",
            "ftp://example.com/a.mp3",
            "//example.com/a.mp3",
        ] {
            assert!(parse(bad).is_err(), "expected rejection for {bad}");
        }
    }

    #[test]
    fn rejects_control_bytes_and_path_traversal() {
        assert!(parse("#EXTINF:10,Bad\x1b[31mTitle\na.mp3\n").is_err());
        assert!(parse("a\0b.mp3\n").is_err());
        assert!(parse("foo\rbar.mp3\n").is_err());
        assert!(parse("../secret.mp3\n").is_err());
        assert!(parse("/abs/path.mp3\n").is_err());
        assert!(parse("dir\\file.mp3\n").is_err());
    }

    #[test]
    fn enforces_bounds_and_truncates_labels_safely() {
        let long_title = "é".repeat(200);
        let input = format!("#EXTINF:10,{long_title}\na.mp3\n");
        let Playlist::Entries(entries) = parse(&input).expect("valid") else {
            panic!("expected entries");
        };
        assert!(entries[0].title.len() <= MAX_LABEL_BYTES);

        let too_many = "a.mp3\n".repeat(MAX_ENTRIES + 1);
        assert!(parse(&too_many).is_err());

        let oversized = "a".repeat(MAX_TEXT_BYTES + 1);
        assert!(parse(&oversized).is_err());
    }
}

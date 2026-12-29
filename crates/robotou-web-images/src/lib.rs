//! Inline a bounded set of public HTTPS images before offline rendering.
use base64::{engine::general_purpose::STANDARD, Engine};
use scraper::{Html, Node, Selector};
use std::net::IpAddr;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use ureq::unversioned::{
    resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
    transport::{DefaultConnector, NextTimeout},
};

/// Validate a public HTTPS URL before DNS, returning the host and request target.
pub fn endpoint(input: &str) -> Option<(String, zeroize::Zeroizing<String>)> {
    if input.len() > 2048
        || !input.is_ascii()
        || input.bytes().any(|b| b <= 32 || b == 127)
        || input.contains(['#', '\\', '<', '>', '"'])
    {
        return None;
    }
    let (scheme, rest) = input.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = authority
        .strip_suffix(":443")
        .unwrap_or(authority)
        .to_ascii_lowercase();
    if host.len() > 253
        || !host.contains('.')
        || host.split('.').any(|s| {
            s.is_empty()
                || s.len() > 63
                || s.starts_with('-')
                || s.ends_with('-')
                || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        || [
            "localhost",
            "local",
            "internal",
            "home.arpa",
            "onion",
            "invalid",
        ]
        .iter()
        .any(|zone| host == *zone || host.ends_with(&format!(".{zone}")))
    {
        return None;
    }
    // Also reject alternate numeric IPv4 spellings accepted by URL parsers.
    let url = url::Url::parse(input).ok()?;
    if !matches!(url.host(),Some(url::Host::Domain(d)) if d==host) {
        return None;
    }
    let raw = &rest[end..];
    let target = if raw.starts_with('/') {
        raw.to_owned()
    } else {
        format!("/{raw}")
    };
    if target != url[url::Position::BeforePath..] {
        return None;
    }
    for (i, b) in target.bytes().enumerate() {
        if b == b'%' {
            let hex = target.get(i + 1..i + 3)?;
            if !hex.bytes().all(|v| v.is_ascii_hexdigit())
                || matches!(u8::from_str_radix(hex, 16).ok()?, 0 | 10 | 13)
            {
                return None;
            }
        }
    }
    Some((host, zeroize::Zeroizing::new(target)))
}

// Conservative subset of global unicast. Exclude the IANA special-use
// registries, including documentation, translation and transition space.
pub fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 31, 196, _]
                | [192, 52, 193, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [192, 175, 48, _]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            let [a, b, c, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&a)
                && !matches!(
                    (a, b, c),
                    (0x2001, 0..=0x1ff | 0xdb8, _)
                        | (0x2002, _, _)
                        | (0x2620, 0x4f, 0x8000)
                        | (0x3fff, 0..=0xfff, _)
                )
        }
    }
}

const MAX_HTML: usize = 16 << 20;
const MAX_IMAGE: u64 = 2 << 20;
#[derive(Debug)]
struct PublicResolver;
impl Resolver for PublicResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let addrs = DefaultResolver::default().resolve(uri, config, timeout)?;
        if addrs
            .iter()
            .any(|addr| addr.port() != 443 || !public(addr.ip()))
        {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(addrs)
    }
}

fn public_agent() -> ureq::Agent {
    ureq::Agent::with_parts(
        ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .build(),
        DefaultConnector::new(),
        PublicResolver,
    )
}

/// A single user-selected public HTTPS image. The caller verifies the image
/// format and dimensions before accepting any bytes.
pub fn fetch_image(url: &str, limit: u64) -> Option<Vec<u8>> {
    endpoint(url)?;
    let mut response = public_agent()
        .get(url)
        .config()
        .timeout_global(Some(Duration::from_secs(15)))
        .timeout_connect(Some(Duration::from_secs(5)))
        .build()
        .call()
        .ok()?;
    if response.status() != 200 {
        return None;
    }
    response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .ok()
}

pub fn inline(data: &[u8], cancel: &AtomicBool) -> Option<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(4);
    let agent = public_agent();
    embed(data, cancel, |url| {
        let left = deadline.checked_duration_since(Instant::now())?;
        let mut response = agent
            .get(url)
            .config()
            .timeout_global(Some(left.min(Duration::from_secs(2))))
            .build()
            .call()
            .ok()?;
        if response.status() != 200 {
            return None;
        }
        let mime = match response.body().mime_type()? {
            "image/png" => "png",
            "image/jpeg" => "jpeg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => return None,
        };
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_IMAGE)
            .read_to_vec()
            .ok()?;
        Some(format!(
            "data:image/{mime};base64,{}",
            STANDARD.encode(bytes)
        ))
    })
}

fn embed(
    data: &[u8],
    cancel: &AtomicBool,
    mut fetch: impl FnMut(&str) -> Option<String>,
) -> Option<Vec<u8>> {
    if data.len() > MAX_HTML || !data.windows(4).any(|w| w.eq_ignore_ascii_case(b"<img")) {
        return None;
    }
    let mut doc = Html::parse_document(std::str::from_utf8(data).ok()?);
    let selector = Selector::parse("img[src]").ok()?;
    let images: Vec<_> = doc
        .select(&selector)
        .filter_map(|el| {
            let src = el.attr("src")?.trim();
            endpoint(src)?;
            Some((el.id(), src.to_owned()))
        })
        .take(24)
        .collect();
    let mut fetched = std::collections::HashMap::new();
    let mut bytes = data.len();
    for (id, src) in images {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        let Some(value) = fetched.entry(src).or_insert_with_key(|url| fetch(url)) else {
            continue;
        };
        if bytes + value.len() > MAX_HTML {
            break;
        }
        let mut node = doc.tree.get_mut(id)?;
        if let Node::Element(el) = node.value() {
            for (name, attr) in el.attrs.iter_mut() {
                if &*name.local == "src" {
                    *attr = value.as_str().into();
                    bytes += value.len();
                }
            }
        }
    }
    if bytes == data.len() {
        return None;
    }
    let result = doc.html().into_bytes();
    (result.len() <= MAX_HTML).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_public_https_images_and_request_once() {
        let doc=br#"<img src="http://host.example.org/a"><img src="https://127.0.0.1/x"><img src="cid:x"><img src="https://host.example.org/a?x=1&amp;b=2"><img src="https://host.example.org/a?x=1&amp;b=2">"#;
        let mut calls = 0;
        let result = embed(doc, &AtomicBool::new(false), |url| {
            assert_eq!(url, "https://host.example.org/a?x=1&b=2");
            calls += 1;
            Some("data:image/png;base64,YQ==".into())
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(
            String::from_utf8(result)
                .unwrap()
                .matches("data:image/png")
                .count(),
            2
        );
        assert!(embed(doc, &AtomicBool::new(true), |_| panic!()).is_none());
    }
}

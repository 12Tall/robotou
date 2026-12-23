//! Only the mail reader may fetch these. WebKit receives inline bytes and
//! keeps its deny-by-default resource policy for every other request.
use crate::http_policy::{public, Endpoint};
use base64::{engine::general_purpose::STANDARD, Engine};
use scraper::{Html, Node, Selector};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use ureq::unversioned::{
    resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
    transport::{DefaultConnector, NextTimeout},
};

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

pub fn inline(data: &[u8], cancel: &AtomicBool) -> Option<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(4);
    let agent = ureq::Agent::with_parts(
        ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .build(),
        DefaultConnector::new(),
        PublicResolver,
    );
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
            Endpoint::parse(src)?;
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

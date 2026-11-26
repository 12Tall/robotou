//! In-memory cookie jar for one browsing session (an RFC 6265 subset): host-only and `Domain`
//! cookies, `Path`, `Secure`, and `Max-Age=0` deletion. `Expires` is ignored. Nothing is written
//! to disk.

use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
}

/// Cookies received during a session, keyed by name, domain and path.
#[derive(Debug, Default, Clone)]
pub struct CookieJar {
    cookies: Vec<Cookie>,
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of stored cookies.
    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    /// Stores one `Set-Cookie` header received in a response from `url`. Malformed cookies and
    /// cookies for a domain that does not match the host are ignored.
    pub fn store(&mut self, url: &Url, set_cookie: &str) {
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
            return;
        };
        let mut parts = set_cookie.split(';');
        let Some((name, value)) = parts.next().and_then(|p| p.split_once('=')) else {
            return;
        };
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let value = value.trim().to_string();
        let mut domain = None;
        let mut path = None;
        let mut max_age = None;
        let mut secure = false;
        for attr in parts {
            let (key, val) = attr.split_once('=').unwrap_or((attr, ""));
            let val = val.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "domain" => domain = Some(val.trim_start_matches('.').to_ascii_lowercase()),
                "path" => path = Some(val.to_string()),
                "max-age" => max_age = val.parse::<i64>().ok(),
                "secure" => secure = true,
                _ => {}
            }
        }
        let (domain, host_only) = match domain {
            Some(d) if !d.is_empty() => {
                if !domain_matches(&host, &d) {
                    return;
                }
                (d, false)
            }
            _ => (host, true),
        };
        let path = match path {
            Some(p) if p.starts_with('/') => p,
            _ => default_path(url.path()),
        };
        self.cookies
            .retain(|c| !(c.name == name && c.domain == domain && c.path == path));
        if matches!(max_age, Some(age) if age <= 0) {
            return;
        }
        self.cookies.push(Cookie {
            name: name.to_string(),
            value,
            domain,
            host_only,
            path,
            secure,
        });
    }

    /// The `Cookie` header value for a request to `url`, or `None` when no cookie applies.
    /// Cookies with longer paths come first.
    pub fn header_for(&self, url: &Url) -> Option<String> {
        let host = url.host_str()?.to_ascii_lowercase();
        let https = url.scheme() == "https";
        let mut matching: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|c| {
                let host_ok = if c.host_only {
                    host == c.domain
                } else {
                    domain_matches(&host, &c.domain)
                };
                host_ok && (https || !c.secure) && path_matches(url.path(), &c.path)
            })
            .collect();
        if matching.is_empty() {
            return None;
        }
        matching.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
        Some(
            matching
                .iter()
                .map(|c| format!("{}={}", c.name, c.value))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

/// `host` equals `domain` or is a subdomain of it.
fn domain_matches(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('.'))
}

fn path_matches(request: &str, cookie: &str) -> bool {
    request == cookie
        || (request.starts_with(cookie)
            && (cookie.ends_with('/') || request[cookie.len()..].starts_with('/')))
}

/// RFC 6265 default-path: the request path up to, not including, its last `/`.
fn default_path(path: &str) -> String {
    match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => path[..i].to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).expect("test url")
    }

    #[test]
    fn host_only_cookie_is_not_sent_to_subdomains() {
        let mut jar = CookieJar::new();
        jar.store(&url("http://example.test/a/b"), "sid=1");
        assert_eq!(
            jar.header_for(&url("http://example.test/a/y")).as_deref(),
            Some("sid=1")
        );
        assert_eq!(
            jar.header_for(&url("http://example.test/x")),
            None,
            "default path of /a/b is /a"
        );
        assert_eq!(jar.header_for(&url("http://www.example.test/")), None);
    }

    #[test]
    fn domain_cookie_reaches_subdomains_but_not_foreign_domains() {
        let mut jar = CookieJar::new();
        jar.store(&url("http://www.example.test/"), "t=1; Domain=example.test");
        assert_eq!(
            jar.header_for(&url("http://api.example.test/")).as_deref(),
            Some("t=1")
        );
        jar.store(
            &url("http://www.example.test/"),
            "evil=1; Domain=other.test",
        );
        assert_eq!(jar.len(), 1);
    }

    #[test]
    fn path_scopes_and_secure_flag() {
        let mut jar = CookieJar::new();
        jar.store(&url("https://example.test/shop/cart"), "a=1; Path=/shop");
        jar.store(&url("https://example.test/"), "b=2; Secure; Path=/");
        assert_eq!(
            jar.header_for(&url("https://example.test/shop/x"))
                .as_deref(),
            Some("a=1; b=2")
        );
        assert_eq!(
            jar.header_for(&url("https://example.test/")).as_deref(),
            Some("b=2")
        );
        assert_eq!(
            jar.header_for(&url("http://example.test/shop/x"))
                .as_deref(),
            Some("a=1"),
            "the Secure cookie stays off plain http"
        );
    }

    #[test]
    fn max_age_zero_deletes_and_replacement_keeps_one() {
        let mut jar = CookieJar::new();
        let u = url("http://example.test/login");
        jar.store(&u, "sid=one; Path=/");
        jar.store(&u, "sid=two; Path=/");
        assert_eq!(jar.len(), 1);
        assert_eq!(jar.header_for(&u).as_deref(), Some("sid=two"));
        jar.store(&u, "sid=; Path=/; Max-Age=0");
        assert!(jar.is_empty());
    }

    #[test]
    fn default_path_and_longer_paths_first() {
        assert_eq!(default_path("/a/b/c"), "/a/b");
        assert_eq!(default_path("/x"), "/");
        let mut jar = CookieJar::new();
        let u = url("http://example.test/app/page");
        jar.store(&u, "root=1; Path=/");
        jar.store(&u, "app=2");
        assert_eq!(
            jar.header_for(&url("http://example.test/app/x")).as_deref(),
            Some("app=2; root=1")
        );
    }
}

//! What a line typed into the address bar means: a URL with a scheme, a host to prefix with a
//! scheme, an `about:` page, or a search for the rest.

use std::net::IpAddr;

use robotou_core::t;
use url::Url;

/// The default search engine: DuckDuckGo's HTML endpoint, which needs no key.
/// Bing, which answers text browsers with results. DuckDuckGo's HTML endpoint now answers them
/// with a picture challenge; set `[browser] search_url` to use it, or any other engine, anyway.
pub const DEFAULT_SEARCH_URL: &str = "https://www.bing.com/search?q={}";

/// The meaning of an address bar line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A page to fetch: typed URLs, hosts with a scheme added, and search results.
    Url(Url),
    /// An `about:` page, without the `about:` prefix (`home`, `history`, `blank`).
    About(String),
}

/// Classifies `input`. A line with `://` in it is a URL; one whose first part is a host (no
/// spaces, a dot in the name, or `localhost`, or an IP address) gets `https://`, or `http://` for
/// localhost and IP addresses; anything else is a search with `search_template`.
pub fn classify(input: &str, search_template: &str) -> Result<Target, String> {
    let text = input.trim();
    if text.is_empty() {
        return Err(t!("nothing to open"));
    }
    if text
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("about:"))
    {
        return Ok(Target::About(text[6..].trim().to_string()));
    }
    if has_scheme(text) {
        return Url::parse(text)
            .map(Target::Url)
            .map_err(|e| t!("not a valid URL: {e}", e));
    }
    if looks_like_host(text) {
        let scheme = if is_local(host_of(text)) {
            "http"
        } else {
            "https"
        };
        return Url::parse(&format!("{scheme}://{text}"))
            .map(Target::Url)
            .map_err(|e| t!("not a valid address: {e}", e));
    }
    search_url(search_template, text).map(Target::Url)
}

/// The search URL for `query`: `{}` in the template is replaced by the form-encoded query. A
/// template without `{}` gets the query appended.
pub fn search_url(template: &str, query: &str) -> Result<Url, String> {
    let encoded: String = url::form_urlencoded::byte_serialize(query.trim().as_bytes()).collect();
    let text = if template.contains("{}") {
        template.replacen("{}", &encoded, 1)
    } else {
        format!("{template}{encoded}")
    };
    let url = Url::parse(&text).map_err(|e| t!("bad search_url: {e}", e))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(t!("search_url must use http or https"));
    }
    Ok(url)
}

/// The form a search box needs: the action (the template without its query) and the name of the
/// query parameter (`q` when the template does not say).
pub fn search_form(template: &str) -> (String, String) {
    let prefix = template.split("{}").next().unwrap_or("");
    let action = prefix.split('?').next().unwrap_or("").to_string();
    let name = prefix
        .rsplit(['?', '&'])
        .next()
        .and_then(|part| part.strip_suffix('='))
        .filter(|name| !name.is_empty() && prefix.contains('?'))
        .unwrap_or("q")
        .to_string();
    (action, name)
}

fn has_scheme(text: &str) -> bool {
    let Some((scheme, _)) = text.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// The authority part of a line without a scheme: up to the first `/`, `?` or `#`.
fn host_of(text: &str) -> &str {
    let end = text.find(['/', '?', '#']).unwrap_or(text.len());
    &text[..end]
}

/// The host name without the port.
fn name_part(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match authority.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => {
            name
        }
        _ => authority,
    }
}

fn is_local(authority: &str) -> bool {
    let name = name_part(authority);
    name.eq_ignore_ascii_case("localhost")
        || name.to_ascii_lowercase().ends_with(".localhost")
        || name.parse::<IpAddr>().is_ok()
}

fn looks_like_host(text: &str) -> bool {
    if text.chars().any(char::is_whitespace) {
        return false;
    }
    let authority = host_of(text);
    if authority.starts_with('[') {
        return name_part(authority).parse::<IpAddr>().is_ok();
    }
    let name = name_part(authority);
    if name.is_empty() {
        return false;
    }
    if is_local(authority) {
        return true;
    }
    name.contains('.')
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH: &str = DEFAULT_SEARCH_URL;

    fn url(input: &str) -> String {
        match classify(input, SEARCH) {
            Ok(Target::Url(u)) => u.to_string(),
            other => panic!("{input}: {other:?}"),
        }
    }

    #[test]
    fn urls_with_a_scheme_are_kept() {
        assert_eq!(
            url("https://example.com/a?b=1"),
            "https://example.com/a?b=1"
        );
        assert_eq!(url("http://127.0.0.1:8080/x"), "http://127.0.0.1:8080/x");
        assert_eq!(url("file:///tmp/a.html"), "file:///tmp/a.html");
    }

    #[test]
    fn hosts_get_a_scheme() {
        assert_eq!(url("example.com"), "https://example.com/");
        assert_eq!(url("docs.rs/regex"), "https://docs.rs/regex");
        assert_eq!(url("localhost:8080"), "http://localhost:8080/");
        assert_eq!(url("192.168.1.10/status"), "http://192.168.1.10/status");
        assert_eq!(url("[::1]:9000"), "http://[::1]:9000/");
    }

    #[test]
    fn everything_else_is_a_search() {
        assert_eq!(
            classify("rust", SEARCH),
            Ok(Target::Url(
                Url::parse("https://www.bing.com/search?q=rust").unwrap()
            ))
        );
        assert_eq!(
            classify("rust book", SEARCH),
            Ok(Target::Url(
                Url::parse("https://www.bing.com/search?q=rust+book").unwrap()
            ))
        );
        assert_eq!(
            search_url(SEARCH, "a&b=c/d").unwrap().as_str(),
            "https://www.bing.com/search?q=a%26b%3Dc%2Fd"
        );
        assert_eq!(
            search_url("http://127.0.0.1:1/s?x={}", "ok")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:1/s?x=ok"
        );
        assert_eq!(
            search_url("http://h/s", "ok").unwrap().as_str(),
            "http://h/sok"
        );
    }

    #[test]
    fn about_pages_and_empty_input() {
        assert_eq!(
            classify("about:home", SEARCH),
            Ok(Target::About("home".into()))
        );
        assert_eq!(
            classify("  About:History ", SEARCH),
            Ok(Target::About("History".into()))
        );
        assert!(classify("   ", SEARCH).is_err());
    }

    #[test]
    fn search_form_follows_the_template() {
        assert_eq!(
            search_form(SEARCH),
            ("https://www.bing.com/search".into(), "q".into())
        );
        assert_eq!(
            search_form("https://e.test/find?term={}"),
            ("https://e.test/find".into(), "term".into())
        );
        assert_eq!(
            search_form("https://e.test/s/{}"),
            ("https://e.test/s/".into(), "q".into())
        );
    }
}

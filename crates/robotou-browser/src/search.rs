//! Web search for the agent. The engine's result page is fetched with the search template and its
//! results are read from the HTML: DuckDuckGo's HTML endpoint (`.result` blocks with `a.result__a`
//! and `.result__snippet`, links through its `uddg` redirect) is understood; any other page gets a
//! generic reading of its external links.

use std::collections::HashSet;

use anyhow::Result;
use scraper::{ElementRef, Html, Selector};
use url::Url;

use crate::address::search_url;
use crate::fetch::{decode, FetchRequest, Fetcher};

/// Results the agent gets when the call does not say.
pub const DEFAULT_RESULTS: usize = 8;
/// The most results the agent gets.
pub const MAX_RESULTS: usize = 20;

/// One result of a search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// The results on a search engine's result page. `base` is the page URL (relative links resolve
/// against it, and its host is the engine's own, which the generic reading skips).
pub fn extract_results(html: &str, base: &Url) -> Vec<SearchResult> {
    let document = Html::parse_document(html);
    let mut results = duckduckgo_results(&document, base);
    if results.is_empty() {
        results = bing_results(&document, base);
    }
    if results.is_empty() {
        results = generic_results(&document, base);
    }
    results
}

/// The page a search engine's redirect link leads to: DuckDuckGo's `/l/?uddg=<url>` and Bing's
/// `/ck/a?…&u=a1<base64url of the url>`. `None` for any other link. Bing answers its redirect
/// with a script, which a text browser cannot run, so the browser follows the target itself.
pub fn unwrap_redirect(url: &Url) -> Option<Url> {
    let host = url.host_str()?;
    let target = if host.ends_with("duckduckgo.com") {
        let (_, value) = url.query_pairs().find(|(k, _)| k == "uddg")?;
        Url::parse(&value).ok()?
    } else if (host == "bing.com" || host.ends_with(".bing.com")) && url.path() == "/ck/a" {
        let (_, value) = url.query_pairs().find(|(k, _)| k == "u")?;
        let encoded = value.strip_prefix("a1")?;
        let bytes = base64url_decode(encoded)?;
        Url::parse(std::str::from_utf8(&bytes).ok()?).ok()?
    } else {
        return None;
    };
    matches!(target.scheme(), "http" | "https").then_some(target)
}

/// Decodes base64url (`-` and `_`), with or without padding.
fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    for c in text.bytes().take_while(|&c| c != b'=') {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    Some(out)
}

/// Runs a search with the engine `template` (`{}` is the query) and formats the first `max`
/// results for the agent. An engine that answers with an error is an error.
pub fn run_search(
    fetcher: &mut Fetcher,
    template: &str,
    query: &str,
    max: usize,
) -> Result<String, String> {
    let url = search_url(template, query)?;
    let resp = fetcher
        .fetch(FetchRequest::get(url))
        .map_err(|e| format!("{e:#}"))?;
    if resp.status >= 400 {
        return Err(format!("the search engine answered HTTP {}", resp.status));
    }
    let html = decode(&resp.body, &resp.content_type, true);
    let results: Vec<SearchResult> = extract_results(&html, &resp.final_url)
        .into_iter()
        .take(max)
        .collect();
    if results.is_empty() {
        return Ok("no results".to_string());
    }
    Ok(format_results(&results))
}

/// The results as numbered entries: title, URL and (when there is one) the snippet, each on its
/// own indented line.
pub fn format_results(results: &[SearchResult]) -> String {
    let mut lines = Vec::new();
    for (i, result) in results.iter().enumerate() {
        let title = if result.title.is_empty() {
            "(untitled)"
        } else {
            result.title.as_str()
        };
        lines.push(format!("{}. {title}", i + 1));
        lines.push(format!("   {}", result.url));
        if !result.snippet.is_empty() {
            lines.push(format!("   {}", result.snippet));
        }
    }
    lines.join("\n")
}

fn duckduckgo_results(document: &Html, base: &Url) -> Vec<SearchResult> {
    let block_sel = selector(".result");
    let link_sel = selector("a.result__a");
    let snippet_sel = selector(".result__snippet");
    let mut out = Vec::new();
    for block in document.select(&block_sel) {
        if block.value().classes().any(|c| c == "result--ad") {
            continue;
        }
        let Some(link) = block.select(&link_sel).next() else {
            continue;
        };
        let Some(url) = result_url(link, base) else {
            continue;
        };
        let snippet = block
            .select(&snippet_sel)
            .next()
            .map(text_of)
            .unwrap_or_default();
        out.push(SearchResult {
            title: text_of(link),
            url,
            snippet,
        });
    }
    if out.is_empty() {
        // Result links without the block markup: the same reading, without snippets.
        for link in document.select(&link_sel) {
            if let Some(url) = result_url(link, base) {
                out.push(SearchResult {
                    title: text_of(link),
                    url,
                    snippet: String::new(),
                });
            }
        }
    }
    out
}

/// Bing's results: `li.b_algo` blocks with the title link in `h2` and the snippet in
/// `.b_caption p`, less its "read more" link.
fn bing_results(document: &Html, base: &Url) -> Vec<SearchResult> {
    let block_sel = selector("li.b_algo");
    let link_sel = selector("h2 a");
    let snippet_sel = selector(".b_caption p");
    let more_sel = selector("a.b_algoReadMore");
    let mut out = Vec::new();
    for block in document.select(&block_sel) {
        let Some(link) = block.select(&link_sel).next() else {
            continue;
        };
        let Some(url) = result_url(link, base) else {
            continue;
        };
        let snippet = block
            .select(&snippet_sel)
            .next()
            .map(|p| {
                let text = text_of(p);
                match p.select(&more_sel).next().map(text_of) {
                    Some(more) if !more.is_empty() => text
                        .strip_suffix(&more)
                        .unwrap_or(&text)
                        .trim_end()
                        .to_string(),
                    _ => text,
                }
            })
            .unwrap_or_default();
        out.push(SearchResult {
            title: text_of(link),
            url,
            snippet,
        });
    }
    out
}

/// Every external link with text, once each, skipping the engine's own host.
fn generic_results(document: &Html, base: &Url) -> Vec<SearchResult> {
    let link_sel = selector("a[href]");
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for link in document.select(&link_sel) {
        let title = text_of(link);
        if title.is_empty() {
            continue;
        }
        let Some(url) = result_url(link, base) else {
            continue;
        };
        if !seen.insert(url.clone()) {
            continue;
        }
        out.push(SearchResult {
            title,
            url,
            snippet: String::new(),
        });
    }
    out
}

/// The real target of a result link, or `None` for links that are not external pages. Links
/// through the engine's redirect are decoded to their target.
fn result_url(link: ElementRef, base: &Url) -> Option<String> {
    let href = link.value().attr("href")?;
    let absolute = base.join(href.trim()).ok()?;
    let target = unwrap_redirect(&absolute).unwrap_or(absolute);
    if !matches!(target.scheme(), "http" | "https") {
        return None;
    }
    if is_engine_host(&target, base) {
        return None;
    }
    Some(target.to_string())
}

/// True for the engine's own pages: its host, or any DuckDuckGo host when the engine is one.
fn is_engine_host(target: &Url, base: &Url) -> bool {
    let (Some(host), Some(engine)) = (target.host_str(), base.host_str()) else {
        return true;
    };
    host == engine || (engine.ends_with("duckduckgo.com") && host.ends_with("duckduckgo.com"))
}

/// The text of an element with its whitespace collapsed.
fn text_of(element: ElementRef) -> String {
    element
        .text()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn selector(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DDG: &str = r#"<html><head><title>rust tui at DuckDuckGo</title></head><body>
<div class="results">
<div class="result results_links results_links_deep web-result">
  <h2 class="result__title"><a rel="nofollow" class="result__a"
     href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fratatui.rs%2F&amp;rut=abc">ratatui &amp;   TUI</a></h2>
  <a class="result__snippet" href="//duckduckgo.com/l/?uddg=x">Build   terminal
     user interfaces in Rust.</a>
</div>
<div class="result result--ad"><a class="result__a" href="https://ads.example/x">Sponsored</a>
  <a class="result__snippet">Buy now</a></div>
<div class="result">
  <h2><a class="result__a" href="https://duckduckgo.com/l/?uddg=https%3A%2F%2Fgithub.com%2Ftui-rs%2Ftui&amp;rut=q">tui-rs</a></h2>
  <a class="result__snippet">The old name.</a>
</div>
<div class="result">
  <h2><a class="result__a" href="/l/?uddg=https%3A%2F%2Fen.wikipedia.org%2Fwiki%2FText_user_interface">Text user interface</a></h2>
</div>
</div>
<a href="/settings">Settings</a>
</body></html>"#;

    fn base() -> Url {
        Url::parse("https://html.duckduckgo.com/html/?q=rust").unwrap()
    }

    #[test]
    fn duckduckgo_results_are_read_with_decoded_links_and_snippets() {
        let got = extract_results(DDG, &base());
        assert_eq!(
            got,
            vec![
                SearchResult {
                    title: "ratatui & TUI".into(),
                    url: "https://ratatui.rs/".into(),
                    snippet: "Build terminal user interfaces in Rust.".into(),
                },
                SearchResult {
                    title: "tui-rs".into(),
                    url: "https://github.com/tui-rs/tui".into(),
                    snippet: "The old name.".into(),
                },
                SearchResult {
                    title: "Text user interface".into(),
                    url: "https://en.wikipedia.org/wiki/Text_user_interface".into(),
                    snippet: String::new(),
                },
            ]
        );
    }

    /// A trimmed Bing result page: two results, an ad-free sidebar link and Bing's own links.
    const BING: &str = r#"<html><body><ol id="b_results">
<li class="b_algo"><div class="b_tpcn"><a class="tilk" href="https://www.bing.com/ck/a?!&amp;&amp;p=1&amp;u=a1aHR0cHM6Ly9ydXN0LWxhbmcub3JnLw&amp;ntb=1"><cite>https://rust-lang.org</cite></a></div>
<h2><a href="https://www.bing.com/ck/a?!&amp;&amp;p=1&amp;u=a1aHR0cHM6Ly9ydXN0LWxhbmcub3JnLw&amp;ntb=1"><strong>Rust</strong> Programming  Language</a></h2>
<div class="b_caption"><p class="b_lineclamp2">Rust is blazingly fast and memory-efficient …<a class="b_algoReadMore" href="https://www.bing.com/ck/a?u=a1x">See more</a></p></div></li>
<li class="b_algo"><h2><a href="https://ratatui.rs/">Ratatui</a></h2></li>
</ol><a href="/search?q=rust&amp;first=11">Next</a></body></html>"#;

    #[test]
    fn bing_results_are_read_with_decoded_links_and_snippets() {
        let base = Url::parse("https://www.bing.com/search?q=rust").unwrap();
        assert_eq!(
            extract_results(BING, &base),
            vec![
                SearchResult {
                    title: "Rust Programming Language".into(),
                    url: "https://rust-lang.org/".into(),
                    snippet: "Rust is blazingly fast and memory-efficient …".into(),
                },
                SearchResult {
                    title: "Ratatui".into(),
                    url: "https://ratatui.rs/".into(),
                    snippet: String::new(),
                },
            ]
        );
    }

    #[test]
    fn redirect_links_are_unwrapped_and_other_links_are_not() {
        let unwrap = |s: &str| unwrap_redirect(&Url::parse(s).unwrap()).map(String::from);
        assert_eq!(
            unwrap("https://www.bing.com/ck/a?!&&p=x&u=a1aHR0cHM6Ly9ydXN0LWxhbmcub3JnL3Rvb2xzL2luc3RhbGwv&ntb=1")
                .as_deref(),
            Some("https://rust-lang.org/tools/install/")
        );
        assert_eq!(
            unwrap("https://duckduckgo.com/l/?uddg=https%3A%2F%2Fratatui.rs%2F&rut=a").as_deref(),
            Some("https://ratatui.rs/")
        );
        assert_eq!(unwrap("https://www.bing.com/search?q=rust"), None);
        assert_eq!(unwrap("https://example.com/ck/a?u=a1aHR0cHM6Ly94Lw"), None);
        // A target that is not a web page is not followed.
        assert_eq!(
            unwrap("https://www.bing.com/ck/a?u=a1amF2YXNjcmlwdDphbGVydCgxKQ"),
            None
        );
    }

    #[test]
    fn base64url_decodes_with_and_without_padding() {
        assert_eq!(base64url_decode("Zm9vYg").unwrap(), b"foob");
        assert_eq!(base64url_decode("Zm9vYg==").unwrap(), b"foob");
        assert_eq!(base64url_decode("_-8").unwrap(), [0xff, 0xef]);
        assert_eq!(base64url_decode("a b"), None);
    }

    #[test]
    fn other_pages_fall_back_to_their_external_links() {
        let html = r#"<html><body>
<a href="/about">About us</a>
<a href="https://example.org/a">First  hit</a>
<a href="https://example.org/a">First hit again</a>
<a href="https://other.test/b">Second</a>
<a href="https://other.test/nolabel"></a>
<a href="mailto:x@y.z">Mail</a>
</body></html>"#;
        let base = Url::parse("https://search.test/?q=x").unwrap();
        let got = extract_results(html, &base);
        let urls: Vec<(&str, &str)> = got
            .iter()
            .map(|r| (r.title.as_str(), r.url.as_str()))
            .collect();
        assert_eq!(
            urls,
            vec![
                ("First hit", "https://example.org/a"),
                ("Second", "https://other.test/b"),
            ]
        );
        assert!(got.iter().all(|r| r.snippet.is_empty()));
    }

    #[test]
    fn formatting_numbers_the_results_and_keeps_snippets_optional() {
        let results = vec![
            SearchResult {
                title: "A".into(),
                url: "https://a.test/".into(),
                snippet: "about a".into(),
            },
            SearchResult {
                title: String::new(),
                url: "https://b.test/".into(),
                snippet: String::new(),
            },
        ];
        assert_eq!(
            format_results(&results),
            "1. A\n   https://a.test/\n   about a\n2. (untitled)\n   https://b.test/"
        );
    }

    #[test]
    fn run_search_reads_the_engine_page_of_a_local_server() {
        crate::testing::install_test_agent();
        let base = crate::testing::serve(|req| {
            if req.target.contains("q=rust") {
                crate::testing::Reply::text(200, DDG)
            } else if req.target.contains("q=boom") {
                crate::testing::Reply::text(503, "busy")
            } else {
                crate::testing::Reply::text(200, "<p>nothing here</p>")
            }
        });
        let template = format!("{base}/html/?q={{}}");
        let mut fetcher = Fetcher::new();
        let text = run_search(&mut fetcher, &template, "rust", 2).unwrap();
        assert!(
            text.starts_with("1. ratatui & TUI\n   https://ratatui.rs/\n   Build terminal"),
            "{text}"
        );
        assert!(text.contains("2. tui-rs"), "{text}");
        assert!(!text.contains("3. "), "max_results caps the list: {text}");
        let one = run_search(&mut fetcher, &template, "rust", 1).unwrap();
        assert_eq!(one.matches("https://").count(), 1, "{one}");
        assert_eq!(
            run_search(&mut fetcher, &template, "nothing", 8).unwrap(),
            "no results"
        );
        let err = run_search(&mut fetcher, &template, "boom", 8).unwrap_err();
        assert_eq!(err, "the search engine answered HTTP 503");
        assert!(run_search(&mut fetcher, "ftp://x/{}", "a", 8).is_err());
    }
}

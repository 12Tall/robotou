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
    let results = duckduckgo_results(&document, base);
    if results.is_empty() {
        generic_results(&document, base)
    } else {
        results
    }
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
/// through the engine's `uddg` redirect are decoded to their target.
fn result_url(link: ElementRef, base: &Url) -> Option<String> {
    let href = link.value().attr("href")?;
    let absolute = base.join(href.trim()).ok()?;
    let target = match absolute.query_pairs().find(|(k, _)| k == "uddg") {
        Some((_, value)) => Url::parse(&value).ok()?,
        None => absolute,
    };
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

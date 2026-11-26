//! Reading a page for the agent: the page laid out as plain text with its links numbered, and the
//! links listed after the text. Only `http` and `https` pages are read.

use url::Url;

use crate::fetch::{FetchRequest, Fetcher, Response};
use crate::layout::{Doc, Link};
use crate::pane::{layout_raw, Raw};

/// Columns the agent's page text wraps to.
pub const READ_WIDTH: u16 = 100;
/// Links listed after the text; the rest are counted.
pub const MAX_LINKS: usize = 200;

/// A page read for the agent: the text it gets, and the response so the page can be shown too.
pub struct PageRead {
    pub text: String,
    pub response: Response,
}

/// Fetches `url` and returns its text. A non-web URL is refused before anything is requested, and
/// an HTTP error status is an error.
pub fn read_page(fetcher: &mut Fetcher, url: &str) -> Result<PageRead, String> {
    let url = Url::parse(url.trim()).map_err(|e| format!("bad URL {url}: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "only http and https pages can be read, not {}:",
            url.scheme()
        ));
    }
    let response = fetcher
        .fetch(FetchRequest::get(url))
        .map_err(|e| format!("{e:#}"))?;
    if response.status >= 400 {
        return Err(format!(
            "HTTP {} for {}",
            response.status, response.final_url
        ));
    }
    let doc = layout_raw(&Raw::from_response(response.clone()), READ_WIDTH);
    let mut text = String::new();
    if !doc.title.trim().is_empty() {
        text.push_str(&format!("Title: {}\n", doc.title.trim()));
    }
    text.push_str(&format!("URL: {}\n\n", response.final_url));
    text.push_str(&page_text(&doc));
    Ok(PageRead { text, response })
}

/// The text of a laid-out page followed by its links, `[n] url`, in number order. At most
/// [`MAX_LINKS`] links are listed.
pub fn page_text(doc: &Doc) -> String {
    let mut out = doc.plain_text();
    if doc.links.is_empty() {
        return out;
    }
    let mut links: Vec<&Link> = doc.links.iter().collect();
    links.sort_by_key(|link| link.n);
    out.push_str("\n\nLinks:");
    for link in links.iter().take(MAX_LINKS) {
        out.push_str(&format!("\n[{}] {}", link.n, link.href));
    }
    if links.len() > MAX_LINKS {
        out.push_str(&format!("\n… {} more links", links.len() - MAX_LINKS));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::layout_text;

    #[test]
    fn links_are_listed_after_the_text_in_number_order() {
        let html = "<title>Doc</title><p>Start <a href=\"/one\">first</a> and \
                    <a href=\"https://b.test/two\">second</a>.</p>";
        let base = Url::parse("https://a.test/dir/").unwrap();
        let doc = crate::layout::layout(html, &base, 100);
        let text = page_text(&doc);
        let (body, links) = text.split_once("\n\nLinks:\n").expect("links section");
        assert!(body.contains("[1]") && body.contains("[2]"), "{body}");
        assert_eq!(links, "[1] https://a.test/one\n[2] https://b.test/two");
    }

    #[test]
    fn long_link_lists_are_cut_with_a_count() {
        let mut text = String::new();
        for i in 0..(MAX_LINKS + 3) {
            text.push_str(&format!("<a href=\"/p{i}\">x{i}</a> "));
        }
        let base = Url::parse("https://a.test/").unwrap();
        let doc = crate::layout::layout(&text, &base, 100);
        let out = page_text(&doc);
        assert_eq!(out.matches("\n[").count(), MAX_LINKS);
        assert!(out.ends_with("… 3 more links"), "{out}");
    }

    #[test]
    fn a_page_without_links_has_no_links_section() {
        let doc = layout_text("just words", 80);
        assert_eq!(page_text(&doc), "just words");
    }

    #[test]
    fn non_web_urls_are_refused_before_any_request() {
        let mut fetcher = Fetcher::new();
        for url in [
            "file:///etc/hosts",
            "about:home",
            "ftp://x.test/a",
            "nonsense",
        ] {
            let err = read_page(&mut fetcher, url).err().expect("refused");
            assert!(
                err.contains("only http and https") || err.contains("bad URL"),
                "{url}: {err}"
            );
        }
    }

    #[test]
    fn a_page_is_read_as_text_with_its_links_and_title() {
        crate::testing::install_test_agent();
        let base = crate::testing::serve(|req| {
            match req.target.as_str() {
            "/page" => crate::testing::Reply::text(
                200,
                "<title>Fixture</title><h1>Heading</h1><p>Body with <a href=\"/docs\">docs</a>.</p>",
            ),
            "/gone" => crate::testing::Reply::text(404, "<title>Gone</title>"),
            _ => crate::testing::Reply::text(500, "unexpected"),
        }
        });
        let mut fetcher = Fetcher::new();
        let read = read_page(&mut fetcher, &format!("{base}/page")).expect("read");
        assert!(
            read.text.starts_with("Title: Fixture\nURL: "),
            "{}",
            read.text
        );
        assert!(read.text.contains("Heading"), "{}", read.text);
        assert!(read.text.contains("[1]"), "{}", read.text);
        assert!(
            read.text.ends_with(&format!("\n\nLinks:\n[1] {base}/docs")),
            "{}",
            read.text
        );
        assert_eq!(read.response.status, 200);
        let err = read_page(&mut fetcher, &format!("{base}/gone"))
            .err()
            .expect("404");
        assert!(err.starts_with("HTTP 404 for "), "{err}");
    }
}

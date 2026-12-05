//! The `about:` pages the browser generates itself. They are plain HTML run through the same
//! layout as fetched pages, so their links and forms work like any other.

use robotou_core::t;

use crate::address::search_form;

/// How many recent pages `about:home` lists.
pub const RECENT_ON_HOME: usize = 20;

/// The HTML of `about:<name>`, or `None` for a name the browser does not know. `history` is
/// newest first, as `(url, title)`.
pub fn page(name: &str, search_template: &str, history: &[(String, String)]) -> Option<String> {
    match name.trim_end_matches('/').to_ascii_lowercase().as_str() {
        "home" | "" => Some(home(search_template, history)),
        "history" => Some(list_page(
            &t!("History"),
            &t!("All pages visited, newest first."),
            history,
            &t!("No pages visited yet."),
        )),
        "blank" => Some(document(&t!("Blank"), "")),
        _ => None,
    }
}

fn home(search_template: &str, history: &[(String, String)]) -> String {
    let (action, field) = search_form(search_template);
    let mut body = String::new();
    body.push_str("<h1>robotou</h1>\n");
    body.push_str(&format!(
        "<form action=\"{}\" method=\"get\"><label>{search} <input type=\"text\" name=\"{}\"></label> <input type=\"submit\" value=\"{search}\"></form>\n",
        escape(&action),
        escape(&field),
        search = escape(&t!("Search"))
    ));
    let recent = &history[..history.len().min(RECENT_ON_HOME)];
    body.push_str(&format!("<h2>{}</h2>\n", escape(&t!("Recent"))));
    body.push_str(&link_list(recent, &t!("No pages visited yet.")));
    document(&t!("Home"), &body)
}

fn list_page(title: &str, intro: &str, items: &[(String, String)], empty: &str) -> String {
    let body = format!(
        "<h1>{}</h1>\n<p>{}</p>\n{}",
        escape(title),
        escape(intro),
        link_list(items, empty)
    );
    document(title, &body)
}

fn link_list(items: &[(String, String)], empty: &str) -> String {
    if items.is_empty() {
        return format!("<p>{}</p>\n", escape(empty));
    }
    let mut out = String::from("<ol>\n");
    for (url, title) in items {
        let label = if title.trim().is_empty() {
            url.as_str()
        } else {
            title.as_str()
        };
        out.push_str(&format!(
            "<li><a href=\"{}\">{}</a></li>\n",
            escape(url),
            escape(label)
        ));
    }
    out.push_str("</ol>\n");
    out
}

fn document(title: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>{}</title></head>\n<body>\n{}</body></html>\n",
        escape(title),
        body
    )
}

/// Escapes text for an HTML text node or a double-quoted attribute.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_has_a_search_form_and_recent_links() {
        let history: Vec<(String, String)> = (0..25)
            .map(|i| (format!("https://e.test/{i}"), format!("Page <{i}>")))
            .collect();
        let html = page("home", "https://s.test/find?term={}", &history).unwrap();
        assert!(html.contains("action=\"https://s.test/find\""));
        assert!(html.contains("name=\"term\""));
        assert!(html.contains("href=\"https://e.test/19\""));
        assert!(
            !html.contains("href=\"https://e.test/20\""),
            "only 20 recent"
        );
        assert!(html.contains("Page &lt;3&gt;"));
    }

    #[test]
    fn history_lists_everything_and_unknown_names_are_none() {
        let history = vec![("https://a.test/".to_string(), String::new())];
        let html = page("history", "x{}", &history).unwrap();
        assert!(html.contains("href=\"https://a.test/\">https://a.test/<"));
        assert!(page("nope", "x{}", &history).is_none());
        assert!(page("blank", "x{}", &[])
            .unwrap()
            .contains("<title>Blank</title>"));
    }
}

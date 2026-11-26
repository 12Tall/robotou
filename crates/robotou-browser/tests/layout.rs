//! Layout fixtures: articles, tables, forms and search results, plus focused inline cases.

use ratatui::style::{Color, Modifier, Style};
use robotou_browser::{layout, layout_text, Doc, FieldKind, FormMethod, Method};
use url::Url;

const BASE: &str = "https://example.test/articles/ownership";

fn base() -> Url {
    Url::parse(BASE).expect("base url")
}

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

fn page(name: &str, width: u16) -> Doc {
    layout(&fixture(name), &base(), width)
}

fn html(src: &str, width: u16) -> Doc {
    layout(src, &base(), width)
}

fn lines(doc: &Doc) -> Vec<String> {
    doc.lines.iter().map(|l| l.text()).collect()
}

fn line_of(doc: &Doc, prefix: &str) -> usize {
    doc.lines
        .iter()
        .position(|l| l.text().starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starting with {prefix:?} in {:#?}", lines(doc)))
}

/// Style of the first span whose text is exactly `text`.
fn style_of(doc: &Doc, text: &str) -> Style {
    doc.lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .find(|(t, _, _)| t == text)
        .map(|(_, s, _)| *s)
        .unwrap_or_else(|| panic!("no span {text:?}"))
}

/// No two blank lines in a row, and no blank line first or last.
fn assert_tidy(doc: &Doc) {
    let text = lines(doc);
    assert!(
        !text.first().is_some_and(|l| l.trim().is_empty()),
        "leading blank"
    );
    assert!(
        !text.last().is_some_and(|l| l.trim().is_empty()),
        "trailing blank"
    );
    for pair in text.windows(2) {
        assert!(
            !(pair[0].trim().is_empty() && pair[1].trim().is_empty()),
            "double blank around {pair:?}"
        );
    }
}

fn field_named<'a>(doc: &'a Doc, name: &str, nth: usize) -> (usize, &'a robotou_browser::Field) {
    doc.fields
        .iter()
        .enumerate()
        .filter(|(_, f)| f.name.as_deref() == Some(name))
        .nth(nth)
        .unwrap_or_else(|| panic!("no field {name}#{nth}"))
}

#[test]
fn article_title_and_hidden_content() {
    let doc = page("article.html", 80);
    assert_eq!(doc.title, "The Rust Book — an article");
    let text = doc.plain_text();
    for hidden in [
        "should not show",
        "color: red",
        "invisible span",
        "Hidden paragraph",
        "Aria hidden",
        "No script text",
    ] {
        assert!(!text.contains(hidden), "{hidden:?} should not be shown");
    }
    assert!(text.contains("Footer line"));
    assert_tidy(&doc);
}

#[test]
fn article_paragraphs_collapse_whitespace_and_wrap() {
    let doc = page("article.html", 80);
    let text = lines(&doc);
    assert_eq!(text[0], "Home[1] | Docs[2]");
    assert_eq!(text[2], "Ownership in Rust");
    let para = line_of(&doc, "Rust uses ownership");
    assert_eq!(
        text[para],
        "Rust uses ownership to manage memory. Each value has a single owner, and the"
    );
    assert_eq!(
        text[para + 1],
        "value is dropped when the owner goes out of scope. See the chapter on"
    );
    assert_eq!(text[para + 2], "ownership[3] for details.");
    assert!(text
        .iter()
        .all(|l| l.width() <= 80 || l.starts_with("fn main") || l.starts_with("    ")));
}

trait Width {
    fn width(&self) -> usize;
}

impl Width for String {
    fn width(&self) -> usize {
        unicode_width::UnicodeWidthStr::width(self.as_str())
    }
}

#[test]
fn article_links_are_numbered_with_resolved_hrefs() {
    let doc = page("article.html", 80);
    let got: Vec<(usize, String, String)> = doc
        .links
        .iter()
        .map(|l| (l.n, l.href.to_string(), l.text.clone()))
        .collect();
    let want = vec![
        (1, "https://example.test/".to_string(), "Home".to_string()),
        (
            2,
            "https://example.test/docs/".to_string(),
            "Docs".to_string(),
        ),
        (
            3,
            "https://example.test/docs/ownership.html".to_string(),
            "the chapter on ownership".to_string(),
        ),
        (
            4,
            "https://example.org/q?a=1&b=2".to_string(),
            "step link".to_string(),
        ),
        (5, "https://example.test/big".to_string(), String::new()),
        (
            6,
            "https://example.test/articles/ownership#section-2".to_string(),
            "jump".to_string(),
        ),
    ];
    assert_eq!(got, want);
    // javascript: links keep their text but get no number.
    assert!(doc.plain_text().contains("script link"));
    assert!(doc.links.iter().all(|l| l.text != "script link"));
}

#[test]
fn link_positions_cover_text_and_marker_and_wrap_into_segments() {
    let doc = page("article.html", 80);
    let link3 = doc.link(3).expect("link 3");
    assert_eq!(link3.segments.len(), 2, "the link wraps onto a second line");
    assert_eq!(link3.line, line_of(&doc, "value is dropped"));
    assert_eq!(link3.cols, 55..69);
    assert_eq!(link3.segments[1], (link3.line + 1, 0..12));
    let link4 = doc.link(4).expect("link 4");
    assert_eq!(
        doc.lines[link4.line].text().get(link4.cols.clone()),
        Some("step link[4]")
    );
    let spans: Vec<_> = doc.lines[link4.line]
        .spans
        .iter()
        .filter(|(_, _, r)| *r == Some(robotou_browser::SpanRef::Link(4)))
        .collect();
    assert_eq!(spans.len(), 2, "text and marker have different styles");
}

#[test]
fn article_anchors_point_at_their_lines() {
    let doc = page("article.html", 80);
    assert_eq!(doc.anchors["section-2"], line_of(&doc, "Lists"));
    assert_eq!(doc.anchors["top"], line_of(&doc, "Visible end."));
}

#[test]
fn article_lists_indent_and_number() {
    let doc = page("article.html", 80);
    let text = lines(&doc);
    let stack = line_of(&doc, "• Stack values are copied.");
    assert_eq!(
        text[stack + 1],
        "  • Nested item with a longer text that will need to wrap across the line at"
    );
    assert_eq!(text[stack + 2], "    eighty columns wide.");
    assert!(text.contains(&"• Heap values are moved.".to_string()));
    assert!(
        text.contains(&"3. Third step".to_string()),
        "ol start is respected"
    );
    assert!(text.contains(&"4. Fourth step link[4]".to_string()));
}

#[test]
fn article_blockquote_bar_and_pre() {
    let doc = page("article.html", 80);
    let text = lines(&doc);
    let quote = line_of(&doc, "│ Memory safety");
    assert_eq!(text[quote], "│ Memory safety without a garbage collector.");
    assert_eq!(text[quote + 1], "│");
    assert_eq!(text[quote + 2], "│ Second quoted paragraph.");
    let code = line_of(&doc, "fn main() {");
    assert_eq!(
        text[code + 1],
        "    let s = String::from(\"hi\");   // owned"
    );
    assert_eq!(text[code + 2], "    println!(\"{}\", s);");
    assert_eq!(text[code + 3], "}");
}

#[test]
fn article_images_hr_and_definition_list() {
    let doc = page("article.html", 80);
    let text = doc.plain_text();
    assert!(text.contains("Logo: [img: Rust logo] and a decorative . Linked image: [5]."));
    let rule = "─".repeat(80);
    assert!(lines(&doc).contains(&rule), "hr is a full-width rule");
    assert!(lines(&doc).contains(&"Term".to_string()));
    assert!(lines(&doc).contains(&"  Definition text that is indented.".to_string()));
    assert_eq!(style_of(&doc, "Term").add_modifier, Modifier::BOLD);
}

#[test]
fn article_styles() {
    let doc = page("article.html", 80);
    let h1 = style_of(&doc, "Ownership in Rust");
    assert!(h1
        .add_modifier
        .contains(Modifier::BOLD | Modifier::UNDERLINED));
    assert_eq!(style_of(&doc, "Lists").add_modifier, Modifier::BOLD);
    assert_eq!(style_of(&doc, "ownership").add_modifier, Modifier::BOLD);
    assert!(style_of(&doc, "read-only")
        .add_modifier
        .contains(Modifier::ITALIC));
    assert_eq!(
        style_of(&doc, "&T").fg,
        Some(Color::Green),
        "code uses the theme's string colour"
    );
    let docs = style_of(&doc, "Docs");
    assert_eq!(docs.fg, Some(Color::Blue));
    assert!(docs.add_modifier.contains(Modifier::UNDERLINED));
    assert!(style_of(&doc, "[2]").add_modifier.contains(Modifier::DIM));
    let code = style_of(&doc, "fn main() {");
    assert_eq!(code.bg, Some(Color::Indexed(236)), "pre has a background");
}

#[test]
fn table_grid_with_caption_header_rule_and_wrapped_cell() {
    let doc = page("table.html", 80);
    let text = lines(&doc);
    let caption = line_of(&doc, "Quarterly figures");
    assert_eq!(
        text[caption + 1],
        "Name                                                               │ Qty │ Price"
    );
    let rule = [66usize, 3, 5].map(|w| "─".repeat(w)).join("─┼─");
    assert_eq!(text[caption + 2], rule);
    assert_eq!(
        unicode_width::UnicodeWidthStr::width(text[caption + 2].as_str()),
        80
    );
    let creme = line_of(&doc, "Crème brûlée");
    assert!(text[creme].ends_with("│ 12  │ 4.50"), "{:?}", text[creme]);
    assert!(text[creme + 2].starts_with("its column"));
    assert_tidy(&doc);
    // Header cells are bold.
    assert_eq!(style_of(&doc, "Name").add_modifier, Modifier::BOLD);
}

#[test]
fn narrow_table_falls_back_to_labelled_lines() {
    let doc = page("table.html", 20);
    let text = lines(&doc);
    assert!(text.contains(&"Name: Apple".to_string()));
    assert!(text.contains(&"Qty: 3".to_string()));
    assert!(text.contains(&"Price: 1.20".to_string()));
    assert!(text.contains(&"Name: Crème brûlée".to_string()));
    assert!(text
        .iter()
        .all(|l| unicode_width::UnicodeWidthStr::width(l.as_str()) <= 20));
    assert_tidy(&doc);
}

#[test]
fn table_without_headers_is_labelled_by_column_number_when_narrow() {
    let row =
        "<tr><td>a</td><td>b</td><td>c</td><td>d</td><td>e</td><td>f</td><td>g</td><td>h</td></tr>";
    let doc = html(&format!("<table>{row}</table>"), 40);
    assert!(lines(&doc).contains(&"col 1: a".to_string()));
    assert!(lines(&doc).contains(&"col 8: h".to_string()));
}

#[test]
fn form_fields_are_numbered_and_drawn() {
    let doc = page("form.html", 80);
    let text = lines(&doc);
    let user = field_named(&doc, "user", 0).1;
    assert_eq!((user.n, user.kind), (1, FieldKind::Text));
    assert_eq!(field_named(&doc, "pw", 0).1.kind, FieldKind::Password);
    assert_eq!(
        field_named(&doc, "csrf", 0).1.n,
        0,
        "hidden fields are not numbered"
    );
    assert_eq!(field_named(&doc, "q", 0).1.n, 12);
    assert_eq!(doc.field(9).expect("field 9").value, "Log in");
    assert!(!doc.plain_text().contains("tok123"));
    assert!(text.contains(&format!(
        "User [alice{}] Password [{}{}] [x] Remember me [ ] Newsletter ( )",
        "_".repeat(7),
        "*".repeat(6),
        "_".repeat(6)
    )));
    assert!(
        text.contains(&"Free (•) Pro [France ▾] […] [ Log in ] [ Cancel ] [ Help ]".to_string())
    );
    assert!(text.contains(&format!("[{}] [ Go ]", "_".repeat(12))));
    assert!(
        !doc.plain_text().contains("Germany"),
        "options are not listed"
    );
    assert!(
        !doc.plain_text().contains("Hello"),
        "textarea text is not drawn"
    );
    assert_tidy(&doc);
}

#[test]
fn form_post_submission_with_submitter() {
    let doc = page("form.html", 80);
    assert_eq!(doc.forms.len(), 2);
    let form = &doc.forms[0];
    assert_eq!(form.method, FormMethod::Post);
    assert_eq!(form.action.as_str(), "https://example.test/login");
    let req = form.submission(&doc.fields, Some(9));
    assert_eq!(req.url.as_str(), "https://example.test/login");
    assert_eq!(
        req.method,
        Method::Post {
            form: vec![
                ("user".into(), "alice".into()),
                ("pw".into(), "secret".into()),
                ("csrf".into(), "tok123".into()),
                ("remember".into(), "yes".into()),
                ("plan".into(), "pro".into()),
                ("country".into(), "fr".into()),
                ("note".into(), "Hello\nworld".into()),
                ("action".into(), "Log in".into()),
            ]
        }
    );
    let cancel = form.submission(&doc.fields, Some(10));
    let Method::Post { form: pairs } = cancel.method else {
        panic!("post")
    };
    assert!(pairs.contains(&("action".into(), "Cancel".into())));
    assert!(!pairs.contains(&("action".into(), "Log in".into())));
    let none = form.submission(&doc.fields, None);
    let Method::Post { form: pairs } = none.method else {
        panic!("post")
    };
    assert!(
        pairs.iter().all(|(k, _)| k != "action"),
        "no submitter, no button"
    );
}

#[test]
fn form_submission_uses_edited_state() {
    let doc = page("form.html", 80);
    let mut fields = doc.fields.clone();
    let user = field_named(&doc, "user", 0).0;
    let remember = field_named(&doc, "remember", 0).0;
    let news = field_named(&doc, "news", 0).0;
    let pro = field_named(&doc, "plan", 1).0;
    let free = field_named(&doc, "plan", 0).0;
    let country = field_named(&doc, "country", 0).0;
    fields[user].value = "bob".into();
    fields[remember].checked = false;
    fields[news].checked = true;
    fields[pro].checked = false;
    fields[free].checked = true;
    fields[country].selected = 0;
    let req = doc.forms[0].submission(&fields, Some(9));
    let Method::Post { form: pairs } = req.method else {
        panic!("post")
    };
    assert!(pairs.contains(&("user".into(), "bob".into())));
    assert!(
        !pairs.iter().any(|(k, _)| k == "remember"),
        "unchecked box is left out"
    );
    assert!(
        pairs.contains(&("news".into(), "on".into())),
        "checkbox without value sends on"
    );
    assert!(pairs.contains(&("plan".into(), "free".into())));
    assert!(pairs.contains(&("country".into(), "de".into())));
}

#[test]
fn get_form_puts_fields_in_the_query() {
    let doc = page("form.html", 80);
    let form = &doc.forms[1];
    assert_eq!(form.method, FormMethod::Get);
    let mut fields = doc.fields.clone();
    let q = field_named(&doc, "q", 0).0;
    fields[q].value = "rust lang & more".into();
    let req = form.submission(&fields, Some(13));
    assert_eq!(
        req.url.as_str(),
        "https://example.test/search?q=rust+lang+%26+more"
    );
    assert_eq!(req.method, Method::Get);
    let empty = form.submission(&doc.fields, None);
    assert_eq!(empty.url.as_str(), "https://example.test/search?q=");
    assert_eq!(doc.fields[13].kind, FieldKind::Submit);
}

#[test]
fn search_results_resolve_against_base_href() {
    let doc = page("search.html", 80);
    assert_eq!(doc.title, "Results");
    let hrefs: Vec<String> = doc.links.iter().map(|l| l.href.to_string()).collect();
    assert_eq!(
        hrefs,
        vec![
            "https://search.example.test/results/page1.html",
            "https://other.example.test/two",
            "https://search.example.test/up.html",
        ]
    );
    assert_eq!(lines(&doc)[0], "First result[1]");
    assert_tidy(&doc);
}

#[test]
fn whitespace_and_blank_lines() {
    let doc = html("<p>  a \n\t b   <b> c </b> </p>", 80);
    assert_eq!(lines(&doc), vec!["a b c"]);
    let doc = html(
        "<p>a</p><p></p><p>b</p><div></div><h2>c</h2><div><p>d</p></div>",
        80,
    );
    assert_eq!(lines(&doc), vec!["a", "", "b", "", "c", "", "d"]);
    let doc = html("a<br><br>b", 80);
    assert_eq!(lines(&doc), vec!["a", "", "b"]);
    assert_tidy(&doc);
}

#[test]
fn cjk_text_wraps_by_display_width() {
    let doc = html("<p>中文字符串中文字符串中文字符串</p>", 10);
    assert_eq!(lines(&doc), vec!["中文字符串", "中文字符串", "中文字符串"]);
    for line in lines(&doc) {
        assert!(unicode_width::UnicodeWidthStr::width(line.as_str()) <= 10);
    }
}

#[test]
fn pre_is_not_wrapped_and_drops_the_first_newline() {
    let long = "0123456789".repeat(4);
    let doc = html(&format!("<pre>\n  {long}\n</pre>"), 10);
    assert_eq!(lines(&doc), vec![format!("  {long}")]);
}

#[test]
fn images_without_alt_and_javascript_links() {
    let doc = html(
        r#"<p><img src="a.png"> <a href="javascript:go()">go</a> <a href="/x"><img src="b.png"></a></p>"#,
        80,
    );
    assert_eq!(lines(&doc), vec!["[img] go [1]"]);
    assert_eq!(doc.links.len(), 1);
    assert_eq!(doc.links[0].text, "");
}

#[test]
fn layout_text_keeps_indent_and_wraps() {
    let doc = layout_text("  indented long line that should wrap nicely\n\nplain", 16);
    let text = lines(&doc);
    assert_eq!(text[0], "  indented long");
    assert!(text[1].starts_with("  "), "{text:?}");
    assert!(text
        .iter()
        .all(|l| unicode_width::UnicodeWidthStr::width(l.as_str()) <= 16));
    assert!(text.contains(&String::new()));
    assert_eq!(text.last().map(String::as_str), Some("plain"));
    assert!(doc.links.is_empty() && doc.fields.is_empty());
}

#[test]
fn article_snapshot_at_80_columns() {
    insta::assert_snapshot!("article_80", page("article.html", 80).plain_text());
}

#[test]
fn table_snapshot_at_80_columns() {
    insta::assert_snapshot!("table_80", page("table.html", 80).plain_text());
}

//! Pane tests against a local test server: navigation, links, hints, history, tabs, fragments,
//! forms, find, about pages, errors, re-layout and sessions. Nothing reaches the internet.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use robotou_core::{Ctx, Handled, Pane, PaneEvent, Request};

use super::*;
use crate::testing::{install_test_agent, serve, Reply, Req};

const W: u16 = 60;
const H: u16 = 20;

const HOME: &str = "<title>Home page</title><h1>Welcome</h1>\
<p><a href=\"/two\">Two</a> and <a href=\"/long\">Long</a></p>";

const FORM: &str = "<title>Form</title><form action=\"/search\" method=\"get\">\
<input type=\"text\" name=\"q\"><input type=\"checkbox\" name=\"c\" value=\"yes\" checked>\
<input type=\"radio\" name=\"r\" value=\"a\"> <input type=\"radio\" name=\"r\" value=\"b\" checked>\
<select name=\"s\"><option value=\"x\">X</option><option value=\"y\">Y</option></select>\
<input type=\"submit\" name=\"go\" value=\"Go\"></form>";

const POST_FORM: &str = "<title>Post form</title><form action=\"/echo\" method=\"post\">\
<input type=\"text\" name=\"q\"><input type=\"submit\" name=\"go\" value=\"Go\"></form>";

/// A server with the pages the tests use. The counter counts every request.
fn site() -> (String, Arc<AtomicUsize>) {
    install_test_agent();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let base = serve(move |req: &Req| {
        counter.fetch_add(1, Ordering::SeqCst);
        route(req)
    });
    (base, hits)
}

fn route(req: &Req) -> Reply {
    let path = req.target.split('?').next().unwrap_or("/");
    match path {
        "/" => Reply::text(200, HOME),
        "/two" => Reply::text(200, "<title>Two</title><h1>Two</h1><p>Second page</p>"),
        "/long" => {
            let mut body = String::from("<title>Long</title>");
            for i in 0..60 {
                let word = if i == 3 || i == 30 || i == 50 {
                    " needle"
                } else {
                    ""
                };
                body.push_str(&format!("<p>row {i}{word}</p>"));
            }
            Reply::text(200, &body)
        }
        "/fragment" => {
            let mut body =
                String::from("<title>Fragment</title><a href=\"#sec\">jump to section</a>");
            for i in 0..40 {
                body.push_str(&format!("<p>para {i}</p>"));
            }
            body.push_str("<h2 id=\"sec\">Section</h2><p>the end</p>");
            Reply::text(200, &body)
        }
        "/form" => Reply::text(200, FORM),
        "/postform" => Reply::text(200, POST_FORM),
        "/echo" => {
            let body = String::from_utf8_lossy(&req.body).into_owned();
            Reply::text(200, &format!("<title>Echo</title><pre>{body}</pre>"))
        }
        "/search" => Reply::text(200, "<title>Results</title><p>results here</p>"),
        "/missing" => Reply::text(404, "<title>Gone</title><p>nothing here</p>"),
        "/redirect" => Reply::redirect(302, "/two"),
        "/wide" => Reply::text(200, &format!("<pre>{}</pre>", "x".repeat(200))),
        "/binary" => Reply::bytes(200, vec![0x89, b'P', b'N', b'G', 0, 1, 2, 3])
            .with_header("content-type", "image/png"),
        "/text" => Reply::bytes(200, b"plain text line\n".to_vec())
            .with_header("content-type", "text/plain; charset=utf-8"),
        _ => Reply::text(404, "<title>Not found</title>"),
    }
}

fn key(pane: &mut BrowserPane, code: KeyCode, mods: KeyModifiers) -> Ctx {
    let mut ctx = Ctx::new();
    let key = KeyEvent::new(code, mods);
    if pane.popup_key(key, &mut ctx) == Handled::No {
        pane.handle_key(key, &mut ctx);
    }
    ctx
}

fn press(pane: &mut BrowserPane, code: KeyCode) -> Ctx {
    key(pane, code, KeyModifiers::NONE)
}

fn type_text(pane: &mut BrowserPane, text: &str) {
    for c in text.chars() {
        press(pane, KeyCode::Char(c));
    }
}

/// Polls until no tab is loading, or fails after five seconds.
fn settle(pane: &mut BrowserPane) {
    let start = Instant::now();
    loop {
        pane.tick();
        if !pane.tabs().iter().any(PageTab::is_loading) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "page did not load"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn open(pane: &mut BrowserPane, url: &str) {
    let mut ctx = Ctx::new();
    assert!(pane.run_command("browser.open", &[url.to_string()], &mut ctx));
    settle(pane);
}

/// Draws the pane at `width` x `height` and returns the rows as text.
fn draw(pane: &mut BrowserPane, width: u16, height: u16) -> Vec<String> {
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    pane.render(area, &mut buf, true, &mut Vec::new());
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect()
}

fn screen(pane: &mut BrowserPane) -> String {
    draw(pane, W, H).join("\n")
}

fn url_of(pane: &BrowserPane) -> String {
    pane.current_url()
}

fn item_pos(pane: &BrowserPane, n: usize) -> (usize, usize) {
    let doc = pane.active_tab().doc.as_ref().expect("a loaded page");
    let link = doc.link(n).expect("link");
    (link.line, link.cols.start)
}

fn field(pane: &BrowserPane, n: usize) -> crate::layout::Field {
    pane.active_tab()
        .doc
        .as_ref()
        .and_then(|d| d.field(n).cloned())
        .expect("field")
}

#[test]
fn navigate_loads_and_draws_the_page() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    let rows = draw(&mut pane, W, H);
    assert!(rows[0].contains("Home page"), "tab title: {}", rows[0]);
    assert!(
        rows[1].contains(&format!("{base}/")),
        "address: {}",
        rows[1]
    );
    assert!(rows[0].contains('+'), "the + button");
    assert!(screen(&mut pane).contains("Welcome"));
}

#[test]
fn number_then_enter_follows_a_link() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    type_text(&mut pane, "1");
    assert_eq!(pane.status().as_deref(), Some("go to [1]"));
    press(&mut pane, KeyCode::Enter);
    settle(&mut pane);
    assert!(url_of(&pane).ends_with("/two"), "{}", url_of(&pane));
}

#[test]
fn tab_selects_a_link_and_enter_follows_it() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    draw(&mut pane, W, H);
    press(&mut pane, KeyCode::Tab);
    assert!(
        pane.status().unwrap_or_default().contains("/two"),
        "{:?}",
        pane.status()
    );
    press(&mut pane, KeyCode::Tab);
    press(&mut pane, KeyCode::BackTab);
    press(&mut pane, KeyCode::Enter);
    settle(&mut pane);
    assert!(url_of(&pane).ends_with("/two"));
}

#[test]
fn hint_letters_follow_a_link() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    draw(&mut pane, W, H);
    press(&mut pane, KeyCode::Char('f'));
    assert!(pane.wants_esc());
    assert!(pane.status().unwrap_or_default().starts_with("hint:"));
    press(&mut pane, KeyCode::Char('x'));
    assert!(
        pane.hints.is_none(),
        "a letter that names nothing cancels the hints"
    );
    press(&mut pane, KeyCode::Char('f'));
    press(&mut pane, KeyCode::Char('a'));
    settle(&mut pane);
    assert!(url_of(&pane).ends_with("/two"));
    assert!(!pane.wants_esc());
}

#[test]
fn back_and_forward_restore_the_scroll_position() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/long"));
    draw(&mut pane, W, H);
    for _ in 0..5 {
        press(&mut pane, KeyCode::Down);
    }
    assert_eq!(pane.active_tab().scroll, 5);
    open(&mut pane, &format!("{base}/two"));
    press(&mut pane, KeyCode::Char('b'));
    settle(&mut pane);
    assert!(url_of(&pane).ends_with("/long"));
    assert_eq!(pane.active_tab().scroll, 5);
    press(&mut pane, KeyCode::Char('B'));
    settle(&mut pane);
    assert!(url_of(&pane).ends_with("/two"));
}

#[test]
fn shift_digit_and_middle_click_open_background_tabs() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    press(&mut pane, KeyCode::Char('!'));
    assert_eq!(pane.tabs().len(), 2);
    assert_eq!(pane.active_index(), 0, "the page stays in front");
    settle(&mut pane);
    assert!(pane.tabs()[1].current().url.as_str().ends_with("/two"));

    draw(&mut pane, W, H);
    let (line, col) = item_pos(&pane, 2);
    let mouse = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Middle),
        column: col as u16,
        row: 2 + line as u16,
        modifiers: KeyModifiers::NONE,
    };
    pane.handle_mouse(mouse, &mut Ctx::new());
    assert_eq!(pane.tabs().len(), 3);
    assert_eq!(pane.active_index(), 0);
    settle(&mut pane);
    assert!(pane.tabs()[2].current().url.as_str().ends_with("/long"));
}

#[test]
fn clicking_a_link_follows_it_and_ctrl_click_opens_a_tab() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    draw(&mut pane, W, H);
    let (line, col) = item_pos(&pane, 1);
    let click = |modifiers| MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: col as u16,
        row: 2 + line as u16,
        modifiers,
    };
    let tip = pane.tooltip(col as u16, 2 + line as u16).unwrap();
    assert!(tip[0].ends_with("/two"), "the link's target: {tip:?}");
    assert!(
        pane.tooltip(0, 2 + line as u16 + 40).is_none(),
        "nothing there"
    );
    assert_eq!(pane.tooltip(5, 1).unwrap(), ["Reload"]);
    pane.handle_mouse(click(KeyModifiers::CONTROL), &mut Ctx::new());
    assert_eq!(pane.tabs().len(), 2, "ctrl+click opens in the background");
    settle(&mut pane);
    pane.handle_mouse(click(KeyModifiers::NONE), &mut Ctx::new());
    settle(&mut pane);
    assert!(url_of(&pane).ends_with("/two"));
}

#[test]
fn fragment_links_jump_without_fetching_again() {
    let (base, hits) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/fragment"));
    let before = hits.load(Ordering::SeqCst);
    type_text(&mut pane, "1");
    press(&mut pane, KeyCode::Enter);
    let anchor = *pane
        .active_tab()
        .doc
        .as_ref()
        .and_then(|d| d.anchors.get("sec"))
        .expect("anchor");
    assert_eq!(pane.active_tab().scroll, anchor);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before,
        "no request for a fragment"
    );
    assert_eq!(
        pane.active_tab().history.len(),
        3,
        "about:home, the page, the fragment"
    );
}

#[test]
fn uniform_radio_arrows_and_space_do_not_uncheck_the_selection() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/form"));
    draw(&mut pane, W, H);
    for _ in 0..3 {
        press(&mut pane, KeyCode::Tab);
    }
    press(&mut pane, KeyCode::Char(' '));
    press(&mut pane, KeyCode::Char(' '));
    assert!(field(&pane, 3).checked && !field(&pane, 4).checked);
    press(&mut pane, KeyCode::Right);
    assert!(!field(&pane, 3).checked && field(&pane, 4).checked);
}

#[test]
fn form_get_submit_with_text_radio_select_and_checkbox() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/form"));
    type_text(&mut pane, "3");
    press(&mut pane, KeyCode::Enter);
    assert!(field(&pane, 3).checked, "picking radio a checks it");
    assert!(!field(&pane, 4).checked, "and unchecks radio b");
    type_text(&mut pane, "2");
    press(&mut pane, KeyCode::Enter);
    assert!(!field(&pane, 2).checked, "checkbox toggles off");
    type_text(&mut pane, "5");
    press(&mut pane, KeyCode::Enter);
    assert_eq!(
        field(&pane, 5).selected,
        0,
        "opening leaves the form unchanged"
    );
    press(&mut pane, KeyCode::Down);
    press(&mut pane, KeyCode::Enter);
    assert_eq!(field(&pane, 5).selected, 1);
    type_text(&mut pane, "1");
    press(&mut pane, KeyCode::Enter);
    type_text(&mut pane, "hi");
    press(&mut pane, KeyCode::Enter);
    settle(&mut pane);
    assert_eq!(url_of(&pane), format!("{base}/search?q=hi&r=a&s=y"));
}

#[test]
fn space_and_arrows_drive_checkboxes_selects_and_submit_buttons() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/form"));
    draw(&mut pane, W, H);
    press(&mut pane, KeyCode::Tab);
    press(&mut pane, KeyCode::Tab);
    press(&mut pane, KeyCode::Char(' '));
    assert!(!field(&pane, 2).checked, "space toggles the checkbox");
    for _ in 0..3 {
        press(&mut pane, KeyCode::Tab);
    }
    press(&mut pane, KeyCode::Right);
    assert_eq!(
        field(&pane, 5).selected,
        1,
        "right moves to the next option"
    );
    press(&mut pane, KeyCode::Left);
    press(&mut pane, KeyCode::Char(' '));
    press(&mut pane, KeyCode::Down);
    press(&mut pane, KeyCode::Esc);
    assert_eq!(field(&pane, 5).selected, 0, "Esc discards the preview");
    press(&mut pane, KeyCode::Char(' '));
    press(&mut pane, KeyCode::Down);
    press(&mut pane, KeyCode::Char(' '));
    assert_eq!(field(&pane, 5).selected, 1, "space accepts the preview");
    press(&mut pane, KeyCode::Tab);
    press(&mut pane, KeyCode::Char(' '));
    settle(&mut pane);
    assert_eq!(url_of(&pane), format!("{base}/search?q=&r=b&s=y&go=Go"));
}

#[test]
fn form_post_submit_uses_the_submit_button_and_history_keeps_the_result() {
    let (base, hits) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/postform"));
    type_text(&mut pane, "1");
    press(&mut pane, KeyCode::Enter);
    type_text(&mut pane, "yo");
    press(&mut pane, KeyCode::Esc);
    assert_eq!(field(&pane, 1).value, "yo", "the text stays after Esc");
    type_text(&mut pane, "2");
    press(&mut pane, KeyCode::Enter);
    settle(&mut pane);
    assert!(
        screen(&mut pane).contains("q=yo&go=Go"),
        "{}",
        screen(&mut pane)
    );
    open(&mut pane, &format!("{base}/two"));
    let before = hits.load(Ordering::SeqCst);
    press(&mut pane, KeyCode::Char('b'));
    settle(&mut pane);
    assert!(
        screen(&mut pane).contains("q=yo&go=Go"),
        "cached POST result"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before,
        "POST is not sent again"
    );
}

#[test]
fn find_in_page_moves_between_matches() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/long"));
    draw(&mut pane, W, H);
    key(&mut pane, KeyCode::Char('f'), KeyModifiers::CONTROL);
    type_text(&mut pane, "needle");
    press(&mut pane, KeyCode::Enter);
    assert_eq!(pane.status().as_deref(), Some("find: needle  1/3"));
    press(&mut pane, KeyCode::F(3));
    assert_eq!(pane.status().as_deref(), Some("find: needle  2/3"));
    let doc = pane.active_tab().doc.as_ref().expect("doc");
    let row_30 = doc
        .lines
        .iter()
        .position(|l| l.text().contains("row 30"))
        .expect("row 30");
    assert_eq!(pane.active_tab().scroll, row_30);
    key(&mut pane, KeyCode::F(3), KeyModifiers::SHIFT);
    key(&mut pane, KeyCode::F(3), KeyModifiers::SHIFT);
    assert_eq!(pane.status().as_deref(), Some("find: needle  3/3"));
    press(&mut pane, KeyCode::Esc);
    assert!(pane.active_tab().find.is_none());
}

#[test]
fn about_home_and_history_list_the_pages() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/two"));
    open(&mut pane, "about:home");
    let home = screen(&mut pane);
    assert!(home.contains("Search"), "{home}");
    assert!(home.contains("Recent"));
    open(&mut pane, "about:history");
    let history = screen(&mut pane);
    assert!(history.contains("Two"), "{history}");
    assert_eq!(
        pane.history().len(),
        1,
        "only /two is recorded, about pages are not"
    );
}

#[test]
fn a_failed_load_shows_the_error_and_f5_retries() {
    install_test_agent();
    let mut pane = BrowserPane::new();
    open(&mut pane, "http://127.0.0.1:1/");
    let text = screen(&mut pane);
    assert!(text.contains("Could not load"), "{text}");
    assert!(text.contains("press F5 to retry"));
    press(&mut pane, KeyCode::F(5));
    assert!(pane.active_tab().is_loading());
    settle(&mut pane);
    assert!(matches!(pane.active_tab().load, Load::Error(_)));
}

#[test]
fn http_errors_render_the_page_with_the_status() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/missing"));
    assert!(screen(&mut pane).contains("nothing here"));
    assert!(pane.status().unwrap_or_default().contains("404 Not Found"));
}

#[test]
fn binary_responses_say_so_and_text_is_shown_as_is() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/binary"));
    let text = screen(&mut pane);
    assert!(text.contains("binary content (image/png"), "{text}");
    assert!(text.contains("press Ctrl+S to save"));
    open(&mut pane, &format!("{base}/text"));
    assert!(screen(&mut pane).contains("plain text line"));
}

#[test]
fn resizing_lays_out_again_without_fetching() {
    let (base, hits) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    draw(&mut pane, W, H);
    let before = hits.load(Ordering::SeqCst);
    draw(&mut pane, 30, H);
    draw(&mut pane, 100, H);
    assert_eq!(hits.load(Ordering::SeqCst), before, "no second request");
    assert_eq!(pane.active_tab().doc_width, 100);
}

#[test]
fn wide_preformatted_lines_scroll_sideways() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/wide"));
    draw(&mut pane, W, H);
    press(&mut pane, KeyCode::Right);
    assert_eq!(pane.active_tab().hscroll, HSCROLL_STEP);
    for _ in 0..100 {
        press(&mut pane, KeyCode::Right);
    }
    assert_eq!(pane.active_tab().hscroll, pane.max_hscroll());
    press(&mut pane, KeyCode::Left);
    assert!(pane.active_tab().hscroll < pane.max_hscroll());
}

#[test]
fn tabs_open_switch_and_close() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    pane.handle_event(&PaneEvent::NewSubTab, &mut Ctx::new());
    assert_eq!(pane.tabs().len(), 2);
    assert_eq!(pane.active_index(), 1);
    pane.handle_event(&PaneEvent::SubTab(-1), &mut Ctx::new());
    assert_eq!(pane.active_index(), 0);
    pane.handle_event(&PaneEvent::SubTab(1), &mut Ctx::new());
    assert_eq!(pane.active_index(), 1);
    pane.handle_event(&PaneEvent::CloseSubTab, &mut Ctx::new());
    assert_eq!(pane.tabs().len(), 1);
    assert_eq!(pane.active_index(), 0);
}

#[test]
fn address_bar_takes_a_typed_url_and_escape_cancels() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    key(&mut pane, KeyCode::Char('l'), KeyModifiers::CONTROL);
    assert!(pane.address_suggestions.is_open());
    press(&mut pane, KeyCode::Esc);
    assert!(!pane.address_suggestions.is_open());

    key(&mut pane, KeyCode::Char('l'), KeyModifiers::CONTROL);
    assert!(pane.wants_esc());
    key(&mut pane, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut pane, "zzz");
    press(&mut pane, KeyCode::Esc);
    assert!(!pane.wants_esc());
    assert!(url_of(&pane).ends_with('/'), "escape keeps the page");

    key(&mut pane, KeyCode::Char('l'), KeyModifiers::CONTROL);
    key(&mut pane, KeyCode::Char('u'), KeyModifiers::CONTROL);
    let host = base.trim_start_matches("http://");
    type_text(&mut pane, &format!("{host}/twoo"));
    press(&mut pane, KeyCode::Backspace);
    press(&mut pane, KeyCode::Enter);
    settle(&mut pane);
    assert!(url_of(&pane).ends_with("/two"), "{}", url_of(&pane));
}

#[test]
fn submitting_the_address_closes_its_suggestions_before_rendering() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));

    key(&mut pane, KeyCode::Char('l'), KeyModifiers::CONTROL);
    assert!(pane.address_suggestions.is_open());
    press(&mut pane, KeyCode::Enter);
    settle(&mut pane);

    assert!(pane.address.is_none());
    assert!(!pane.address_suggestions.is_open());
    assert!(draw(&mut pane, W, H).iter().all(|row| !row.contains('┌')));
}

#[test]
fn switching_tabs_closes_address_suggestions() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    pane.handle_event(&PaneEvent::NewSubTab, &mut Ctx::new());
    key(&mut pane, KeyCode::Char('l'), KeyModifiers::CONTROL);
    assert!(pane.address_suggestions.is_open());

    pane.handle_event(&PaneEvent::SubTab(-1), &mut Ctx::new());

    assert!(pane.address.is_none());
    assert!(!pane.address_suggestions.is_open());
}

#[test]
fn clicking_the_page_ends_address_editing_and_closes_suggestions() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    key(&mut pane, KeyCode::Char('l'), KeyModifiers::CONTROL);
    draw(&mut pane, W, H);
    assert!(pane.address_suggestions.is_open());

    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: W - 1,
            row: H - 1,
            modifiers: KeyModifiers::NONE,
        },
        &mut Ctx::new(),
    );

    assert!(pane.address.is_none());
    assert!(!pane.address_suggestions.is_open());
}

#[test]
fn address_suggestions_are_drawn_last_and_take_mouse_first() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    open(&mut pane, &format!("{base}/two"));
    key(&mut pane, KeyCode::Char('l'), KeyModifiers::CONTROL);
    key(&mut pane, KeyCode::Char('u'), KeyModifiers::CONTROL);
    type_text(&mut pane, "http");

    let rows = draw(&mut pane, W, H);
    assert!(rows[2].contains('┌'), "suggestion border: {}", rows[2]);
    pane.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 3,
            modifiers: KeyModifiers::NONE,
        },
        &mut Ctx::new(),
    );
    let typed = pane.address.as_ref().map(|edit| edit.text.as_str());
    assert!(
        typed.is_some_and(|text| text.starts_with(&base)),
        "{typed:?}"
    );
}

#[test]
fn search_uses_the_configured_engine() {
    let (base, _) = site();
    let mut pane = BrowserPane::new();
    pane.configure(&format!("[browser]\nsearch_url = \"{base}/search?q={{}}\""))
        .expect("valid config");
    let mut ctx = Ctx::new();
    pane.run_command(
        "browser.search",
        &["rust".to_string(), "book".to_string()],
        &mut ctx,
    );
    settle(&mut pane);
    assert_eq!(url_of(&pane), format!("{base}/search?q=rust+book"));
    assert!(screen(&mut pane).contains("results here"));
}

#[test]
fn menu_keys_are_context_keys_that_do_not_shadow_globals() {
    let global = [
        "/", "f", "g", "t", "a", "1", "h", "j", "k", "l", "s", "v", "e", "z", "w", "[", "]", "?",
        "q",
    ];
    let pane = BrowserPane::new();
    for item in pane.menu() {
        assert!(!global.contains(&item.key.as_str()), "{} shadows", item.key);
        assert!(
            matches!(
                item.key.as_str(),
                "Alt+T" | "Alt+W" | "F5" | "Ctrl+C" | "b" | "u" | "i"
            ),
            "{}",
            item.key
        );
    }
}

#[test]
fn going_back_with_no_history_says_so() {
    let mut pane = BrowserPane::new();
    let mut ctx = Ctx::new();
    pane.handle_key(
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
        &mut ctx,
    );
    let notes: Vec<String> = ctx
        .take_requests()
        .into_iter()
        .filter_map(|r| match r {
            Request::Notify(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(notes, vec!["no earlier page in this tab".to_string()]);
}

#[test]
fn a_session_round_trip_restores_tabs_and_loads_lazily() {
    let (base, hits) = site();
    let mut pane = BrowserPane::new();
    open(&mut pane, &format!("{base}/"));
    open(&mut pane, &format!("{base}/two"));
    let state = pane.save_state();
    let before = hits.load(Ordering::SeqCst);

    let mut restored = BrowserPane::from_state(&state);
    assert_eq!(restored.tabs().len(), 1);
    assert_eq!(
        restored.tabs()[0].history.len(),
        3,
        "about:home, / and /two"
    );
    assert_eq!(restored.tabs()[0].pos, 2);
    assert_eq!(hits.load(Ordering::SeqCst), before, "nothing fetched yet");
    draw(&mut restored, W, H);
    settle(&mut restored);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before + 1,
        "fetched when shown"
    );
    assert!(url_of(&restored).ends_with("/two"));
    assert_eq!(restored.history().len(), 2);
}

#[test]
fn a_plain_pane_starts_on_the_home_page() {
    let mut pane = BrowserPane::new();
    assert_eq!(pane.settings().home, "about:home");
    draw(&mut pane, W, H);
    settle(&mut pane);
    assert_eq!(pane.active_tab().title(), "Home");
}

#[test]
fn a_bad_config_keeps_the_settings() {
    let mut pane = BrowserPane::new();
    assert!(pane.configure("[browser]\nhome = \"not a url\"").is_err());
    assert_eq!(pane.settings().home, "about:home");
    assert!(pane
        .configure("[browser]\nsearch_url = \"https://x.test/?q={}\"")
        .is_ok());
    assert_eq!(pane.settings().search_url, "https://x.test/?q={}");
}

#[test]
fn file_names_and_unique_paths_for_saving() {
    let url = Url::parse("https://example.test/files/report.pdf?x=1").unwrap();
    assert_eq!(file_name(&url, "application/pdf"), "report.pdf");
    let root = Url::parse("https://example.test/").unwrap();
    assert_eq!(file_name(&root, "image/png"), "page.png");
    let dir = std::env::temp_dir().join(format!("robotou-browser-names-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "x").unwrap();
    assert_eq!(unique_path(&dir, "a.txt"), dir.join("a (1).txt"));
    assert_eq!(unique_path(&dir, "b.txt"), dir.join("b.txt"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hint_codes_are_letters_then_pairs() {
    assert_eq!(keys::hint_codes(3), vec!["a", "s", "d"]);
    let many = keys::hint_codes(10);
    assert_eq!(many[0], "aa");
    assert_eq!(many[1], "as");
    assert_eq!(many[9], "sa");
}

/// A `config.toml` from when the browser could use Chromium still loads; its keys are ignored.
#[test]
fn old_chromium_settings_are_ignored() {
    let settings = Settings::default()
        .with_config(
            "[browser]\nengine = \"chromium\"\nchromium = \"/usr/bin/chromium\"\ngraphics = \"kitty\"\nhome = \"about:blank\"\n",
        )
        .unwrap();
    assert_eq!(settings.home, "about:blank");
}

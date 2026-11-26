# Milestone 5: text-mode web browser

Roadmap item M6 ("Browser text mode") plus the browser page tabs from section 12 of the plan. The rendered
(Chromium) mode stays for later.

## Done when

- The **web** workspace tab holds a browser pane (full window, docks hidden by default as before).
- An address bar on top: `Ctrl+L` (or click) focuses it; typing a URL opens it, anything else searches
  with the configured engine (default DuckDuckGo's HTML endpoint, no key; config `[browser] search_url =
  "https://html.duckduckgo.com/html/?q={}"`).
- Pages are fetched with `ureq` (rustls) on a worker thread, decoded (charset from header / meta, UTF-8
  fallback), parsed with `scraper` (html5ever), and laid out as styled text: headings, paragraphs,
  lists, block quotes, `pre`/`code`, tables (simple grid, columns clipped), images as `[img: alt]`,
  horizontal rules. `script`, `style`, `noscript`, `nav`-only boilerplate (`aria-hidden`, `hidden`) skipped.
  Text wraps to the pane width and re-wraps on resize.
- Links are numbered `[12]` in a link colour. Keys: type a number then Enter to follow; `f` shows hint
  labels for visible links (like Vimium, letters), Tab / Shift+Tab move between links on screen, Enter
  follows the selected link; Shift+1–9 (`!`–`(`) and Ctrl/middle click open in a background page tab.
  Mouse click follows a link.
- Page tabs inside the pane (strip like the editor): `t` new tab, `x` close, `[` `]` switch (and
  Alt+←/→). History per tab: `b` or Backspace back, `B` forward. `r` reload. `y` copies the URL. `/` find in page (reuse the editor's find widget logic if easy,
  otherwise a simple incremental search with n / N).
- Scrolling: arrows, j/k, PgUp/PgDn, Space / Shift+Space, Home/End, g/G, wheel.
- Forms: text inputs, textareas (single line editing is enough), checkboxes, radio buttons, selects
  (cycle with Space), submit buttons. GET and POST (`application/x-www-form-urlencoded`). Each field is
  numbered like links; following it focuses the field for typing; Enter submits.
- `about:` pages: `about:home` (search box + recent history), `about:history`.
- Status line shows the URL of the selected link, load progress and HTTP errors. Redirects followed
  (max 10). Non-HTML responses: text/* shown as `pre`; others offer "save to Downloads" (`s`).
- `/web <query>` and `/open-url <url>` work from anywhere and switch to the web tab; `Ctrl+click` on a
  URL in the editor or terminal opens it in the browser (best effort: detect `http(s)://…` under the
  cursor).
- Agent tools: `web_search{query}` (returns the top results as title / URL / snippet) and
  `read_page{url}` (returns the page as plain text with numbered links, max 30 000 chars). Both send
  network requests, so they need approval (new risk level `Network`, approve-all works per chat).
  `@page` mention attaches the current page text.
- Session: page tabs (URL, scroll, history) saved and restored; pages re-fetched lazily on view.
- No network in tests: a local `TcpListener` test server serves fixture HTML.

## Design

- New crate `robotou-browser` (deps: robotou-core, ratatui, ureq (workspace), scraper, url, serde,
  serde_json, anyhow, tracing, unicode-width).
- `fetch.rs` (blocking fetch with redirects, size cap 10 MB, timeout 20 s, user agent
  `robotou/<version>`), `layout.rs` (DOM → `Doc { lines: Vec<StyledLine>, links: Vec<Link>, fields:
  Vec<Field>, title }` for a given width; pure and heavily unit-tested), `pane.rs` (BrowserPane, page
  tabs, keys, mouse), `search.rs` (engine URL templating + DuckDuckGo result extraction for the agent tool).
- Cookies: in-memory per session only (simple jar keyed by host). No JavaScript.

## Build order (one commit each, all checks green)

1. Fetch + layout engine with fixture tests (no UI).
2. Browser pane in the web tab: address bar, links, scrolling, page tabs, history, find, forms,
   about: pages, session, `/web` `/open-url`.
3. Agent tools `web_search` / `read_page` with the Network risk level, `@page` mention, Ctrl+click URLs.

## Notes

Decisions made while building (steps 1–3):

- One shared `Fetcher` serialises the pane's loads: pages load one at a time on worker threads.
  Agent calls (`web_search`, `read_page`) use their own `Fetcher`, so they share no cookies with the
  web tab.
- Shift+digit opens links 1–9 only (`!`–`(`); higher numbers are followed with Enter or the mouse.
- A POST entry restored from a session is fetched again with GET (its form data is not kept).
- The Esc menu of the web tab has the keys c (new page tab), x (close), b (back), r (reload),
  y (copy URL), u (home) and i (send page to the agent as `@page`).
- `text/*` responses other than HTML are laid out with `layout_text`, which wraps long lines.
- `y` copies the URL with arboard directly, not through the app clipboard.
- The agent's `read_page` lays the page out 100 columns wide, lists at most 200 links, and cuts the
  text at 30 000 characters. Non-web URLs (`file:`, `about:`) are refused before any request.
  `read_page` shows the page in a background tab unless `[agent] show_pages = false`.
- `web_search` reads the `[browser] search_url` engine page; DuckDuckGo's `uddg` redirects are
  decoded to the target. Other engines get their external links, without snippets.
- `@page` attaches the title, URL and text of the active page tab (200 KB cap).
- Ctrl+click (editor and terminal) and Ctrl+Enter (editor) open a URL under the pointer or cursor in
  a new page tab. Elsewhere Ctrl+click is the plain click: the editor has no Ctrl+click
  go-to-definition (that is Ctrl+B). A terminal program that uses the mouse itself gets the click.

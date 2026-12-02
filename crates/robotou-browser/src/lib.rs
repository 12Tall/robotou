//! Text-mode web browser: fetching (redirects, cookies, charsets), HTML to styled text layout
//! with links, tables and forms, the address bar classifier, the generated `about:` pages and the
//! browser pane with its page tabs, history, find, forms and sessions.

pub mod about;
pub mod address;
pub mod chromium;
pub mod cookies;
pub mod fetch;
pub mod layout;
pub mod pane;
pub mod reader;
pub mod search;
pub mod term_probe;
mod wrap;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use address::{classify, Target, DEFAULT_SEARCH_URL};
pub use cookies::CookieJar;
pub use fetch::{decode, FetchRequest, Fetcher, Method, Response};
pub use pane::BrowserPane;
pub use reader::{read_page, PageRead};
pub use search::{extract_results, run_search, SearchResult};
pub use term_probe::{probe_terminal, probed};

pub use layout::{
    layout, layout_text, Doc, DocLine, Field, FieldKind, Form, FormMethod, Link, SelectOption,
    SpanRef,
};

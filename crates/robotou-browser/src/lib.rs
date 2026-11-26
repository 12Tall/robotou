//! Text-mode web browser engine: fetching (redirects, cookies, charsets) and HTML to styled text
//! layout with links, tables and forms. No UI here; the browser pane is built on top of it.

pub mod cookies;
pub mod fetch;
pub mod layout;
mod wrap;

#[cfg(test)]
mod test_support;

pub use cookies::CookieJar;
pub use fetch::{decode, FetchRequest, Fetcher, Method, Response};

pub use layout::{
    layout, layout_text, Doc, DocLine, Field, FieldKind, Form, FormMethod, Link, SelectOption,
    SpanRef,
};

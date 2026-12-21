//! Links in the visible terminal grid. Hover and click use the same hit test.
use std::path::Path;

use robotou_core::{cells, find_place_at, find_url_at, links::preview_image_mime, Place};

pub(super) enum Link {
    Url(String),
    Image(String),
    Source(Place),
}

pub(super) fn link_at(screen: &vt100::Screen, row: u16, column: u16) -> Option<Link> {
    let (height, width) = screen.size();
    if row >= height.get() || column >= width.get() {
        return None;
    }
    // Only join visible soft wraps. Do not interpret a clipped suffix as a
    // relative file, or borrow text from the next prompt on a new line.
    let mut start = row;
    while start > 0 && screen.row_wrapped(start - 1) {
        start -= 1;
    }
    let mut text = String::new();
    let mut at = None;
    for (i, part) in screen.rows(0, width.get()).enumerate().skip(start.into()) {
        if i == usize::from(row) {
            let index = cells::char_at(&part, column.into());
            if index >= part.chars().count() {
                return None;
            }
            at = Some(text.chars().count() + index);
        }
        text.push_str(&part);
        if text.len() > 8192 {
            return None;
        }
        if !screen.row_wrapped(i as u16) {
            break;
        }
        if i + 1 == usize::from(height.get()) {
            return None;
        }
    }
    let at = at?;
    if let Some(url) = find_url_at(&text, at) {
        return Some(Link::Url(url));
    }
    if let Some(image) = image_at(&text, at) {
        return Some(Link::Image(image.to_owned()));
    }
    let place = find_place_at(&text, at)?;
    if preview_image_mime(Path::new(&place.path)).is_some() {
        return image_path(&place.path).map(|path| Link::Image(path.to_owned()));
    }
    Some(Link::Source(place))
}

pub(super) fn image_path(text: &str) -> Option<&str> {
    let path = text.trim().trim_matches(['"', '\'', '`', '“', '”']);
    if path.contains("://")
        || path.chars().any(char::is_control)
        || path.starts_with("//")
        || path.starts_with(r"\\")
    {
        return None;
    }
    preview_image_mime(Path::new(path)).map(|_| path)
}

fn image_at(line: &str, column: usize) -> Option<&str> {
    let byte = line.char_indices().nth(column)?.0;
    // Quoted paths and Markdown destinations may contain spaces.
    for (open, close) in [
        ("`", "`"),
        ("\"", "\""),
        ("'", "'"),
        ("“", "”"),
        ("<", ">"),
        ("](", ")"),
    ] {
        if let Some(left) = line[..byte].rfind(open) {
            let start = left + open.len();
            if let Some(end) = line[start..].find(close) {
                if byte < start + end {
                    if let Some(path) = image_path(&line[start..start + end]) {
                        return Some(path);
                    }
                }
            }
        }
    }
    let boundary = |c: char| c.is_whitespace() || "\"'`<>“”，。；、：".contains(c);
    let (before, after) = line.split_at(byte);
    if after.starts_with(boundary) {
        return None;
    }
    let start = before
        .rsplit_once(boundary)
        .map_or(0, |(_, rest)| byte - rest.len());
    let end = byte + after.find(boundary).unwrap_or(after.len());
    let token = line[start..end]
        .trim_start_matches(['(', '[', '{', '（'])
        .trim_end_matches(['.', ',', ';', ':', ')', ']', '}', '）']);
    if token.contains("](") {
        return None;
    }
    image_path(token)
}

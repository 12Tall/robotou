//! Completion snippets (the LSP snippet syntax): the text to insert and its tab stops.
//!
//! Handled: `$1`, `${1}`, `${1:placeholder}` (placeholders may nest), `${1|one,two|}` (the first
//! choice is inserted), `$0` (the final stop), variables (`$TM_FILENAME`, `${NAME:default}`),
//! which insert their default or nothing, and the escapes `\$`, `\}` and `\\`. A stop that
//! appears again later (a mirror) gets the first one's placeholder text; only its first place is
//! a stop. Transforms (`${1/regex/format/}`) insert nothing.

use std::collections::HashMap;
use std::ops::Range;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::Handled;

/// A parsed snippet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snippet {
    /// The text to insert.
    pub text: String,
    /// The tab stops in the order Tab visits them (`$1`, `$2`, …, then `$0`), as char ranges of
    /// `text`. The last one is `$0`, or the end of the text when the snippet has no `$0`.
    pub stops: Vec<Range<usize>>,
}

/// Parses `source`. Anything that is not valid snippet syntax is kept as written.
pub fn parse(source: &str) -> Snippet {
    let chars: Vec<char> = source.chars().collect();
    let mut parser = Parser {
        chars: &chars,
        at: 0,
        out: Vec::new(),
        first: HashMap::new(),
        placeholder: HashMap::new(),
    };
    parser.content(false);
    let text: String = parser.out.iter().collect();
    let end = parser.out.len();
    let last = parser.first.remove(&0).unwrap_or(end..end);
    let mut numbered: Vec<(u32, Range<usize>)> = parser.first.into_iter().collect();
    numbered.sort_by_key(|(index, _)| *index);
    let mut stops: Vec<Range<usize>> = numbered.into_iter().map(|(_, range)| range).collect();
    stops.push(last);
    Snippet { text, stops }
}

struct Parser<'a> {
    chars: &'a [char],
    at: usize,
    out: Vec<char>,
    /// The first place of each stop, as a range of `out`.
    first: HashMap<u32, Range<usize>>,
    /// The placeholder text of each stop, for its mirrors.
    placeholder: HashMap<u32, String>,
}

impl Parser<'_> {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    /// Reads until the end, or until an unescaped `}` when `inside` (which is left unread).
    fn content(&mut self, inside: bool) {
        while let Some(c) = self.peek(0) {
            match c {
                '\\' if matches!(self.peek(1), Some('$' | '}' | '\\')) => {
                    self.out.push(self.peek(1).unwrap());
                    self.at += 2;
                }
                '}' if inside => return,
                '$' => self.dollar(),
                c => {
                    self.out.push(c);
                    self.at += 1;
                }
            }
        }
    }

    fn number(&mut self) -> Option<u32> {
        let start = self.at;
        while self.peek(0).is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        let digits: String = self.chars[start..self.at].iter().collect();
        digits.parse().ok()
    }

    fn name(&mut self) -> String {
        let start = self.at;
        while self
            .peek(0)
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            self.at += 1;
        }
        self.chars[start..self.at].iter().collect()
    }

    /// A stop `index` that inserts nothing of its own here: a mirror takes the placeholder.
    fn empty_stop(&mut self, index: u32) {
        let start = self.out.len();
        if let Some(text) = self.placeholder.get(&index) {
            self.out.extend(text.chars());
        }
        let end = self.out.len();
        self.first.entry(index).or_insert(start..end);
    }

    /// At a `$`.
    fn dollar(&mut self) {
        let start = self.at;
        self.at += 1;
        match self.peek(0) {
            Some(c) if c.is_ascii_digit() => {
                let index = self.number().unwrap_or(0);
                self.empty_stop(index);
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                // A variable: not resolved, so it inserts nothing.
                self.name();
            }
            Some('{') => {
                self.at += 1;
                if !self.braced() {
                    // Not snippet syntax after all: keep it as written.
                    self.at = start + 1;
                    self.out.push('$');
                }
            }
            _ => self.out.push('$'),
        }
    }

    /// After `${`. False (and nothing written) when this is not valid syntax.
    fn braced(&mut self) -> bool {
        let out_len = self.out.len();
        let at = self.at;
        let ok = if self.peek(0).is_some_and(|c| c.is_ascii_digit()) {
            let index = self.number().unwrap_or(0);
            match self.peek(0) {
                Some('}') => {
                    self.at += 1;
                    self.empty_stop(index);
                    true
                }
                Some(':') => {
                    self.at += 1;
                    let start = self.out.len();
                    self.content(true);
                    if self.peek(0) == Some('}') {
                        self.at += 1;
                        let end = self.out.len();
                        let text: String = self.out[start..end].iter().collect();
                        self.placeholder.entry(index).or_insert(text);
                        self.first.entry(index).or_insert(start..end);
                        true
                    } else {
                        false
                    }
                }
                Some('|') => {
                    self.at += 1;
                    self.choice(index)
                }
                Some('/') => self.skip_transform(),
                _ => false,
            }
        } else if self
            .peek(0)
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            self.name();
            match self.peek(0) {
                Some('}') => {
                    self.at += 1;
                    true
                }
                Some(':') => {
                    // The default is inserted.
                    self.at += 1;
                    self.content(true);
                    if self.peek(0) == Some('}') {
                        self.at += 1;
                        true
                    } else {
                        false
                    }
                }
                Some('/') => self.skip_transform(),
                _ => false,
            }
        } else {
            false
        };
        if !ok {
            self.out.truncate(out_len);
            self.at = at;
        }
        ok
    }

    /// After `${N|`: inserts the first choice.
    fn choice(&mut self, index: u32) -> bool {
        let mut choices = vec![String::new()];
        loop {
            match self.peek(0) {
                Some('\\') if matches!(self.peek(1), Some(',' | '|' | '\\' | '$' | '}')) => {
                    choices.last_mut().unwrap().push(self.peek(1).unwrap());
                    self.at += 2;
                }
                Some(',') => {
                    choices.push(String::new());
                    self.at += 1;
                }
                Some('|') if self.peek(1) == Some('}') => {
                    self.at += 2;
                    let start = self.out.len();
                    self.out.extend(choices[0].chars());
                    let end = self.out.len();
                    self.placeholder.entry(index).or_insert(choices[0].clone());
                    self.first.entry(index).or_insert(start..end);
                    return true;
                }
                Some(c) => {
                    choices.last_mut().unwrap().push(c);
                    self.at += 1;
                }
                None => return false,
            }
        }
    }

    /// A transform (`/regex/format/options}`): skipped, it inserts nothing.
    fn skip_transform(&mut self) -> bool {
        while let Some(c) = self.peek(0) {
            self.at += 1;
            match c {
                '\\' => self.at += 1,
                '}' => return true,
                _ => {}
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stops(snippet: &Snippet) -> Vec<String> {
        let chars: Vec<char> = snippet.text.chars().collect();
        snippet
            .stops
            .iter()
            .map(|r| chars[r.clone()].iter().collect())
            .collect()
    }

    #[test]
    fn stops_come_in_tab_order_with_the_final_one_last() {
        let s = parse("fn ${1:name}(${2:args}) {\n    $0\n}");
        assert_eq!(s.text, "fn name(args) {\n    \n}");
        assert_eq!(stops(&s), ["name", "args", ""]);
        assert_eq!(s.stops[2], 20..20, "$0 inside the body");

        let s = parse("print($2, $1)");
        assert_eq!(s.text, "print(, )");
        assert_eq!(s.stops, [8..8, 6..6, 9..9], "$1, $2, then the end");
    }

    #[test]
    fn nested_placeholders_choices_mirrors_and_variables() {
        let s = parse("${1:foo(${2:bar})}");
        assert_eq!(s.text, "foo(bar)");
        assert_eq!(stops(&s), ["foo(bar)", "bar", ""]);

        let s = parse("${1|one,two|} and ${2|a\\,b,c|}");
        assert_eq!(s.text, "one and a,b");

        let s = parse("let ${1:x} = 1; $1 + $1");
        assert_eq!(s.text, "let x = 1; x + x");
        assert_eq!(s.stops[0], 4..5, "only the first place is a stop");

        let s = parse("$TM_FILENAME ${USER:me} ${1/(.*)/$1/}x");
        assert_eq!(s.text, " me x");
    }

    #[test]
    fn escapes_and_plain_dollars_stay_text() {
        assert_eq!(parse("a\\$b \\} \\\\").text, "a$b } \\");
        assert_eq!(parse("cost: $ 5").text, "cost: $ 5");
        assert_eq!(parse("${broken").text, "${broken");
        assert_eq!(parse("plain").stops, vec![5..5]);
    }
}

/// The tab stops of a snippet just inserted, while the user fills them in.
#[derive(Debug, Clone)]
pub(crate) struct Session {
    /// The buffer it was inserted in.
    buffer: usize,
    /// Char ranges of the buffer, in Tab order; the last is the final stop.
    stops: Vec<Range<usize>>,
    /// The stop being filled in.
    current: usize,
}

/// The text and selection before a key, to see what it changed.
pub(crate) struct Before {
    len: usize,
    selection: Range<usize>,
}

impl crate::EditorPane {
    /// After a snippet was inserted ending at the cursor: selects its first stop and starts a
    /// session, when it has stops before the final one. Does nothing when the text at the
    /// cursor is not the snippet's (the insertion was refused).
    pub(crate) fn start_snippet(&mut self, snippet: &Snippet) {
        self.snippet = None;
        let active = self.active;
        let Some(buf) = self.buffers.get_mut(active) else {
            return;
        };
        let len = snippet.text.chars().count();
        let end = buf.char_index(buf.cursor);
        let Some(start) = end.checked_sub(len) else {
            return;
        };
        if buf.rope.slice(start..end) != snippet.text.as_str() {
            return;
        }
        let stops: Vec<Range<usize>> = snippet
            .stops
            .iter()
            .map(|r| start + r.start..start + r.end)
            .collect();
        select(buf, &stops[0]);
        if stops.len() > 1 {
            self.snippet = Some(Session {
                buffer: active,
                stops,
                current: 0,
            });
        }
    }

    /// Tab and Shift+Tab move between the stops; Esc ends the session (and goes on to clear the
    /// selection). `None` for keys that go on as usual.
    pub(crate) fn snippet_key(&mut self, key: &KeyEvent) -> Option<Handled> {
        let session = self.snippet.as_mut()?;
        if session.buffer != self.active {
            self.snippet = None;
            return None;
        }
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let back = key.code == KeyCode::BackTab
            || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT));
        let next = match key.code {
            KeyCode::Esc => {
                self.snippet = None;
                return None;
            }
            _ if back && plain => session.current.checked_sub(1)?,
            KeyCode::Tab if plain => session.current + 1,
            _ => return None,
        };
        session.current = next;
        let range = session.stops[next].clone();
        let last = next + 1 == session.stops.len();
        if last {
            self.snippet = None;
        }
        if let Some(buf) = self.buffers.get_mut(self.active) {
            select(buf, &range);
        }
        Some(Handled::Yes)
    }

    /// The text length and selection before a key, while a session runs.
    pub(crate) fn snippet_before(&self) -> Option<Before> {
        self.snippet.as_ref()?;
        let buf = self.buffers.get(self.active)?;
        Some(Before {
            len: buf.rope.len_chars(),
            selection: selection_chars(buf),
        })
    }

    /// After a key: an edit inside the current stop grows or shrinks it and moves the stops
    /// after it (stops inside it are gone); anything done outside it ends the session.
    pub(crate) fn snippet_after(&mut self, before: Option<Before>) {
        let (Some(before), Some(session)) = (before, self.snippet.as_mut()) else {
            return;
        };
        let Some(buf) = self.buffers.get(self.active) else {
            self.snippet = None;
            return;
        };
        let delta = buf.rope.len_chars() as isize - before.len as isize;
        let current = session.stops[session.current].clone();
        let new_end = (current.end as isize + delta).max(current.start as isize) as usize;
        let after = selection_chars(buf);
        let inside = |r: &Range<usize>, start: usize, end: usize| r.start >= start && r.end <= end;
        if !inside(&before.selection, current.start, current.end)
            || !inside(&after, current.start, new_end)
        {
            self.snippet = None;
            return;
        }
        if delta == 0 {
            return;
        }
        let mut stops = Vec::new();
        let mut index = 0;
        for (i, stop) in session.stops.iter().enumerate() {
            if i == session.current {
                index = stops.len();
                stops.push(current.start..new_end);
            } else if stop.start >= current.end {
                let shift = |p: usize| (p as isize + delta) as usize;
                stops.push(shift(stop.start)..shift(stop.end));
            } else if stop.end <= current.start {
                stops.push(stop.clone());
            }
            // A stop inside the one being typed over is gone.
        }
        session.stops = stops;
        session.current = index;
        if session.current + 1 >= session.stops.len() {
            self.snippet = None;
        }
    }
}

/// Selects `range` of `buf`; an empty range just puts the cursor there.
fn select(buf: &mut crate::buffer::Buffer, range: &Range<usize>) {
    if range.is_empty() {
        let pos = buf.pos_at(range.start);
        buf.move_to(pos, false);
    } else {
        buf.select_chars(range.clone());
    }
}

/// The selection as chars (an empty range at the cursor when nothing is selected).
fn selection_chars(buf: &crate::buffer::Buffer) -> Range<usize> {
    match buf.selection() {
        Some((a, b)) => buf.char_index(a)..buf.char_index(b),
        None => {
            let at = buf.char_index(buf.cursor);
            at..at
        }
    }
}

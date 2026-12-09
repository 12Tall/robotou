//! `project find <text>`: the project's lines with a text, here or on a host, as a list whose rows open the
//! file there. The project's server searches, as for the agent's `search_text`.

use std::path::Path;
use std::sync::mpsc::{channel, Receiver, TryRecvError};

use regex::Regex;
use robotou_core::t;
use robotou_core::workspace_fs::RelPath;
use robotou_core::{Location, LspPos, LspRange};

use crate::app::App;

/// The most lines shown.
const MAX: usize = 1000;

/// A search on its way. A newer one replaces it, and its answer is then dropped.
pub struct Finding {
    text: String,
    /// Finds the column in a line the server found.
    pattern: Regex,
    /// The project it is of: the answer is of no use in another.
    root: std::path::PathBuf,
    answer: Receiver<Result<String, String>>,
}

/// The regular expression for a search text. Literal searches use smart case: capitals matter
/// only when the text contains one.
pub(crate) fn pattern_source(text: &str, regex: bool) -> String {
    if regex {
        text.to_string()
    } else if text.chars().any(char::is_uppercase) {
        regex::escape(text)
    } else {
        format!("(?i){}", regex::escape(text))
    }
}

/// The regular expression for what was typed: the text itself, or with `--regex` a pattern.
fn pattern(args: &[String]) -> Option<(String, String)> {
    let (regex, words) = match args.split_first() {
        Some((first, rest)) if first == "--regex" => (true, rest),
        _ => (false, args),
    };
    let text = words.join(" ");
    (!text.is_empty()).then(|| {
        let source = pattern_source(&text, regex);
        (text, source)
    })
}

/// The server's `path:line: text` rows as places under `root`, with their lines, and whether there
/// are more than it gave.
fn places(answer: &str, root: &Path, pattern: &Regex) -> (Vec<(Location, String)>, bool) {
    let mut found = Vec::new();
    let mut more = false;
    for row in answer.lines() {
        let place = row.match_indices(':').find_map(|(at, _)| {
            let (number, text) = row[at + 1..].split_once(": ")?;
            let line: u32 = number.parse().ok()?;
            Some((&row[..at], line.checked_sub(1)?, text))
        });
        let Some((path, line, text)) = place else {
            more |= row.starts_with('…');
            continue;
        };
        let Ok(rel) = RelPath::parse(path) else {
            continue;
        };
        let column = |byte: usize| text[..byte].chars().count() as u32;
        // A match past where the server cut a long line: its start.
        let (start, end) = pattern
            .find(text)
            .map_or((0, 0), |m| (column(m.start()), column(m.end())));
        let range = LspRange::new(LspPos::new(line, start), LspPos::new(line, end));
        let path = rel.to_local(root);
        found.push((Location { path, range }, text.to_string()));
    }
    (found, more)
}

impl App {
    /// `project find [--regex] <text>`; without a text, the command line to type it on.
    pub(crate) fn find_in_files(&mut self, args: &[String]) {
        if args == ["--focus-last"] {
            let prefix = t!("Find: {text}", text = "");
            let last = self
                .ws
                .active_tab()
                .layout
                .pane_ids()
                .into_iter()
                .find(|id| {
                    self.panes.get(id).is_some_and(|pane| {
                        pane.kind() == robotou_core::PaneKind::Usages
                            && pane.title().starts_with(&prefix)
                    })
                });
            if let Some(id) = last {
                if self.focus == crate::app::Focus::Center && self.ws.active_tab().focus == id {
                    self.run_command("pane.close", Vec::new());
                } else {
                    self.focus_pane(id);
                }
            } else {
                self.prefill_cmdline(&["project find ".to_string()]);
            }
            return;
        }
        let Some((text, source)) = pattern(args) else {
            return self.prefill_cmdline(&["project find ".to_string()]);
        };
        let pattern = match Regex::new(&source) {
            Ok(pattern) => pattern,
            Err(e) => {
                // Its last line says what is wrong; the others draw the pattern.
                let e = e.to_string();
                let why = e.lines().last().unwrap_or_default().to_string();
                return self.notify(t!("not a regular expression: {why}", why));
            }
        };
        let Some(files) = self.project_files() else {
            return self.notify(self.no_server().to_string());
        };
        let no_server = self.no_server();
        let (tx, answer) = channel();
        std::thread::spawn(move || {
            let found = match files.search(&RelPath::root(), &source, MAX) {
                Some(found) => found.map_err(|e| e.to_string()),
                None => Err(no_server.to_string()),
            };
            let _ = tx.send(found);
        });
        self.notify(t!("searching for {text}…", text));
        self.finding = Some(Finding {
            text,
            pattern,
            root: self.files_root(),
            answer,
        });
    }

    /// Shows what a search found. True when something changed.
    pub(crate) fn poll_finding(&mut self) -> bool {
        let Some(finding) = &self.finding else {
            return false;
        };
        let answer = match finding.answer.try_recv() {
            Ok(answer) => answer,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(t!("the search stopped unexpectedly")),
        };
        let Some(Finding {
            text,
            pattern,
            root,
            ..
        }) = self.finding.take()
        else {
            return false;
        };
        if root != self.files_root() {
            return false;
        }
        match answer {
            Ok(answer) => {
                let (found, more) = places(&answer, &root, &pattern);
                if found.is_empty() {
                    self.notify(t!("{text}: not found in the project", text));
                } else {
                    if more {
                        self.notify(t!("only the first {count} lines are shown", count = MAX));
                    } else {
                        self.notify(t!("lines found: {count}", count = found.len()));
                    }
                    self.show_places(&t!("Find: {text}", text), found);
                }
            }
            Err(why) => self.notify(t!("not searched: {why}", why)),
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn a_text_is_taken_as_it_is_and_capitals_count_when_there_are_some() {
        let source = |text: &str| pattern(&words(text)).map(|(_, source)| source);
        assert_eq!(source("a.b(").as_deref(), Some(r"(?i)a\.b\("));
        assert_eq!(source("Vec new").as_deref(), Some("Vec new"));
        assert_eq!(source("--regex fn .*x").as_deref(), Some("fn .*x"));
        assert_eq!(source(""), None);
        assert_eq!(source("--regex"), None);
    }

    #[test]
    fn rows_become_places() {
        let root = Path::new("/p");
        let answer = "src/a b.rs:3:   é TODO: 4: x\n../out:1: todo\nc.rs:1: cut off…\n\
                      … stopped at 3 matches";
        let (found, more) = places(answer, root, &Regex::new("(?i)todo").unwrap());
        assert!(more);
        let at: Vec<_> = found
            .iter()
            .map(|(loc, _)| (loc.path.clone(), loc.range.start.line, loc.range.start.col))
            .collect();
        assert_eq!(
            at,
            [(root.join("src/a b.rs"), 2, 4), (root.join("c.rs"), 0, 0)]
        );
        assert_eq!(found[0].1, "  é TODO: 4: x");
        let none = places("no matches", root, &Regex::new("x").unwrap());
        assert_eq!((none.0.len(), none.1), (0, false));
    }

    #[test]
    fn find_lists_the_projects_lines_and_enter_opens_one() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "fn a() {}\n    // Needle (here)\n").unwrap();
        std::fs::write(root.join("skip.log"), "needle (here)\n").unwrap();
        std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        let mut app = App::new_with_root(root);
        let (_run, link) = crate::agent_remote::server_for_tests();
        app.local_link = Some(link);
        let find = |app: &mut App, text: &str| {
            app.execute("project.find", words(text)).unwrap();
            let start = Instant::now();
            while app.finding.is_some() {
                assert!(start.elapsed() < Duration::from_secs(20), "no answer");
                app.tick();
                std::thread::sleep(Duration::from_millis(5));
            }
            app.status.as_ref().map(|(text, _)| text.clone()).unwrap()
        };
        assert_eq!(find(&mut app, "absent"), "absent: not found in the project");
        assert!(find(&mut app, "--regex (").starts_with("not a regular expression: "));
        assert_eq!(
            find(&mut app, "needle (HERE)"),
            "needle (HERE): not found in the project"
        );
        assert_eq!(find(&mut app, "needle (here)"), "lines found: 1");
        let list = app.focused_id();
        assert_eq!(app.panes[&list].title(), "Find: needle (here) (1)");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let file = root.join("src").join("a.rs");
        assert!(app
            .panes
            .values()
            .any(|p| p.open_file_text(&file).is_some()));

        // Alt+3 returns to the last results, then hides them when they are focused.
        app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT));
        assert_eq!(app.focused_id(), list);
        app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT));
        assert!(!app.panes.contains_key(&list));

        // Without open results Alt+3 opens the command line to type a search.
        app.handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::ALT));
        assert!(
            matches!(&app.mode, crate::modes::Mode::Palette(st) if st.query() == "project find ")
        );
    }
}

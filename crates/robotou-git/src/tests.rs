//! Parsers, pane keys and an integration test on a temporary repository. The integration test
//! skips itself when there is no `git` program.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use robotou_core::{Ctx, Request};

use super::*;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A temp repository with one commit (`notes.txt`), removed when dropped. `None` when git is
/// missing.
struct TempRepo {
    dir: PathBuf,
}

impl TempRepo {
    fn new(tag: &str) -> Option<TempRepo> {
        if !git_available() {
            eprintln!("skipped: no git program");
            return None;
        }
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("robotou-git-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let repo = TempRepo { dir };
        repo.git(&["init", "-q"]);
        repo.git(&["config", "user.name", "Test User"]);
        repo.git(&["config", "user.email", "test@example.invalid"]);
        repo.git(&["config", "commit.gpgsign", "false"]);
        Some(repo)
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("dirs");
        }
        std::fs::write(path, text).expect("write");
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn porcelain_parses_each_status_shape() {
    // Modified in the index, modified in the tree, both, untracked, and a rename whose former
    // path follows as its own NUL-separated field.
    let bytes =
        b"M  staged.rs\0 M tree.rs\0MM both.rs\0?? new dir/x.txt\0R  new name.rs\0old name.rs\0";
    let changes = parse_porcelain(bytes);
    assert_eq!(changes.len(), 5);
    assert_eq!(changes[0].path, PathBuf::from("staged.rs"));
    assert_eq!((changes[0].staged, changes[0].unstaged), (Some('M'), None));
    assert_eq!((changes[1].staged, changes[1].unstaged), (None, Some('M')));
    assert_eq!(
        (changes[2].staged, changes[2].unstaged),
        (Some('M'), Some('M'))
    );
    assert_eq!(changes[3].path, PathBuf::from("new dir/x.txt"));
    assert_eq!((changes[3].staged, changes[3].unstaged), (None, Some('?')));
    assert_eq!(changes[4].path, PathBuf::from("new name.rs"));
    assert_eq!(changes[4].staged, Some('R'));
    assert_eq!(changes[4].orig_path, Some(PathBuf::from("old name.rs")));
    assert_eq!(changes[0].orig_path, None);
}

#[test]
fn porcelain_keeps_paths_with_spaces_and_unicode_and_ignores_junk() {
    let bytes = "A  résumé notes.md\0\0 D gone.txt\0".as_bytes();
    let changes = parse_porcelain(bytes);
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].path, PathBuf::from("résumé notes.md"));
    assert_eq!(changes[1].unstaged, Some('D'));
}

#[test]
fn log_records_parse_with_refs_and_merges() {
    let text = "\
aaaa111\x1fbbbb222 cccc333\x1fHEAD -> main, tag: v1.0, origin/main\x1fAda\x1f1700000000\x1fMerge branch 'x'\x1e
\nbbbb222\x1f\x1f\x1fLin\x1f1699990000\x1fFirst, with a comma\x1e\n";
    let commits = parse_log(text);
    assert_eq!(commits.len(), 2);
    let merge = &commits[0];
    assert_eq!(merge.hash, "aaaa111");
    assert_eq!(merge.parents, vec!["bbbb222", "cccc333"]);
    assert_eq!(merge.refs, vec!["HEAD", "main", "tag: v1.0", "origin/main"]);
    assert_eq!(merge.author, "Ada");
    assert_eq!(merge.time, 1_700_000_000);
    assert_eq!(merge.subject, "Merge branch 'x'");
    let root = &commits[1];
    assert!(root.parents.is_empty());
    assert!(root.refs.is_empty());
    assert_eq!(root.subject, "First, with a comma");
}

/// Git on a host, as a remote workspace sees it: its cache folder is the working tree there.
struct FakeHost {
    root: PathBuf,
    asked: std::sync::Mutex<Vec<String>>,
}

impl GitHost for FakeHost {
    fn run(&self, _dir: &Path, args: &[&str]) -> std::io::Result<GitOutput> {
        self.asked.lock().unwrap().push(args.join(" "));
        // Every call but `rev-parse` starts with `-c core.quotepath=off --no-pager`.
        let stdout = if args.contains(&"rev-parse") {
            format!("{}\n", self.root.display())
        } else if args.contains(&"diff") {
            "@@ -0,0 +1 @@\n+new\n".to_string()
        } else {
            String::new()
        };
        Ok(GitOutput {
            code: Some(0),
            stdout: stdout.into_bytes(),
            stderr: Vec::new(),
        })
    }

    fn null_device(&self) -> &'static str {
        "/dev/null"
    }

    fn available(&self) -> bool {
        true
    }
}

#[test]
fn completion_branch_query_is_fixed_counted_and_output_bounded() {
    struct BranchHost {
        asked: std::sync::Mutex<Vec<String>>,
        oversized: bool,
    }
    impl GitHost for BranchHost {
        fn run(&self, _dir: &Path, args: &[&str]) -> std::io::Result<GitOutput> {
            self.asked.lock().unwrap().push(args.join(" "));
            Ok(GitOutput {
                code: Some(0),
                stdout: if self.oversized {
                    vec![b'x'; 1024 * 1024 + 1]
                } else {
                    b"main\nfeature/x\n".to_vec()
                },
                stderr: Vec::new(),
            })
        }
        fn null_device(&self) -> &'static str {
            "/dev/null"
        }
        fn available(&self) -> bool {
            true
        }
    }

    let host = BranchHost {
        asked: std::sync::Mutex::new(Vec::new()),
        oversized: false,
    };
    assert_eq!(
        host.local_branches_bounded(
            Path::new("/workspace"),
            2,
            std::time::Duration::from_millis(1)
        ),
        ["main", "feature/x"]
    );
    assert_eq!(
        host.asked.lock().unwrap().as_slice(),
        ["for-each-ref --count=2 --format=%(refname:short) refs/heads refs/remotes"]
    );
    let oversized = BranchHost {
        asked: std::sync::Mutex::new(Vec::new()),
        oversized: true,
    };
    assert!(oversized
        .local_branches_bounded(
            Path::new("/workspace"),
            2,
            std::time::Duration::from_millis(1)
        )
        .is_empty());
}

struct ReviewGitHost {
    root: PathBuf,
    fail_path: Option<&'static str>,
    fail_clean: bool,
    asked: std::sync::Mutex<Vec<String>>,
}

impl GitHost for ReviewGitHost {
    fn run(&self, _dir: &Path, args: &[&str]) -> std::io::Result<GitOutput> {
        self.asked.lock().unwrap().push(args.join(" "));
        let failed = (self.fail_clean && args.contains(&"clean"))
            || self
                .fail_path
                .is_some_and(|path| args.contains(&"add") && args.contains(&path));
        let stdout = if args.contains(&"rev-parse") {
            format!("{}\n", self.root.display()).into_bytes()
        } else if args.contains(&"status") {
            b" M crates/app/src/main.rs\0?? notes.md\0".to_vec()
        } else {
            Vec::new()
        };
        Ok(GitOutput {
            code: Some(if failed { 1 } else { 0 }),
            stdout,
            stderr: if failed {
                b"refused".to_vec()
            } else {
                Vec::new()
            },
        })
    }

    fn null_device(&self) -> &'static str {
        "/dev/null"
    }

    fn available(&self) -> bool {
        true
    }
}

fn wait_for_marked_writes(pane: &mut GitPane, ctx: &mut Ctx) {
    let start = std::time::Instant::now();
    while !pane.marked_writes.is_empty() {
        pane.tick_ctx(ctx);
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn several_git_paths_are_one_request_per_action_on_a_host() {
    let root = std::env::temp_dir().join(format!("robotou-git-batch-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let host = Arc::new(FakeHost {
        root: root.clone(),
        asked: std::sync::Mutex::new(Vec::new()),
    });
    let repo = GitRepo::discover_with(&root, host.clone()).unwrap();
    host.asked.lock().unwrap().clear();
    let paths = [PathBuf::from("a file"), PathBuf::from("b")];
    repo.stage(&paths).unwrap();
    repo.unstage(&paths).unwrap();
    repo.discard(&paths, &paths).unwrap();
    let asked = host.asked.lock().unwrap();
    for action in [
        "add -A",
        "restore --staged",
        "restore --worktree",
        "clean -f -q",
    ] {
        let calls: Vec<&String> = asked.iter().filter(|call| call.contains(action)).collect();
        assert_eq!(calls.len(), 1, "{action}: {asked:?}");
        assert!(calls[0].contains("a file") && calls[0].contains("b"));
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_remote_workspaces_files_get_their_marks_from_git_on_the_host() {
    let cache = std::env::temp_dir().join(format!("robotou-marks-host-{}", std::process::id()));
    std::fs::create_dir_all(&cache).unwrap();
    let file = cache.join("main.rs");
    std::fs::write(&file, "new\n").unwrap();
    let host = Arc::new(FakeHost {
        root: cache.clone(),
        asked: std::sync::Mutex::new(Vec::new()),
    });
    use_marks_host(Some((cache.clone(), host.clone())));
    let marks = line_marks_for(&file);
    // Elsewhere, this machine's git as before: the host is not asked.
    let before = host.asked.lock().unwrap().len();
    let _ = line_marks_for(&std::env::temp_dir().join("robotou-marks-elsewhere.rs"));
    let after = host.asked.lock().unwrap().len();
    use_marks_host(None);
    let _ = std::fs::remove_dir_all(&cache);
    assert_eq!(
        marks,
        vec![LineMark {
            line: 0,
            kind: MarkKind::Added
        }]
    );
    assert!(host
        .asked
        .lock()
        .unwrap()
        .iter()
        .any(|a| a.contains("diff -U0")));
    assert_eq!(
        before, after,
        "a file outside the cache is not asked of the host"
    );
}

#[test]
fn hunk_headers_become_line_marks() {
    let diff = "\
diff --git a/f b/f
--- a/f
+++ b/f
@@ -2,0 +3,2 @@ context
+new one
+new two
@@ -5 +6 @@
-old
+changed
@@ -8,3 +9,1 @@
-a
-b
-c
+replaced
@@ -12,2 +10,0 @@
-gone
-gone too
@@ -1,0 +1 @@
+top line
";
    let marks = parse_hunks(diff);
    let at = |line: usize, kind: MarkKind| LineMark { line, kind };
    assert_eq!(
        marks,
        vec![
            at(2, MarkKind::Added),
            at(3, MarkKind::Added),
            at(5, MarkKind::Modified),
            at(8, MarkKind::Modified),
            at(9, MarkKind::Deleted),
            at(10, MarkKind::Deleted),
            at(0, MarkKind::Added),
        ]
    );
}

#[test]
fn a_pane_without_git_says_so_and_refuses_empty_commits() {
    let mut pane = GitPane::new_detached();
    let mut buf = Buffer::empty(Rect::new(0, 0, 40, 4));
    pane.render(Rect::new(0, 0, 40, 4), &mut buf, true, &mut Vec::new());
    let text: String = (0..40).map(|x| buf[(x, 0)].symbol().to_string()).collect();
    assert!(text.starts_with("git: not started"), "{text}");

    let mut ctx = Ctx::new();
    assert!(pane.run_command("git.commit", &[], &mut ctx));
    assert_eq!(
        ctx.take_requests(),
        vec![Request::Notify("commit message required".into())]
    );
    let mut ctx = Ctx::new();
    pane.run_command("git.commit", &["fix".into(), "it".into()], &mut ctx);
    assert_eq!(
        ctx.take_requests(),
        vec![Request::Notify("not started".into())]
    );
}

fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, mods)
}

fn sample_changes() -> Vec<Change> {
    vec![
        Change {
            path: PathBuf::from("crates/app/src/main.rs"),
            staged: None,
            unstaged: Some('M'),
            orig_path: None,
        },
        Change {
            path: PathBuf::from("crates/app/src/lib.rs"),
            staged: Some('A'),
            unstaged: None,
            orig_path: None,
        },
        Change {
            path: PathBuf::from("notes.md"),
            staged: None,
            unstaged: Some('?'),
            orig_path: None,
        },
    ]
}

fn sample_commits() -> Vec<Commit> {
    vec![Commit {
        hash: "0123456789abcdef".into(),
        parents: Vec::new(),
        refs: vec!["HEAD".into(), "main".into()],
        author: "Ada".into(),
        time: 0,
        subject: "first".into(),
    }]
}

#[test]
fn changes_keys_navigate_fold_and_switch_views() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::SubTab(1), &mut ctx);
    let label = |p: &GitPane| p.rows[p.changes_sel].label.clone();
    assert_eq!(
        label(&pane),
        "lib.rs",
        "starts on the first file, the staged one"
    );

    // Left goes to the parent folder, Left again folds it, Right unfolds it.
    pane.handle_key(key(KeyCode::Left, KeyModifiers::NONE), &mut ctx);
    assert_eq!(
        pane.rows[pane.changes_sel].kind,
        RowKind::Folder { collapsed: false }
    );
    pane.handle_key(key(KeyCode::Left, KeyModifiers::NONE), &mut ctx);
    assert!(pane.rows[pane.changes_sel].kind == RowKind::Folder { collapsed: true });
    assert!(!pane.rows.iter().any(|r| r.label == "lib.rs"));
    pane.handle_key(key(KeyCode::Right, KeyModifiers::NONE), &mut ctx);
    assert!(pane.rows.iter().any(|r| r.label == "lib.rs"));

    pane.handle_key(key(KeyCode::Char('v'), KeyModifiers::NONE), &mut ctx);
    assert!(pane.flat);
    assert!(pane.rows.iter().any(|r| r.label == "crates/app/src/lib.rs"));
    pane.handle_key(key(KeyCode::Char('v'), KeyModifiers::NONE), &mut ctx);
    assert!(!pane.flat);

    pane.handle_key(key(KeyCode::End, KeyModifiers::NONE), &mut ctx);
    assert_eq!(label(&pane), "notes.md");
    pane.handle_key(key(KeyCode::Home, KeyModifiers::NONE), &mut ctx);
    assert_eq!(pane.changes_sel, 0);
}

#[test]
fn ctrl_k_prefills_the_command_line_and_only_ctrl_shift_k_pushes() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    let mut ctx = Ctx::new();
    let handled = pane.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL), &mut ctx);
    assert_eq!(handled, Handled::Yes);
    assert_eq!(
        ctx.take_requests(),
        vec![Request::Run {
            command: "cmdline.prefill".into(),
            args: vec!["git commit ".into()],
        }]
    );
    assert_eq!(
        pane.handle_key(key(KeyCode::Char('k'), KeyModifiers::ALT), &mut ctx),
        Handled::No
    );
    assert!(ctx.take_requests().is_empty());
    {
        let code = KeyCode::Char('K');
        let modifiers = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        let mut ctx = Ctx::new();
        assert_eq!(
            pane.handle_key(key(code, modifiers), &mut ctx),
            Handled::Yes
        );
        assert_eq!(
            ctx.take_requests(),
            vec![Request::Notify("git is not running in this pane".into())],
            "push reaches the worker path"
        );
    }
}

#[test]
fn shortcut_commands_open_the_palette_before_commit_or_push() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    for (command, arg, typed) in [
        ("git.commit", "--prompt", "git commit "),
        ("git.push", "--confirm", "git push"),
    ] {
        let mut ctx = Ctx::new();
        assert!(pane.run_command(command, &[arg.into()], &mut ctx));
        assert_eq!(
            ctx.take_requests(),
            vec![Request::Run {
                command: "cmdline.prefill".into(),
                args: vec![typed.into()],
            }]
        );
    }
}

#[test]
fn stage_key_without_a_worker_reports_instead_of_failing() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::SubTab(1), &mut ctx);
    pane.handle_key(key(KeyCode::Char('i'), KeyModifiers::NONE), &mut ctx);
    assert_eq!(
        ctx.take_requests(),
        vec![Request::Notify("git is not running in this pane".into())]
    );
}

#[test]
fn changes_mark_with_the_files_keys_and_follow_refreshes() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    let mut ctx = Ctx::new();
    pane.handle_event(&PaneEvent::SubTab(1), &mut ctx);
    pane.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut ctx);
    assert_eq!(pane.marks.len(), 1);
    assert!(pane.title().contains("1 marked"));
    pane.handle_key(key(KeyCode::Down, KeyModifiers::SHIFT), &mut ctx);
    assert!(!pane.marks.is_empty());
    pane.handle_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL), &mut ctx);
    assert_eq!(pane.marks.len(), 3);

    let marked = pane.marked_keys_in_order();
    pane.set_data(sample_commits(), sample_changes());
    assert_eq!(pane.marked_keys_in_order(), marked);
    let mut fewer = sample_changes();
    fewer.retain(|change| change.path != Path::new("notes.md"));
    pane.set_data(sample_commits(), fewer);
    assert_eq!(pane.marks.len(), 2);
    pane.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut ctx);
    assert!(pane.marks.is_empty());
}

#[test]
fn ctrl_and_shift_click_mark_changes_and_plain_click_clears() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    pane.sub = SubTab::Changes;
    let files: Vec<usize> = pane
        .rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| (row.kind == RowKind::File).then_some(i))
        .collect();
    let mut ctrl_click = mouse(
        MouseEventKind::Down(MouseButton::Left),
        2,
        files[0] as u16 + 1,
    );
    ctrl_click.modifiers = KeyModifiers::CONTROL;
    mouse_ctx(&mut pane, ctrl_click, false);
    assert_eq!(pane.marks.len(), 1);
    let mut shift_click = mouse(
        MouseEventKind::Down(MouseButton::Left),
        2,
        files[2] as u16 + 1,
    );
    shift_click.modifiers = KeyModifiers::SHIFT;
    mouse_ctx(&mut pane, shift_click, false);
    assert_eq!(pane.marks.len(), 3);
    mouse_ctx(
        &mut pane,
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            2,
            files[1] as u16 + 1,
        ),
        false,
    );
    assert!(pane.marks.is_empty());
}

#[test]
fn a_changed_marked_discard_question_only_arms_the_new_group() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    pane.sub = SubTab::Changes;
    let changes: Vec<ChangeKey> = pane
        .visible_change_keys()
        .into_iter()
        .filter(|key| key.section == Section::Changes)
        .collect();
    pane.marks.set([changes[0].clone()], None);
    let mut ctx = Ctx::new();
    pane.discard(&mut ctx);
    pane.marks.toggle(changes[1].clone());
    ctx.take_requests();
    pane.discard(&mut ctx);
    assert!(matches!(
        ctx.take_requests().as_slice(),
        [Request::Notify(text)] if text.starts_with("Delete again")
    ));
}

#[test]
fn a_partial_marked_write_keeps_only_the_failed_marks() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    let keys = pane.visible_change_keys();
    pane.marks.set([keys[0].clone(), keys[1].clone()], None);
    pane.marked_writes.insert(
        7,
        MarkedWrite {
            remaining: 2,
            parts: [
                (
                    0,
                    [(PathBuf::from(&keys[0].path), keys[0].clone())]
                        .into_iter()
                        .collect(),
                ),
                (
                    1,
                    [(PathBuf::from(&keys[1].path), keys[1].clone())]
                        .into_iter()
                        .collect(),
                ),
            ]
            .into_iter()
            .collect(),
            ..MarkedWrite::default()
        },
    );
    let mut ctx = Ctx::new();
    pane.apply(
        GitResult::BatchWritten {
            id: 7,
            part: 0,
            results: vec![worker::BatchWriteResult {
                paths: vec![PathBuf::from(&keys[0].path)],
                result: Ok(()),
            }],
        },
        &mut ctx,
    );
    pane.apply(
        GitResult::BatchWritten {
            id: 7,
            part: 1,
            results: vec![worker::BatchWriteResult {
                paths: vec![PathBuf::from(&keys[1].path)],
                result: Err("refused".into()),
            }],
        },
        &mut ctx,
    );
    assert!(!pane.marks.contains(&keys[0]));
    assert!(pane.marks.contains(&keys[1]));
    assert!(matches!(
        ctx.take_requests().last(),
        Some(Request::Notify(text)) if text == "1 done, 1 not done: refused"
    ));
}

#[test]
fn two_marked_writes_keep_their_own_results() {
    let root = std::env::temp_dir().join(format!("robotou-git-batches-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let host = Arc::new(ReviewGitHost {
        root: root.clone(),
        fail_path: Some("notes.md"),
        fail_clean: false,
        asked: std::sync::Mutex::new(Vec::new()),
    });
    let worker = GitWorker::spawn_with(root.clone(), host);
    let mut pane = GitPane::preloaded(&root, sample_commits(), sample_changes());
    pane.worker = Some(worker);
    pane.sub = SubTab::Changes;
    let main = pane
        .visible_change_keys()
        .into_iter()
        .find(|key| key.path.ends_with("main.rs"))
        .unwrap();
    let notes = pane
        .visible_change_keys()
        .into_iter()
        .find(|key| key.path == "notes.md")
        .unwrap();
    let mut ctx = Ctx::new();

    pane.marks.set([main.clone()], None);
    pane.toggle_stage(&mut ctx);
    pane.marks.set([notes.clone()], None);
    pane.toggle_stage(&mut ctx);
    wait_for_marked_writes(&mut pane, &mut ctx);

    let notices: Vec<String> = ctx
        .take_requests()
        .into_iter()
        .filter_map(|request| match request {
            Request::Notify(text) => Some(text),
            _ => None,
        })
        .collect();
    assert!(notices.iter().any(|text| text == "1 done, 0 not done"));
    assert!(notices
        .iter()
        .any(|text| text == "0 done, 1 not done: git add: refused"));
    assert!(pane.marks.contains(&notes));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn partial_discard_counts_each_git_group() {
    let root = std::env::temp_dir().join(format!("robotou-git-discard-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let host = Arc::new(ReviewGitHost {
        root: root.clone(),
        fail_path: None,
        fail_clean: true,
        asked: std::sync::Mutex::new(Vec::new()),
    });
    let worker = GitWorker::spawn_with(root.clone(), host.clone());
    let mut pane = GitPane::preloaded(&root, sample_commits(), sample_changes());
    pane.worker = Some(worker);
    pane.sub = SubTab::Changes;
    let keys = pane.visible_change_keys();
    let main = keys
        .iter()
        .find(|key| key.path.ends_with("main.rs"))
        .unwrap()
        .clone();
    let notes = keys
        .iter()
        .find(|key| key.path == "notes.md")
        .unwrap()
        .clone();
    pane.marks.set([main.clone(), notes.clone()], None);
    let mut ctx = Ctx::new();

    pane.discard(&mut ctx);
    ctx.take_requests();
    pane.discard(&mut ctx);
    wait_for_marked_writes(&mut pane, &mut ctx);

    assert!(!pane.marks.contains(&main));
    assert!(pane.marks.contains(&notes));
    assert!(ctx.take_requests().iter().any(
        |request| matches!(request, Request::Notify(text) if text == "1 done, 1 not done: git clean: refused")
    ));
    let asked = host.asked.lock().unwrap();
    assert_eq!(
        asked
            .iter()
            .filter(|call| call.contains("restore --worktree"))
            .count(),
        1
    );
    assert_eq!(
        asked
            .iter()
            .filter(|call| call.contains("clean -f -q"))
            .count(),
        1
    );
    drop(asked);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn saved_state_round_trips_view_flags_and_folds() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    pane.sub = SubTab::Changes;
    pane.flat = true;
    pane.collapsed
        .insert(changes::folder_key(Section::Changes, "crates/app"));
    let state = pane.save_state();
    let back = GitPane::from_state(&state);
    assert_eq!(back.sub, SubTab::Changes);
    assert!(back.flat);
    assert!(back.collapsed.contains("D:changes:crates/app"));
    assert_eq!(back.root, PathBuf::from("/repo"));
}

#[test]
fn log_and_changes_draw_from_known_data() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    let area = Rect::new(0, 0, 60, 6);
    let mut buf = Buffer::empty(area);
    pane.render(area, &mut buf, true, &mut Vec::new());
    let line = |buf: &Buffer, y: u16| -> String {
        (0..60).map(|x| buf[(x, y)].symbol().to_string()).collect()
    };
    assert!(
        line(&buf, 0).starts_with(" Log   Changes"),
        "{:?}",
        line(&buf, 0)
    );
    assert!(
        line(&buf, 1).contains("0123456 [HEAD] [main] first"),
        "{}",
        line(&buf, 1)
    );
    assert!(line(&buf, 1).starts_with("* 0123456"), "{}", line(&buf, 1));

    pane.handle_event(&PaneEvent::SubTab(1), &mut Ctx::new());
    let tall = Rect::new(0, 0, 60, 12);
    let mut buf = Buffer::empty(tall);
    pane.render(tall, &mut buf, true, &mut Vec::new());
    let line = |buf: &Buffer, y: u16| -> String {
        (0..60).map(|x| buf[(x, y)].symbol().to_string()).collect()
    };
    assert!(line(&buf, 1).starts_with("Staged (1)"), "{}", line(&buf, 1));
    assert!(
        line(&buf, 2).contains("▾ crates/app/src"),
        "{}",
        line(&buf, 2)
    );
    let shown: Vec<String> = (1..12).map(|y| line(&buf, y)).collect();
    assert!(
        shown.iter().any(|l| l.starts_with("Changes (2)")),
        "{shown:?}"
    );
    assert!(shown.iter().any(|l| l.contains("M main.rs")), "{shown:?}");
}

#[test]
fn repository_round_trip_in_a_temp_repo() {
    let Some(repo) = TempRepo::new("round") else {
        return;
    };
    repo.write("notes.txt", "one\ntwo\nthree\n");
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-q", "-m", "first commit"]);
    let git = GitRepo::discover(repo.path()).expect("a repository");
    assert_eq!(
        git.root.canonicalize().ok(),
        repo.path().canonicalize().ok()
    );

    let log = git.log(10).expect("log");
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].subject, "first commit");
    assert_eq!(log[0].author, "Test User");
    assert!(log[0].refs.contains(&"HEAD".to_string()));
    assert!(git.status().expect("status").is_empty());

    // An edit shows as an unstaged change and as a modified gutter line.
    repo.write("notes.txt", "one\n2 changed\nthree\nfour\n");
    let changes = git.status().expect("status");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].unstaged, Some('M'));
    assert_eq!(changes[0].staged, None);
    let marks = git
        .diff_lines(&repo.path().join("notes.txt"))
        .expect("lines");
    assert_eq!(
        marks,
        vec![
            LineMark {
                line: 1,
                kind: MarkKind::Modified
            },
            LineMark {
                line: 3,
                kind: MarkKind::Added
            },
        ]
    );
    let diff = git.diff_file(Path::new("notes.txt"), false).expect("diff");
    assert!(
        diff.contains("+2 changed") && diff.contains("-two"),
        "{diff}"
    );

    // Stage, check the staged diff, then unstage again.
    git.stage(&[PathBuf::from("notes.txt")]).expect("stage");
    let staged = git.status().expect("status");
    assert_eq!(staged[0].staged, Some('M'));
    assert!(git
        .diff_file(Path::new("notes.txt"), true)
        .expect("staged diff")
        .contains("+four"));
    git.unstage(&[PathBuf::from("notes.txt")]).expect("unstage");
    assert_eq!(git.status().expect("status")[0].staged, None);

    // Commit, then the log has two commits and the status is clean again.
    git.stage(&[PathBuf::from("notes.txt")]).expect("stage");
    git.commit("second commit").expect("commit");
    let log = git.log(10).expect("log");
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].subject, "second commit");
    assert_eq!(log[0].parents, vec![log[1].hash.clone()]);
    assert!(git.status().expect("status").is_empty());
    assert!(git.show(&log[0].hash).expect("show").contains("+2 changed"));
    assert!(git.show("not-a-hash").is_err());
    assert!(git.commit("   ").is_err());
}

#[test]
fn untracked_files_are_listed_and_diffed_as_new() {
    let Some(repo) = TempRepo::new("untracked") else {
        return;
    };
    repo.write("base.txt", "base\n");
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-q", "-m", "base"]);
    repo.write("fresh/new.rs", "fn main() {}\n");
    let git = GitRepo::discover(repo.path()).expect("repo");
    let changes = git.status().expect("status");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, PathBuf::from("fresh/new.rs"));
    assert_eq!(changes[0].unstaged, Some('?'));
    let diff = git
        .diff_file(Path::new("fresh/new.rs"), false)
        .expect("diff");
    assert!(diff.contains("+fn main() {}"), "{diff}");
    git.stage(&[PathBuf::from("fresh")]).expect("stage folder");
    assert_eq!(git.status().expect("status")[0].staged, Some('A'));
}

#[test]
fn unborn_repository_has_an_empty_log_and_no_panics() {
    let Some(repo) = TempRepo::new("unborn") else {
        return;
    };
    let git = GitRepo::discover(repo.path()).expect("repo");
    assert!(git.log(5).expect("log").is_empty());
    repo.write("a.txt", "a\n");
    let changes = git.status().expect("status");
    assert_eq!(changes[0].unstaged, Some('?'));
    git.stage(&[PathBuf::from("a.txt")]).expect("stage");
    git.unstage(&[PathBuf::from("a.txt")])
        .expect("unstage falls back to reset");
}

#[test]
fn discovery_of_a_missing_path_finds_nothing() {
    let missing = std::env::temp_dir().join(format!(
        "robotou-git-missing-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    assert!(GitRepo::discover(&missing).is_none());
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

fn mouse_ctx(pane: &mut GitPane, ev: MouseEvent, double: bool) -> Vec<Request> {
    let mut ctx = Ctx::new();
    ctx.set_double_click(double);
    pane.handle_mouse(ev, &mut ctx);
    ctx.take_requests()
}

#[test]
fn strip_click_switches_sub_tab() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    let left = MouseEventKind::Down(MouseButton::Left);
    mouse_ctx(&mut pane, mouse(left, 8, 0), false);
    assert_eq!(
        pane.sub,
        SubTab::Changes,
        "column 8 is on the Changes label"
    );
    mouse_ctx(&mut pane, mouse(left, 1, 0), false);
    assert_eq!(pane.sub, SubTab::Log, "column 1 is on the Log label");
    // Clicks past the labels do nothing.
    mouse_ctx(&mut pane, mouse(left, 40, 0), false);
    assert_eq!(pane.sub, SubTab::Log);
}

#[test]
fn click_selects_a_change_and_double_click_asks_for_its_diff() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    let left = MouseEventKind::Down(MouseButton::Left);
    mouse_ctx(&mut pane, mouse(left, 8, 0), false);
    let file = pane
        .rows
        .iter()
        .position(|r| r.kind == RowKind::File && r.label == "main.rs")
        .expect("a file row");
    // Row 1 of the body is the first visible row of the list.
    let row = file as u16 + 1;
    assert!(mouse_ctx(&mut pane, mouse(left, 3, row), false).is_empty());
    assert_eq!(pane.changes_sel, file);
    // Without a worker the diff request reports that git is not running here.
    assert_eq!(
        mouse_ctx(&mut pane, mouse(left, 3, row), true),
        vec![Request::Notify("git is not running in this pane".into())]
    );
}

#[test]
fn wheel_scrolls_the_list_without_running_anything() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    pane.page = 2;
    assert!(mouse_ctx(&mut pane, mouse(MouseEventKind::ScrollDown, 3, 1), false).is_empty());
    assert_eq!(pane.log_top, 1.min(pane.commits.len() - 1));
    assert!(pane.log_sel >= pane.log_top);
    mouse_ctx(&mut pane, mouse(MouseEventKind::ScrollUp, 3, 1), false);
    assert_eq!(pane.log_top, 0);
}

#[test]
fn changes_since_head_join_staged_unstaged_and_new_files() {
    let Some(repo) = TempRepo::new("since-head") else {
        return;
    };
    repo.write("a.txt", "one\n");
    repo.write("b.txt", "bee\n");
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-q", "-m", "base"]);
    repo.write("a.txt", "one\ntwo\n");
    repo.git(&["add", "a.txt"]);
    repo.write("a.txt", "one\ntwo\nthree\n");
    repo.write("new.txt", "fresh\n");
    let git = GitRepo::discover(repo.path()).expect("repo");
    let all = git.diff_since_head(None).expect("diff");
    // Staged and unstaged lines of a.txt in one diff against HEAD.
    assert!(all.contains("+two\n+three"), "{all}");
    assert!(all.contains("+fresh"), "{all}");
    assert!(!all.contains("b.txt"), "{all}");
    let one = git
        .diff_since_head(Some(&repo.path().join("new.txt")))
        .expect("diff");
    assert!(one.contains("+fresh") && !one.contains("a.txt"), "{one}");
    let clean = git
        .diff_since_head(Some(&repo.path().join("b.txt")))
        .expect("diff");
    assert_eq!(clean, "");
}

#[test]
fn a_click_on_the_strip_follows_the_width_of_the_translated_labels() {
    use robotou_core::i18n::{with_lang, Lang};
    // ` Log ` and ` Changes `, each and a space: Changes starts at column 6.
    assert_eq!(strip_sub_at(5), Some(SubTab::Log));
    assert_eq!(strip_sub_at(6), Some(SubTab::Changes));
    assert_eq!(strip_sub_at(16), None);
    // ` 日志 ` and ` 更改 ` take 6 cells each, so Changes starts at column 7.
    with_lang(Lang::ZhCn, || {
        assert_eq!(strip_sub_at(6), Some(SubTab::Log));
        assert_eq!(strip_sub_at(7), Some(SubTab::Changes));
        assert_eq!(strip_sub_at(13), Some(SubTab::Changes));
        assert_eq!(strip_sub_at(14), None);
    });
}

#[test]
fn discard_restores_tracked_files_deletes_new_ones_and_keeps_the_index() {
    let Some(repo) = TempRepo::new("discard") else {
        return;
    };
    repo.write("kept.txt", "one\n");
    repo.write("staged.txt", "a\n");
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-q", "-m", "first"]);
    repo.write("kept.txt", "changed\n");
    repo.write("staged.txt", "b\n");
    repo.git(&["add", "staged.txt"]);
    repo.write("new.txt", "fresh\n");
    let git = GitRepo::discover(repo.path()).expect("a repository");
    git.discard(&[PathBuf::from("kept.txt")], &[PathBuf::from("new.txt")])
        .expect("discard");
    // Restored as committed; git on Windows may write it with CRLF (`core.autocrlf`).
    assert_eq!(
        std::fs::read_to_string(repo.path().join("kept.txt"))
            .unwrap()
            .replace("\r\n", "\n"),
        "one\n"
    );
    assert!(!repo.path().join("new.txt").exists());
    let changes = git.status().expect("status");
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].staged, Some('M'), "the staged change stays");
}

#[test]
fn right_click_selects_the_row_and_delete_twice_discards_a_change() {
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), sample_changes());
    mouse_ctx(
        &mut pane,
        mouse(MouseEventKind::Down(MouseButton::Left), 8, 0),
        false,
    );
    let row_of = |pane: &GitPane, label: &str| {
        pane.rows
            .iter()
            .position(|r| r.kind == RowKind::File && r.label == label)
            .expect("a file row")
    };
    let main = row_of(&pane, "main.rs");
    let right = MouseEventKind::Down(MouseButton::Right);
    mouse_ctx(&mut pane, mouse(right, 3, main as u16 + 1), false);
    assert_eq!(pane.changes_sel, main, "the menu works on the row clicked");

    // Tooltips: a change says what it is; a commit its hash, author and refs.
    assert_eq!(
        pane.tooltip(3, main as u16 + 1).unwrap(),
        [
            "crates/app/src/main.rs",
            "changed, not staged: double click shows the diff"
        ]
    );
    let delete = |pane: &mut GitPane| {
        let mut ctx = Ctx::new();
        pane.handle_key(key(KeyCode::Delete, KeyModifiers::NONE), &mut ctx);
        ctx.take_requests()
    };
    assert_eq!(
        delete(&mut pane),
        [Request::Notify(
            "Delete again throws away the changes to 1 file; new files are deleted".into()
        )]
    );
    // The second press asks the worker (none here).
    assert_eq!(
        delete(&mut pane),
        [Request::Notify("git is not running in this pane".into())]
    );
    // Another key in between disarms it.
    delete(&mut pane);
    pane.handle_key(key(KeyCode::Down, KeyModifiers::NONE), &mut Ctx::new());
    pane.handle_key(key(KeyCode::Up, KeyModifiers::NONE), &mut Ctx::new());
    assert!(
        matches!(delete(&mut pane).as_slice(), [Request::Notify(t)] if t.starts_with("Delete again"))
    );
    // A staged change is not discarded here.
    let lib = row_of(&pane, "lib.rs");
    mouse_ctx(&mut pane, mouse(right, 3, lib as u16 + 1), false);
    assert_eq!(
        delete(&mut pane),
        [Request::Notify("select a change that is not staged".into())]
    );

    mouse_ctx(
        &mut pane,
        mouse(MouseEventKind::Down(MouseButton::Left), 2, 0),
        false,
    );
    let tip = pane.tooltip(10, 1).unwrap();
    assert_eq!(tip[0], "first");
    assert!(
        tip[1].starts_with("01234567 · Ada · ") && tip[1].ends_with("HEAD, main"),
        "{tip:?}"
    );
}

#[test]
fn name_status_reads_adds_renames_and_deletes() {
    let out = b"A\0a/new.rs\0R087\0old.md\0docs/new.md\0D\0gone.txt\0M\0b.rs\0";
    let files = crate::repo::parse_name_status(out);
    let shown: Vec<(char, &str)> = files.iter().map(|f| (f.letter, f.path.as_str())).collect();
    assert_eq!(
        shown,
        vec![
            ('A', "a/new.rs"),
            ('M', "b.rs"),
            ('R', "docs/new.md"),
            ('D', "gone.txt"),
        ]
    );
}

/// Draws `pane` and takes in what its worker answered until `done` holds.
fn pump_history(pane: &mut HistoryPane, ctx: &mut Ctx, done: impl Fn(&mut HistoryPane) -> bool) {
    let area = ratatui::layout::Rect::new(0, 0, 120, 30);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        pane.render(area, &mut buf, true, &mut Vec::new());
        pane.tick_ctx(ctx);
        if done(pane) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the history never came"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn screen_of(pane: &mut HistoryPane) -> String {
    let area = ratatui::layout::Rect::new(0, 0, 120, 30);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    pane.render(area, &mut buf, true, &mut Vec::new());
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn press_key(pane: &mut HistoryPane, code: KeyCode, ctx: &mut Ctx) {
    pane.handle_key(KeyEvent::new(code, KeyModifiers::NONE), ctx);
}

/// The history shows a commit's message and its files as a tree (a rename by its new path), and
/// Enter on a file asks to open its diff in that commit; the first commit's files are all added.
#[test]
fn the_history_shows_a_commits_files_as_a_tree_and_opens_their_diffs() {
    let Some(repo) = TempRepo::new("history") else {
        return;
    };
    repo.write("notes.txt", "one\n");
    repo.write("src/app/lib.rs", "fn a() {}\n");
    repo.git(&["add", "-A"]);
    repo.git(&["commit", "-q", "-m", "First"]);
    repo.git(&["mv", "notes.txt", "notes.md"]);
    repo.write("src/app/lib.rs", "fn a() {}\nfn b() {}\n");
    repo.git(&["add", "-A"]);
    repo.git(&[
        "commit",
        "-q",
        "-m",
        "Second commit\n\nIts body says why, at some length so that it wraps.",
    ]);

    let mut pane = HistoryPane::new(repo.path());
    let mut ctx = Ctx::new();
    pump_history(&mut pane, &mut ctx, |p| {
        p.status().is_some() && screen_has(p, "Its body says why")
    });
    let shown = screen_of(&mut pane);
    assert!(shown.contains("2 commits · all branches"), "{shown}");
    assert!(
        shown.contains("Second commit") && shown.contains("Test User <test@example.invalid>"),
        "{shown}"
    );
    assert!(shown.contains("2 file(s) changed"), "{shown}");
    assert!(
        shown.contains("R notes.md") && shown.contains("▾ src/app") && shown.contains("M lib.rs"),
        "{shown}"
    );

    // Tab to the files: the folder, then lib.rs; Enter opens its diff.
    press_key(&mut pane, KeyCode::Tab, &mut ctx);
    press_key(&mut pane, KeyCode::Down, &mut ctx);
    press_key(&mut pane, KeyCode::Enter, &mut ctx);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let (title, text) = loop {
        pane.tick_ctx(&mut ctx);
        if let Some((title, text)) = ctx.take_requests().into_iter().find_map(|r| match r {
            Request::OpenScratch { title, text, .. } => Some((title, text)),
            _ => None,
        }) {
            break (title, text);
        }
        assert!(std::time::Instant::now() < deadline, "no diff");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert!(title.ends_with(": src/app/lib.rs"), "{title}");
    assert!(text.contains("+fn b() {}"), "{text}");

    // Back to the log; the first commit added both files.
    press_key(&mut pane, KeyCode::Esc, &mut ctx);
    press_key(&mut pane, KeyCode::Down, &mut ctx);
    pump_history(&mut pane, &mut ctx, |p| screen_has(p, "A notes.txt"));
    let shown = screen_of(&mut pane);
    assert!(
        shown.contains("First") && shown.contains("A lib.rs"),
        "{shown}"
    );

    // Only this branch's history, then all again; the chosen commit stays chosen.
    press_key(&mut pane, KeyCode::Char('a'), &mut ctx);
    pump_history(&mut pane, &mut ctx, |p| screen_has(p, "this branch"));
    assert!(screen_of(&mut pane).contains("A notes.txt"));
}

fn screen_has(pane: &mut HistoryPane, needle: &str) -> bool {
    screen_of(pane).contains(needle)
}

#[test]
fn dragging_survives_background_refresh_only_while_the_same_list_is_shown() {
    use robotou_core::scrollbar::ScrollDrag;
    let commits: Vec<_> = (0..80)
        .map(|i| Commit {
            hash: format!("{i:040}"),
            ..sample_commits().remove(0)
        })
        .collect();
    let changes: Vec<_> = (0..80)
        .map(|i| Change {
            path: format!("{i:03}.rs").into(),
            ..sample_changes().remove(0)
        })
        .collect();
    let draw = |pane: &mut GitPane| {
        let area = Rect::new(2, 7, 64, 10);
        let mut bars = vec![];
        pane.render(area, &mut Buffer::empty(area), true, &mut bars);
        bars[0]
    };
    for sub in [SubTab::Log, SubTab::Changes] {
        let mut pane = GitPane::preloaded(Path::new("/repo"), commits.clone(), changes.clone());
        pane.sub = sub;
        let initial = draw(&mut pane);
        let drag = ScrollDrag::start(initial, initial.bar.thumb.y).unwrap();
        let mut next_commits = commits.clone();
        let mut next_changes = changes.clone();
        for step in 1..=5 {
            if sub == SubTab::Log {
                next_changes[0].path = format!("renamed-{step}").into();
            } else {
                next_commits[0].hash = format!("{step:040}");
            }
            pane.apply(
                GitResult::Refreshed {
                    commits: Ok(next_commits.clone()),
                    changes: Ok(next_changes.clone()),
                },
                &mut Ctx::new(),
            );
            let bar = draw(&mut pane);
            let first = drag
                .first_at(bar, bar.bar.track.y + step)
                .expect("refresh must keep the grip");
            assert!(first > bar.bar.position.first);
            pane.set_scrollbar(bar.part, first);
            assert_eq!(draw(&mut pane).bar.position.first, first);
        }
        next_changes[1].path = "replaced.rs".into();
        next_commits[1].hash = "abcdef".into();
        pane.set_data(next_commits, next_changes);
        assert_eq!(
            drag.first_at(draw(&mut pane), initial.bar.track.bottom()),
            None
        );
    }
}

#[test]
fn sticky_changes_select_the_folder_without_folding_or_diffing_it() {
    let changes = (0..30)
        .map(|i| Change {
            path: if i == 0 {
                "src/root.rs".into()
            } else {
                format!("src/lib/{i:02}.rs").into()
            },
            ..sample_changes().remove(0)
        })
        .collect();
    let mut pane = GitPane::preloaded(Path::new("/repo"), sample_commits(), changes);
    pane.sub = SubTab::Changes;
    let area = Rect::new(3, 7, 30, 8);
    let draw = |p: &mut GitPane| p.render(area, &mut Buffer::empty(area), true, &mut vec![]);
    draw(&mut pane);
    pane.set_scrollbar(robotou_core::ScrollbarPart::GitChanges, 12);
    draw(&mut pane);
    assert_eq!(pane.changes_top, 12);
    assert_eq!(pane.rows[pane.sticky.source(12, 0)].kind, RowKind::Header);
    assert!(mouse_ctx(
        &mut pane,
        mouse(MouseEventKind::Down(MouseButton::Left), 2, 3),
        true
    )
    .is_empty());
    assert_eq!(pane.rows[pane.changes_sel].path, "src/lib");
    assert!(pane.collapsed.is_empty());
    draw(&mut pane);
    assert!(pane.changes_top < 12);
    pane.set_scrollbar(robotou_core::ScrollbarPart::GitChanges, usize::MAX);
    draw(&mut pane);
    assert_eq!(pane.changes_top + pane.page, pane.rows.len());
}

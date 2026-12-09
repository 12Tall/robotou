//! The real binary as the server that keeps terminals: `robotou server attach` in a pseudo
//! terminal, as the terminal pane runs it, starts the server, shows a shell, and leaves it
//! running when it is killed; the next attach shows its screen again. Ignored by default because
//! it starts a detached server process; CI runs it on Linux and Windows with
//! `cargo test -p robotou --test server -- --ignored`.

use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, PtySize};

const TIMEOUT: Duration = Duration::from_secs(30);
const EXE: &str = env!("CARGO_BIN_EXE_robotou");

/// A shell and a line that makes it print `42` without `42` in the line itself.
fn shell_and_sum() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("cmd.exe", "set /a 40+2\r")
    } else {
        ("/bin/sh", "echo $((40+2))\r")
    }
}

/// `robotou server attach <name>` running in a PTY.
struct Attach {
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn std::io::Write + Send>,
    output: Receiver<Vec<u8>>,
    seen: Vec<u8>,
    /// Cursor position queries answered so far.
    answered: usize,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl Attach {
    fn start(dir: &Path, name: &str) -> Attach {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = CommandBuilder::new(EXE);
        cmd.args(["server", "attach", name, "--shell", shell_and_sum().0]);
        cmd.arg("--cwd");
        cmd.arg(std::env::temp_dir());
        cmd.arg("--dir");
        cmd.arg(dir);
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let (tx, output) = channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Attach {
            child,
            writer: pair.master.take_writer().unwrap(),
            output,
            seen: Vec::new(),
            answered: 0,
            _master: pair.master,
        }
    }

    fn send(&mut self, text: &str) {
        self.writer.write_all(text.as_bytes()).unwrap();
        self.writer.flush().unwrap();
    }

    /// Answers the cursor position queries a real terminal would: the Windows console host
    /// sends one at start and waits for it.
    fn answer_queries(&mut self) {
        let queries = self.seen.windows(4).filter(|w| w == b"\x1b[6n").count();
        while self.answered < queries {
            self.answered += 1;
            self.send("\x1b[1;1R");
        }
    }

    fn wait_for(&mut self, needle: &str) {
        let start = Instant::now();
        while !String::from_utf8_lossy(&self.seen).contains(needle) {
            let left = TIMEOUT.saturating_sub(start.elapsed());
            match self.output.recv_timeout(left) {
                Ok(bytes) => {
                    self.seen.extend_from_slice(&bytes);
                    self.answer_queries();
                }
                Err(_) => panic!(
                    "no {needle:?}; saw {:?}",
                    String::from_utf8_lossy(&self.seen)
                ),
            }
        }
    }
}

impl Drop for Attach {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `robotou server <args> --dir <dir>`: its exit code and output.
fn server(dir: &Path, args: &[&str]) -> (i32, String) {
    let out = Command::new(EXE)
        .arg("server")
        .args(args)
        .arg("--dir")
        .arg(dir)
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < TIMEOUT, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn a_kept_shell_outlives_its_attach_and_shows_again() {
    let dir = std::env::temp_dir().join(format!("robotou-server-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(server(&dir, &["status"]).0, 3, "no server yet");

    let mut first = Attach::start(&dir, "kept-1");
    first.send(shell_and_sum().1);
    first.wait_for("42");
    drop(first);

    // The shell runs on, shown nowhere.
    wait_until("the session is not listed unshown", || {
        let (code, out) = server(&dir, &["list"]);
        let list = robotou_core::sessions::parse_list(&out);
        code == 0 && list.iter().any(|s| s.name == "kept-1" && s.clients == 0)
    });

    let mut again = Attach::start(&dir, "kept-1");
    again.wait_for("42");
    drop(again);

    assert_eq!(server(&dir, &["kill", "kept-1"]).0, 0);
    wait_until("the killed session is still listed", || {
        server(&dir, &["list"]).1.trim().is_empty()
    });
    assert_eq!(server(&dir, &["stop"]).0, 0);
    wait_until("the server did not stop", || {
        server(&dir, &["status"]).0 == 3
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn a_kept_job_outlives_the_server_and_its_output_is_read_after() {
    let dir = std::env::temp_dir().join(format!("robotou-job-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let place = robotou_server::Place::at(&dir);
    let client = robotou_server::Client::connect_or_start(&place, Path::new(EXE)).unwrap();
    let argv: Vec<String> = if cfg!(windows) {
        [
            "cmd",
            "/c",
            "echo first& ping -n 5 127.0.0.1 >nul& echo second& exit 7",
        ]
        .map(String::from)
        .to_vec()
    } else {
        ["sh", "-c", "echo first; sleep 4; echo second; exit 7"]
            .map(String::from)
            .to_vec()
    };
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let id = client
        .job_start(&argv, &cwd, &Default::default(), "slow", "/w")
        .unwrap();
    wait_until("the job started", || {
        server(&dir, &["jobs"])
            .1
            .contains(&format!("{id}\trunning"))
    });
    // The server goes (as for an upgrade) while the job runs: the job's keeper is apart from it.
    drop(client);
    assert_eq!(server(&dir, &["stop"]).0, 0);
    wait_until("the server stopped", || server(&dir, &["status"]).0 == 3);
    assert!(
        server(&dir, &["jobs"])
            .1
            .contains(&format!("{id}\trunning")),
        "{}",
        server(&dir, &["jobs"]).1
    );
    // Read after, from the files: all of it, and its end.
    let (code, out) = server(&dir, &["logs", &id, "--follow"]);
    assert!(out.contains("first") && out.contains("second"), "{out:?}");
    assert_eq!(code, 7);
    assert!(server(&dir, &["jobs"])
        .1
        .contains(&format!("{id}\tended 7")));
    // And through a server started again.
    let client = robotou_server::Client::connect_or_start(&place, Path::new(EXE)).unwrap();
    let jobs = client.jobs(Some("/w")).unwrap();
    assert_eq!(jobs[0].code, Some(7));
    client.job_forget(&id).unwrap();
    client.stop().unwrap();
    wait_until("the server stopped", || server(&dir, &["status"]).0 == 3);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Whether a file under `dir` holds `text`.
fn in_a_file(dir: &Path, text: &str) -> bool {
    std::fs::read_dir(dir).unwrap().flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            return in_a_file(&path, text);
        }
        std::fs::read(&path).is_ok_and(|b| String::from_utf8_lossy(&b).contains(text))
    })
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn a_kept_job_gets_the_clients_environment_and_it_is_in_no_file() {
    let dir = std::env::temp_dir().join(format!("robotou-env-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let place = robotou_server::Place::at(&dir);
    let key = "robotou-test-key-5521";
    let mut environment = robotou_server::proto::Environment::here();
    environment.0.insert("ROBOTOU_TEST_KEY".into(), key.into());
    let client = robotou_server::Client::connect_or_start(&place, Path::new(EXE))
        .and_then(|c| c.with_environment(environment))
        .unwrap();
    // Says whether it has the key, and runs on while the files are looked at.
    let argv: Vec<String> = if cfg!(windows) {
        [
            "cmd",
            "/c",
            "(if defined ROBOTOU_TEST_KEY echo has-it)& ping -n 60 127.0.0.1 >nul",
        ]
        .map(String::from)
        .to_vec()
    } else {
        ["sh", "-c", "echo ${ROBOTOU_TEST_KEY:+has-it}; sleep 60"]
            .map(String::from)
            .to_vec()
    };
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let id = client
        .job_start(&argv, &cwd, &Default::default(), "env", "/w")
        .unwrap();
    wait_until("the job has the key", || {
        server(&dir, &["logs", &id]).1.contains("has-it")
    });
    assert!(in_a_file(&dir, "has-it"), "its files are looked at");
    assert!(!in_a_file(&dir, key), "the key was written to disk");
    client
        .job_signal(&id, robotou_server::proto::Signal::Kill)
        .unwrap();
    wait_until("the job ended", || {
        !server(&dir, &["jobs"]).1.contains("running")
    });
    client.stop().unwrap();
    wait_until("the server stopped", || server(&dir, &["status"]).0 == 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn the_local_link_starts_the_server_and_starts_it_again_when_it_went() {
    use robotou_remote::server_files::Link;
    let dir = std::env::temp_dir().join(format!("robotou-link-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let place = robotou_server::Place::at(&dir);
    let link = robotou_remote::HostLink::new(move || {
        let environment = robotou_server::proto::Environment::here();
        let local = robotou_server::local::connect_at(&place, Path::new(EXE), environment)?;
        assert_eq!(local.on_a_thread, None);
        Ok(Link::client(local.client))
    });
    let argv = ["git", "--version"].map(String::from);
    let run = || {
        let wait = Duration::from_secs(20);
        let ran = link.with(|c| c.run(&argv, "", &Default::default(), b"", wait));
        String::from_utf8_lossy(&ran.unwrap().stdout).into_owned()
    };
    assert!(run().starts_with("git version"));
    assert_eq!(server(&dir, &["stop"]).0, 0);
    wait_until("the server stopped", || server(&dir, &["status"]).0 == 3);
    assert!(run().starts_with("git version"));
    assert_eq!(server(&dir, &["stop"]).0, 0);
    wait_until("the server stopped", || server(&dir, &["status"]).0 == 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn git_on_this_machine_runs_through_the_server() {
    use robotou_git::{GitHost as _, GitRepo, LocalGit};
    use robotou_remote::server_files::Link;
    let dir = std::env::temp_dir().join(format!("robotou-git-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let repo = dir.join("a repo é");
    std::fs::create_dir_all(&repo).unwrap();
    let place = robotou_server::Place::at(dir.join("run"));
    let link = robotou_remote::HostLink::new(move || {
        let environment = robotou_server::proto::Environment::here();
        let local = robotou_server::local::connect_at(&place, Path::new(EXE), environment)?;
        assert_eq!(local.on_a_thread, None);
        Ok(Link::client(local.client))
    });
    let git = std::sync::Arc::new(robotou_remote::git::LocalServerGit::new(
        std::sync::Arc::new(link),
    ));
    assert!(git.available());
    assert_eq!(git.run(&repo, &["init", "-q"]).unwrap().code, Some(0));
    std::fs::write(repo.join("new.txt"), "one\n").unwrap();
    let found = GitRepo::discover_with(&repo, git.clone()).expect("a repository");
    assert!(robotou_core::same_file(&found.root, &repo));
    let changes = found.status().unwrap();
    assert_eq!(changes.len(), 1);
    assert!(changes[0].path.ends_with("new.txt"));
    assert!(git.run(&dir.join("absent"), &["status"]).is_err());

    // How much longer than as a child of robotou (printed, not checked: CI's machines vary).
    let median = |host: &dyn robotou_git::GitHost| {
        let mut took: Vec<Duration> = (0..51)
            .map(|_| {
                let since = std::time::Instant::now();
                let out = host.run(&repo, &["status", "--porcelain"]).unwrap();
                assert_eq!(out.code, Some(0));
                since.elapsed()
            })
            .collect();
        took.sort();
        took[25]
    };
    let (child, server_took) = (median(&LocalGit), median(&*git));
    println!("git status: {child:?} as a child, {server_took:?} through the server");

    drop((found, git));
    assert_eq!(server(&dir.join("run"), &["stop"]).0, 0);
    wait_until("the server stopped", || {
        server(&dir.join("run"), &["status"]).0 == 3
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn a_large_tree_is_listed_through_the_server() {
    use robotou_core::workspace_fs::{FileSystemBackend, LocalBackend};
    use robotou_remote::server_files::{Link, ServerFiles};
    let dir = std::env::temp_dir().join(format!("robotou-walk-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let project = dir.join("project");
    for d in 0..500 {
        let folder = project.join(format!("module-{:02}/part-{d:03}", d % 50));
        std::fs::create_dir_all(&folder).unwrap();
        for f in 0..100 {
            std::fs::write(folder.join(format!("some_file_name_{f}.rs")), "").unwrap();
        }
    }
    let place = robotou_server::Place::at(dir.join("run"));
    let link = std::sync::Arc::new(robotou_remote::HostLink::new(move || {
        let environment = robotou_server::proto::Environment::here();
        robotou_server::local::connect_at(&place, Path::new(EXE), environment)
            .map(|local| Link::client(local.client))
    }));
    let median = |files: &dyn FileSystemBackend| {
        let mut took: Vec<Duration> = (0..11)
            .map(|_| {
                let since = std::time::Instant::now();
                assert_eq!(files.list_files(100_000).unwrap().len(), 50_000);
                since.elapsed()
            })
            .collect();
        took.sort();
        took[5]
    };
    let here = median(&LocalBackend::new(&project));
    let through = median(&ServerFiles::on(link, &project.to_string_lossy()));
    // Printed, not checked: CI's machines vary.
    println!("50,000 files: {here:?} here, {through:?} through the server");
    assert_eq!(server(&dir.join("run"), &["stop"]).0, 0);
    wait_until("the server stopped", || {
        server(&dir.join("run"), &["status"]).0 == 3
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn a_file_is_opened_and_saved_through_the_server() {
    use robotou_remote::server_files::{HereFiles, Link};
    use robotou_server::files::{Direct, TextFiles};
    use robotou_server::proto::WriteBase;
    let dir = std::env::temp_dir().join(format!("robotou-open-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("big.txt");
    let text = vec![b'x'; 1024 * 1024];
    let place = robotou_server::Place::at(dir.join("run"));
    let link = std::sync::Arc::new(robotou_remote::HostLink::new(move || {
        let environment = robotou_server::proto::Environment::here();
        robotou_server::local::connect_at(&place, Path::new(EXE), environment)
            .map(|local| Link::client(local.client))
    }));
    let through = HereFiles::new(link);
    let version = through.write(&file, WriteBase::New, text.clone());
    let version = version.unwrap().unwrap();
    assert!(std::fs::read(&file).unwrap() == text);
    let times = |files: &dyn TextFiles| {
        let median = |op: &dyn Fn()| {
            let mut took: Vec<Duration> = (0..21)
                .map(|_| {
                    let since = Instant::now();
                    op();
                    since.elapsed()
                })
                .collect();
            took.sort();
            took[10]
        };
        let read = median(&|| assert!(files.read(&file, 2_000_000).unwrap() == text));
        let write = median(&|| {
            let written = files.write(&file, WriteBase::Any, text.clone());
            assert!(written.unwrap().is_ok());
        });
        (read, write)
    };
    // Printed, not checked: CI's machines vary.
    println!("1 MB, opened and saved: {:?} here", times(&Direct));
    println!("1 MB, opened and saved: {:?} through it", times(&through));

    // The server stopped meanwhile: it is started again, and the check still holds.
    assert_eq!(server(&dir.join("run"), &["stop"]).0, 0);
    std::fs::write(&file, "theirs").unwrap();
    let refused = through.write(&file, WriteBase::Version(version), text.clone());
    assert!(refused.unwrap().is_err());
    assert_eq!(through.read(&file, 10).unwrap(), b"theirs");
    through.make_folders(&dir.join("a/b/c")).unwrap();
    assert!(dir.join("a/b/c").is_dir());
    let missing = through.read(&dir.join("missing"), 10).unwrap_err();
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    let large = through.read(&file, 3).unwrap_err();
    assert_eq!(large.kind(), std::io::ErrorKind::FileTooLarge);
    assert_eq!(server(&dir.join("run"), &["stop"]).0, 0);
    wait_until("the server stopped", || {
        server(&dir.join("run"), &["status"]).0 == 3
    });
    let _ = std::fs::remove_dir_all(&dir);
}

/// A terminal pane as robotou has it, with its shells kept, drawn once so that they start.
fn kept_pane(state: Option<&serde_json::Value>, root: &Path) -> robotou_term::TerminalPane {
    use robotou_core::Pane as _;
    let mut pane = match state {
        Some(state) => robotou_term::TerminalPane::from_state(state),
        None => robotou_term::TerminalPane::new(root.to_path_buf()),
    };
    let mut ctx = robotou_core::Ctx::new();
    pane.run_command("term.keep_running", &["on".into()], &mut ctx);
    let area = ratatui::layout::Rect::new(0, 0, 100, 24);
    pane.render(
        area,
        &mut ratatui::buffer::Buffer::empty(area),
        true,
        &mut Vec::new(),
    );
    pane
}

#[test]
#[ignore = "starts a detached server process; run explicitly"]
fn kept_shells_outlive_their_pane_and_are_not_shared() {
    use robotou_core::Pane as _;
    let dir = std::env::temp_dir().join(format!("robotou-kept-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let run = dir.join("run");
    robotou_term::kept::use_server_at(robotou_server::Place::at(run.clone()), EXE.into());
    let mut ctx = robotou_core::Ctx::new();
    let names = |pane: &robotou_term::TerminalPane| -> Vec<String> {
        pane.kept_sessions().into_iter().map(|(_, k)| k).collect()
    };
    let alive = |name: &str| robotou_term::kept::list().iter().any(|s| s.name == name);
    let shows = |pane: &mut robotou_term::TerminalPane| {
        pane.tick();
        let shown = pane.recent_output(20).unwrap_or_default();
        shown.contains("kept-marker")
    };

    let mut first = kept_pane(None, &project);
    let name = names(&first)[0].clone();
    wait_until("the shell is shown", || {
        first.tick();
        robotou_term::kept::attached(&name)
    });
    first.run_command("term.paste", &["echo kept-marker".into()], &mut ctx);
    wait_until("the shell echoes", || shows(&mut first));
    let state = first.save_state();

    // A second robotou in the same folder, resuming the same session, gets a shell of its own.
    let mut second = kept_pane(Some(&state), &project);
    let other = names(&second)[0].clone();
    assert_ne!(other, name, "the shell the first one shows is left to it");
    // Asked for by name (the Sessions tab), it is shown there too, in one sub-tab.
    for _ in 0..2 {
        second.run_command("term.attach_kept", std::slice::from_ref(&name), &mut ctx);
        assert_eq!(names(&second), [other.clone(), name.clone()]);
    }
    wait_until("it is shown in both", || shows(&mut second));

    // Both go, as with `detach`: the shells stay, and the next start shows the first one again.
    drop(first);
    drop(second);
    wait_until("nothing shows it", || !robotou_term::kept::attached(&name));
    assert!(alive(&name) && alive(&other));
    let mut again = kept_pane(Some(&state), &project);
    assert_eq!(names(&again), std::slice::from_ref(&name));
    wait_until("its screen is back", || shows(&mut again));

    // `quit` ends its shells, not another robotou's.
    again.run_command("term.end_kept", &[], &mut ctx);
    wait_until("the shell ended", || !alive(&name));
    assert!(alive(&other));
    drop(again);
    assert_eq!(server(&run, &["stop"]).0, 0);
    wait_until("the server stopped", || server(&run, &["status"]).0 == 3);
    let _ = std::fs::remove_dir_all(&dir);
}

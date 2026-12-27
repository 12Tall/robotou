//! Only the manager processes created here are terminated. Never use the
//! user's server, workspace or shell profile.
use robotou_server::{
    client::{Attached, Incoming},
    place::Place,
    proto::CAN_TERMINAL_MANAGER,
    Client,
};
use std::{
    process::{Child, Command},
    thread::sleep,
    time::{Duration, Instant},
};

struct Host {
    dir: tempfile::TempDir,
    place: Place,
    manager: Option<Child>,
}

fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for test server"
        );
        sleep(Duration::from_millis(20));
    }
}

impl Host {
    fn new() -> Self {
        #[cfg(unix)]
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(windows)]
        let dir = tempfile::tempdir().unwrap();
        let place = Place::at(dir.path().join("run"));
        Self {
            dir,
            place,
            manager: None,
        }
    }
    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_robotou"));
        cmd.arg("server")
            .arg("--dir")
            .arg(self.place.dir())
            .env("ROBOTOU_HOME", self.dir.path())
            .env("ROBOTOU_SERVER_DIR", self.place.dir())
            .env("HOME", self.dir.path())
            .env("USERPROFILE", self.dir.path())
            .env_remove("ENV")
            .env_remove("BASH_ENV")
            .current_dir(self.dir.path());
        cmd
    }
    fn start(&mut self) -> Client {
        assert!(self.manager.is_none());
        self.manager = Some(self.cmd().arg("run").spawn().unwrap());
        until(|| {
            assert!(self.manager.as_mut().unwrap().try_wait().unwrap().is_none());
            Client::connect(&self.place).is_ok()
        });
        let c = Client::connect(&self.place).unwrap();
        assert!(c.can(CAN_TERMINAL_MANAGER));
        c
    }
    fn crash(&mut self) {
        let mut manager = self.manager.take().unwrap();
        manager.kill().unwrap();
        manager.wait().unwrap();
    }
    fn open(&self, c: &Client, name: &str) -> Attached {
        let shell = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        c.attach(name, self.dir.path().to_str().unwrap(), shell, 24, 80)
            .unwrap()
    }
    fn active(&self) -> Vec<Place> {
        [Place::at(self.place.dir().join("pty-v1"))]
            .into_iter()
            .filter(robotou_server::daemon::holds)
            .collect()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Ok(client) = Client::connect(&self.place) {
            let _ = client.stop();
        }
        let beside = Place::at(self.place.dir().join("beside-v2"));
        for place in self
            .active()
            .into_iter()
            .chain([beside.clone(), Place::at(beside.dir().join("pty-v1"))])
        {
            if let Ok(c) = Client::connect(&place) {
                let _ = c.stop();
            }
        }
        if let Some(mut child) = self.manager.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn check(term: &Attached, unix: &str, windows: &str, answer: &str) {
    let line = if cfg!(windows) { windows } else { unix };
    assert!(!line.contains(answer));
    term.input(format!("{line}\r").as_bytes()).unwrap();
    let mut bytes = Vec::new();
    until(|| {
        if let Some(event) = term.next_timeout(Duration::from_millis(150)).unwrap() {
            let Incoming::Output(output) = event else {
                panic!("terminal ended")
            };
            bytes.extend(output);
        }
        String::from_utf8_lossy(&bytes).contains(answer)
    });
}

#[test]
fn manager_loss_and_queued_restart_preserve_the_same_shell() {
    let mut host = Host::new();
    let client = host.start();
    let a = host.open(&client, "first");
    let b = host.open(&client, "second");
    assert!(a.created() && b.created());
    assert_eq!(host.active().len(), 1);
    a.resize(27, 88).unwrap();
    check(&a, "v=600; v=$((v+14)); echo $v", "set /a v=600+14", "614");
    check(&b, "v=511; echo $((v+2))", "set /a v=510+3", "513");
    client.set_session_label("first", "keep me").unwrap();
    let id = client.workspaces().unwrap().unassigned[0]
        .instance
        .clone()
        .unwrap();
    assert_eq!(client.lifecycle(false).unwrap().terminals, 2);
    host.crash();
    check(&a, "echo $((v+2))", "set /a v+2", "616");
    check(&b, "echo $((v+6))", "set /a v+4", "517");
    drop((client, a, b));
    let client = host.start();
    assert_eq!(client.list().unwrap().len(), 2);
    assert_eq!(client.list().unwrap()[0].display_name, "keep me");
    assert!(client.resume("first", "stale", None).is_err());
    assert!(client.resume("absent", &id, None).is_err());
    assert_eq!(host.active().len(), 1);
    let (a, info) = client.resume("first", &id, None).unwrap();
    assert_eq!((info.rows, info.cols), (27, 88));
    check(&a, "echo $((v+3))", "set /a v+3", "617");
    client.kill("second").unwrap();
    until(|| client.list().unwrap().len() == 1);
    assert!(client.lifecycle(true).unwrap().restarting);
    assert!(host.manager.as_mut().unwrap().try_wait().unwrap().is_none());
    drop(client);
    until(|| host.manager.as_mut().unwrap().try_wait().unwrap().is_some());
    host.manager = None;
    check(&a, "echo $((v+4))", "set /a v+4", "618");
    drop(a);
    let client = host.start();
    let (a, _) = client.resume("first", &id, None).unwrap();
    check(&a, "echo $((v+5))", "set /a v+5", "619");
    client.stop().unwrap();
    until(|| host.active().is_empty());
}

fn relay(host: &Host) -> (Child, Client) {
    use std::process::Stdio;
    let mut relay = host
        .cmd()
        .arg("stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let client = Client::over(relay.stdout.take().unwrap(), relay.stdin.take().unwrap()).unwrap();
    (relay, client)
}

#[test]
fn ssh_relay_multiplexes_and_reconnects_without_replaying_input() {
    let mut host = Host::new();
    let manager = host.start();
    let (mut bridge, c) = relay(&host);
    let a = host.open(&c, "a");
    let b = host.open(&c, "b");
    check(&a, "x=700; echo $((x+5))", "set /a x=700+5", "705");
    check(&b, "echo $((800+1))", "set /a 800+1", "801");
    let id = c.workspaces().unwrap().unassigned[0]
        .instance
        .clone()
        .unwrap();
    assert_eq!(
        Client::connect(&host.active()[0])
            .unwrap()
            .list()
            .unwrap()
            .len(),
        2
    );
    host.crash();
    until(|| bridge.try_wait().unwrap().is_some());
    drop((manager, c, a, b));
    let manager = host.start();
    let (mut bridge, c) = relay(&host);
    let (a, info) = c
        .resume(
            "a",
            &id,
            Some(robotou_server::proto::HistoryLimit {
                max_lines: 128,
                max_bytes: 4096,
            }),
        )
        .unwrap();
    assert!(info.history.is_some());
    check(&a, "echo $((x+6))", "set /a x+1", "706");
    assert!(manager.lifecycle(true).unwrap().restarting);
    drop(manager);
    check(&a, "echo $((x+7))", "set /a x+2", "707");
    c.kill("b").unwrap();
    c.kill("a").unwrap();
    until(|| host.active().is_empty());
    drop((c, a));
    until(|| bridge.try_wait().unwrap().is_some());
    until(|| host.manager.as_mut().unwrap().try_wait().unwrap().is_some());
}

#[test]
fn competing_clients_open_one_shell_and_a_stale_instance_cannot_claim_its_replacement() {
    let mut host = Host::new();
    let manager = host.start();
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let c = Client::connect(&host.place).unwrap();
                    barrier.wait();
                    host.open(&c, "race").created()
                })
            })
            .collect();
        assert_eq!(
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .filter(|made| *made)
                .count(),
            1
        );
    });
    let id = manager.workspaces().unwrap().unassigned[0]
        .instance
        .clone()
        .unwrap();
    manager.kill("race").unwrap();
    until(|| manager.list().unwrap().is_empty());
    let replacement = host.open(&manager, "race");
    assert!(replacement.created());
    assert!(manager.resume("race", &id, None).is_err());
    check(&replacement, "echo $((7*117))", "set /a 7*117", "819");
    manager.stop().unwrap();
}

#[test]
fn cli_finds_the_host_after_restart_while_the_terminal_keeps_writing() {
    let mut host = Host::new();
    let manager = host.start();
    let a = host.open(&manager, "cli");
    let id = manager.workspaces().unwrap().unassigned[0]
        .instance
        .clone()
        .unwrap();
    drop(manager);
    assert!(host.cmd().arg("restart").status().unwrap().success());
    until(|| host.manager.as_mut().unwrap().try_wait().unwrap().is_some());
    check(&a, "echo $((8*111))", "set /a 8*111", "888");
    let inventory = host.cmd().arg("workspaces").output().unwrap();
    assert!(inventory.status.success());
    assert!(String::from_utf8_lossy(&inventory.stdout).contains(&id));
    assert!(host.cmd().arg("stop").status().unwrap().success());
    until(|| host.active().is_empty() && !robotou_server::daemon::holds(&host.place));
}

/// A host still winding down looks like one whose manager was lost: the next `status` would start
/// a new manager, and the server just stopped would be back.
#[test]
fn a_stopped_server_is_not_started_again_by_the_next_command() {
    let mut host = Host::new();
    let manager = host.start();
    let shell = host.open(&manager, "stopped");
    check(&shell, "echo $((8*111))", "set /a 8*111", "888");
    manager.stop().unwrap();
    assert!(host.active().is_empty(), "the host outlived the stop");
    drop((shell, manager));
    until(|| host.manager.as_mut().unwrap().try_wait().unwrap().is_some());
    let status = host.cmd().arg("status").output().unwrap();
    assert_eq!(status.status.code(), Some(3));
    assert!(!robotou_server::daemon::holds(&host.place));
}

/// Supply a separately built 0.10.4 server to exercise the original wire format.
#[test]
#[ignore = "requires ROBOTOU_TEST_SERVER_104"]
fn legacy_sessions_stay_on_the_old_daemon_and_new_shells_share_the_host() {
    let mut host = Host::new();
    let mut old = Command::new(std::env::var_os("ROBOTOU_TEST_SERVER_104").unwrap());
    old.args(["server", "run", "--dir"])
        .arg(host.place.dir())
        .current_dir(host.dir.path())
        .env("HOME", host.dir.path())
        .env("ROBOTOU_HOME", host.dir.path())
        .env("USERPROFILE", host.dir.path());
    host.manager = Some(old.spawn().unwrap());
    until(|| Client::connect(&host.place).is_ok());
    let old = Client::connect(&host.place).unwrap();
    let original = host.open(&old, "original");
    check(&original, "v=331; echo $((v+1))", "set /a v=330+2", "332");
    let (mut bridge, combined) = relay(&host);
    assert!(combined.can(CAN_TERMINAL_MANAGER));
    let same = host.open(&combined, "original");
    assert!(!same.created());
    check(&same, "echo $((v+2))", "set /a v+1", "333");
    let new = host.open(&combined, "new");
    assert!(new.created());
    assert_eq!(old.list().unwrap().len(), 1);
    let list = combined.workspaces().unwrap();
    assert_eq!(list.unassigned.len(), 2);
    assert!(list.unassigned[0].instance.is_some());
    assert!(list.unassigned[1].instance.is_none());
    assert!(combined.resume("original", "fake", None).is_err());
    combined.stop().unwrap();
    until(|| bridge.try_wait().unwrap().is_some());
    check(&original, "echo $((v+3))", "set /a v+2", "334");
    old.stop().unwrap();
}

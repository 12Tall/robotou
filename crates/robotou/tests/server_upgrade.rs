//! Local OpenSSH SFTP subprocess + two clients on an isolated real daemon.
//! Run with cargo test -p robotou --test server_upgrade -- --ignored --nocapture
#![cfg(target_os = "linux")]

use robotou_remote::{deploy, RunOutput, Sftp, SshError, Transport};
use robotou_server::{Attached, Client, Incoming, Place};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

struct Shell<'a>(&'a Path, bool);
impl Transport for Shell<'_> {
    fn run(&self, _: &str, cmd: &str, _: Duration, _: &AtomicBool) -> Result<RunOutput, SshError> {
        assert!(!cmd.contains("server stop"));
        let out = Command::new("sh")
            .args(["-c", cmd])
            .env("ROBOTOU_HOME", self.0)
            .env("ROBOTOU_SERVER_DIR", self.0.join("run"))
            .output()
            .unwrap();
        if self.1 && cmd.contains("server delta-v1 ") && out.status.success() {
            let nonce = cmd.split_whitespace().last().unwrap();
            assert!(nonce.bytes().all(|b| b.is_ascii_digit()));
            let candidate = self.0.join(format!(".robotou/bin/.robotou.upload-{nonce}"));
            assert!(candidate.is_file());
            fs::write(candidate, b"simulated corruption").unwrap();
        }
        Ok(RunOutput {
            status: out.status.code(),
            stdout: out.stdout,
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}
struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn answer(t: &Attached, cmd: &[u8], result: &str) {
    t.input(cmd).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut buffer = Vec::new();
    while Instant::now() < deadline {
        match t.next_timeout(Duration::from_secs(2)).unwrap().unwrap() {
            Incoming::Output(data) => buffer.extend_from_slice(&data),
            _ => panic!("lost the terminal during upgrade"),
        }
        if String::from_utf8_lossy(&buffer).contains(result) {
            return;
        }
    }
    panic!("shell did not answer");
}

#[test]
#[ignore = "needs strip and openssh-sftp-server"]
fn a_delta_upgrade_keeps_two_clients_and_the_original_shell_alive() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let installed = deploy::install_path(home.to_str().unwrap(), false);
    let bin = Path::new(&installed).parent().unwrap();
    fs::create_dir_all(bin).unwrap();
    assert!(Command::new("strip")
        .arg("-o")
        .arg(&installed)
        .arg(env!("CARGO_BIN_EXE_robotou"))
        .status()
        .unwrap()
        .success());
    let place = Place::at(home.join("run"));
    let mut daemon = Daemon(
        Command::new(&installed)
            .args(["server", "run"])
            .env("ROBOTOU_HOME", home)
            .env("ROBOTOU_SERVER_DIR", place.dir())
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    let a = loop {
        if let Ok(client) = Client::connect(&place) {
            break client;
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(20));
    };
    let b = Client::connect(&place).unwrap();
    let terminal = b
        .attach("other", home.to_str().unwrap(), "/bin/sh", 24, 80)
        .unwrap();
    answer(&terminal, b"value=9830; echo $((value+1))\r", "9831");
    let original = fs::read(&installed).unwrap();
    let mut new = original.clone();
    new.extend_from_slice(b"incremental upgrade fixture");
    let digest = format!("{:x}", Sha256::digest(&new));
    let upload = |cancel_at_end: bool, corrupt: bool| {
        let mut sent = 0;
        let cancel = AtomicBool::new(false);
        let result = deploy::install_with(
            &Shell(home, corrupt),
            || {
                let server = std::env::var_os("ROBOTOU_TEST_SFTP_SERVER")
                    .unwrap_or_else(|| "/usr/lib/openssh/sftp-server".into());
                Sftp::spawn(Command::new(server))
            },
            "isolated",
            home.to_str().unwrap(),
            false,
            &new,
            &digest,
            &cancel,
            &mut |done, total| {
                if done == total {
                    sent += done;
                    if cancel_at_end {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
            },
        );
        assert_eq!(fs::read_dir(bin).unwrap().count(), 1);
        if corrupt {
            assert!(
                sent > new.len() as u64,
                "a failed delta must retry with the full binary"
            );
        } else {
            assert!(sent > 0 && sent < new.len() as u64 / 10);
        }
        println!("sent {sent} bytes for {}-byte build", new.len());
        result
    };
    assert!(upload(true, false).is_err());
    assert!(fs::read(&installed).unwrap() == original);
    upload(false, false).unwrap();
    assert!(fs::read(&installed).unwrap() == new);
    upload(false, true).unwrap();
    assert!(fs::read(&installed).unwrap() == new);
    assert!(daemon.0.try_wait().unwrap().is_none());
    assert_eq!(a.list().unwrap()[0].name, "other");
    answer(&terminal, b"echo $((value+2))\r", "9832");
    assert!(b.info().is_ok());
    a.kill("other").unwrap();
    a.stop().unwrap();
    assert!(daemon.0.wait().unwrap().success());
}

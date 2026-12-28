//! One local interpreter per notebook, with blocking pipe I/O off the UI thread.
use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

pub(super) struct Kernel {
    child: Child,
    send: SyncSender<String>,
    reply: Receiver<Value>,
    started: Instant,
    dir: PathBuf,
}

impl Kernel {
    pub(super) fn start(dir: &Path, engine: Engine) -> Result<Self, String> {
        let (send, jobs) = mpsc::sync_channel::<String>(1);
        let (tx, reply) = mpsc::sync_channel(1);
        let child = match engine {
            Engine::Jx => {
                #[cfg(unix)]
                {
                    super::jx::spawn(dir, jobs, tx)
                }
                #[cfg(not(unix))]
                return Err(t!("JX requires a Unix host with jx installed."));
            }
            Engine::Python | Engine::Node => Self::json_worker(dir, engine, jobs, tx),
        }
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                match engine {
                    Engine::Jx => return t!("JX needs jx on PATH or an absolute ROBOTOU_JX path."),
                    Engine::Node => return t!("Node.js needs node on PATH."),
                    _ => {}
                }
            }
            t!(
                "Cannot start {kernel}: {err}",
                kernel = engine.title(),
                err = err
            )
        })?;
        Ok(Self {
            child,
            send,
            reply,
            started: Instant::now(),
            dir: dir.into(),
        })
    }

    fn json_worker(
        dir: &Path,
        engine: Engine,
        jobs: Receiver<String>,
        tx: SyncSender<Value>,
    ) -> std::io::Result<Child> {
        let mut cmd = if engine == Engine::Python {
            let mut cmd = Command::new(if cfg!(windows) { "python" } else { "python3" });
            cmd.args(["-u", "-c", include_str!("python.py")]);
            cmd
        } else {
            let mut cmd = Command::new("node");
            cmd.args(["--input-type=commonjs", "-e", include_str!("node.js")]);
            cmd
        };
        let mut child = cmd
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut input = child.stdin.take().unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for source in jobs {
                if serde_json::to_writer(&mut input, &source).is_err()
                    || input.write_all(b"\n").is_err()
                {
                    break;
                }
                let mut data = Vec::new();
                if reader
                    .by_ref()
                    .take(4 << 20)
                    .read_until(b'\n', &mut data)
                    .is_err()
                    || data.last() != Some(&b'\n')
                {
                    break;
                }
                let Ok(result) = serde_json::from_slice::<Value>(&data) else {
                    break;
                };
                if !result["outputs"].is_array()
                    || !result["execution_count"].is_u64()
                    || tx.send(result).is_err()
                {
                    break;
                }
            }
        });
        Ok(child)
    }

    pub(super) fn run(&mut self, source: String, dir: &Path) -> Result<(), String> {
        self.started = Instant::now();
        if self.dir != dir
            || self.child.try_wait().ok() != Some(None)
            || self.send.try_send(source).is_err()
        {
            return Err(t!("Kernel stopped. Run again to restart."));
        }
        Ok(())
    }

    pub(super) fn poll(&self) -> Result<Option<Value>, String> {
        match self.reply.try_recv() {
            Ok(result) => Ok(Some(result)),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(t!("Kernel stopped. Run again to restart."))
            }
            Err(_) if self.started.elapsed() > Duration::from_secs(120) => {
                Err(t!("Cell timed out. Kernel stopped."))
            }
            Err(_) => Ok(None),
        }
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

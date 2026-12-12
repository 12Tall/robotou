//! Run the regression in a child process: a stack overflow aborts rather than unwinds.
use std::io::Read as _;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use robotou_sql::{Cell, Database, Event, OpenMode, Worker};

struct TestDir(std::path::PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "robotou-sql-script-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn child_output_before(mut child: std::process::Child, deadline: Instant) -> Option<Output> {
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let (stdout_tx, stdout_rx) = mpsc::sync_channel(1);
    let (stderr_tx, stderr_rx) = mpsc::sync_channel(1);
    let stdout_reader = std::thread::Builder::new()
        .name("robotou-sql-test-stdout".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let read = stdout.read_to_end(&mut bytes).map(|_| bytes);
            let _ = stdout_tx.send(read);
        });
    if stdout_reader.is_err() {
        let _ = child.kill();
        while Instant::now() < deadline && child.try_wait().ok().flatten().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        return None;
    }
    let stderr_reader = std::thread::Builder::new()
        .name("robotou-sql-test-stderr".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let read = stderr.read_to_end(&mut bytes).map(|_| bytes);
            let _ = stderr_tx.send(read);
        });
    if stderr_reader.is_err() {
        let _ = child.kill();
        while Instant::now() < deadline && child.try_wait().ok().flatten().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        return None;
    }

    let execution_deadline = deadline
        .checked_sub(Duration::from_secs(1))
        .unwrap_or(deadline);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < execution_deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => return None,
                        Ok(None) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Ok(None) | Err(_) => return None,
                    }
                }
            }
            Err(_) => return None,
        }
    };
    let stdout = stdout_rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
        .ok()?;
    let stderr = stderr_rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()?
        .ok()?;
    Some(Output {
        status,
        stdout,
        stderr,
    })
}

fn next(worker: &mut Worker) -> Event {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match worker.poll() {
            // Read by the worker on its own; tests of the schema look for it themselves.
            Some(Event::Schema(_)) => continue,
            Some(event) => return event,
            None => {}
        }
        assert!(Instant::now() < deadline, "worker timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn large_scripts_are_rejected_without_terminating_the_process() {
    const CHILD: &str = "ROBOTOU_SQL_REGRESSION_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "large_scripts_are_rejected_without_terminating_the_process",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child_output_before(child, Instant::now() + Duration::from_secs(30))
            .expect("regression child was not reaped with its output before the deadline");
        assert!(
            output.status.success(),
            "child exited {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let dir = TestDir::new();
    let path = dir.0.join("script.sqlite");
    Database::create(&path).unwrap();
    let mut worker = Worker::open(path.clone(), OpenMode::ReadWrite).unwrap();
    assert!(matches!(next(&mut worker), Event::Opened(Ok(()))));
    worker.execute("CREATE TABLE guard(x)".into()).unwrap();
    assert!(matches!(next(&mut worker), Event::Finished(Ok(_))));
    for count in [2_000, 20_000] {
        let script = format!(
            "INSERT INTO guard VALUES (1); {}",
            "SELECT 1; ".repeat(count)
        );
        worker.execute(script).unwrap();
        assert!(matches!(next(&mut worker), Event::Finished(Err(_))));
        worker.execute("SELECT count(*) FROM guard".into()).unwrap();
        let Event::Finished(Ok(result)) = next(&mut worker) else {
            panic!("connection unusable after rejection");
        };
        assert_eq!(result.rows, vec![vec![Cell::Integer(0)]]);
    }
    // Empty statements and comments are still accepted around one actual statement.
    worker
        .execute(format!(
            "{}SELECT ';'; -- trailing comment",
            "; /* empty */ ".repeat(20_000)
        ))
        .unwrap();
    assert!(matches!(next(&mut worker), Event::Finished(Ok(_))));
    worker.close().join().unwrap();
}

//! Run the regression in a child process: a stack overflow aborts rather than unwinds.
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use robotou_sql::{Cell, Database, Event, OpenMode, Worker};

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
        let mut child = Command::new(std::env::current_exe().unwrap())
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
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                let output = child.wait_with_output().unwrap();
                panic!(
                    "regression child timed out: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "child exited {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let path = std::env::temp_dir().join(format!(
        "robotou-sql-script-{}-{}.sqlite",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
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
    std::fs::remove_file(path).unwrap();
}

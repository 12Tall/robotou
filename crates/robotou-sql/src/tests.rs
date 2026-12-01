use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use crate::*;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "robotou-sql-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> PathBuf {
        self.0.join("test.sqlite")
    }
    fn db(&self, mode: OpenMode) -> Database {
        Database::open(&self.path(), mode).unwrap()
    }
    fn create(&self) {
        Database::create(&self.path()).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn run(db: &Database, sql: &str) -> anyhow::Result<QueryResult> {
    db.execute(sql, Arc::new(AtomicBool::new(false)))
}
fn event(worker: &mut Worker) -> Event {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(event) = worker.poll() {
            return event;
        }
        assert!(Instant::now() < deadline, "worker timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn opening_never_creates_and_creation_never_overwrites() {
    let f = Fixture::new();
    for mode in [OpenMode::ReadOnly, OpenMode::ReadWrite] {
        assert!(Database::open(&f.path(), mode).is_err());
        assert!(!f.path().exists());
    }
    f.create();
    let original = std::fs::read(f.path()).unwrap();
    assert!(!original.is_empty());
    assert!(Database::create(&f.path()).is_err());
    assert_eq!(std::fs::read(f.path()).unwrap(), original);
}

#[test]
fn invalid_files_fail_during_open() {
    let f = Fixture::new();
    std::fs::write(f.path(), b"not a sqlite database").unwrap();
    assert!(Database::open(&f.path(), OpenMode::ReadOnly).is_err());
}

#[test]
fn readonly_is_enforced_and_cannot_be_disabled_or_bypassed_by_attach() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::default());
    for sql in [
        "CREATE TABLE t(x)",
        "CREATE TEMP TABLE t(x)",
        "PRAGMA query_only = OFF",
        "ATTACH ':memory:' AS other",
    ] {
        assert!(run(&db, sql).is_err(), "{sql}");
    }
    assert_eq!(
        run(&db, "SELECT 42").unwrap().rows[0],
        vec![Cell::Integer(42)]
    );
}

#[test]
fn writable_execution_and_schema_inspection() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadWrite);
    run(&db, "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    assert_eq!(
        run(&db, "INSERT INTO t(name) VALUES ('test')")
            .unwrap()
            .affected_rows,
        1
    );
    assert_eq!(
        run(&db, "SELECT name FROM sqlite_schema WHERE type='table'")
            .unwrap()
            .rows
            .len(),
        1
    );
    assert_eq!(run(&db, "PRAGMA table_info(t)").unwrap().rows.len(), 2);
    assert_eq!(run(&db, "SELECT * FROM t").unwrap().affected_rows, 0);
}

#[test]
fn parser_rejects_multiple_statements_before_any_write() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadWrite);
    run(&db, "CREATE TABLE t(x)").unwrap();
    assert!(run(&db, "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)").is_err());
    assert_eq!(
        run(&db, "SELECT count(*) FROM t").unwrap().rows[0],
        vec![Cell::Integer(0)]
    );
    run(&db, "SELECT ';'; -- harmless trailing comment\n").unwrap();
    run(
        &db,
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET x=x+1; UPDATE t SET x=x+1; END",
    )
    .unwrap();
    for sql in [
        "bad sql",
        "SELECT ?",
        "",
        "-- comment only",
        "; /* empty */",
        "SELECT 1\0; SELECT 2",
    ] {
        assert!(run(&db, sql).is_err(), "{sql:?}");
    }
    run(&db, "SELECT 1").unwrap();
}

#[test]
fn typed_values_and_bounded_cell_display() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadOnly);
    let r = run(
        &db,
        "SELECT NULL, '', 12, 1.5, '你好', zeroblob(100000), printf('%.*c', 10000, 'x')",
    )
    .unwrap();
    assert_eq!(r.rows[0][0], Cell::Null);
    assert_eq!(
        r.rows[0][1],
        Cell::Text {
            text: String::new(),
            truncated: false
        }
    );
    assert_eq!(r.rows[0][2], Cell::Integer(12));
    assert_eq!(r.rows[0][3], Cell::Real(1.5));
    assert_eq!(
        r.rows[0][4],
        Cell::Text {
            text: "你好".into(),
            truncated: false
        }
    );
    assert_eq!(r.rows[0][5], Cell::Blob { bytes: 100000 });
    assert_eq!(
        r.rows[0][6],
        Cell::Text {
            text: "x".repeat(MAX_CELL_BYTES),
            truncated: true
        }
    );
}

#[test]
fn row_and_total_byte_caps_are_reported() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadOnly);
    let r = run(&db, "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1001) SELECT x FROM n").unwrap();
    assert_eq!(r.rows.len(), MAX_ROWS);
    assert!(r.truncated);
    let r = run(&db, "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000) SELECT x FROM n").unwrap();
    assert_eq!(r.rows.len(), MAX_ROWS);
    assert!(!r.truncated);
    let r = run(&db, "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000) SELECT printf('%.*c',4096,'x'), printf('%.*c',4096,'y') FROM n").unwrap();
    assert!(r.rows.len() < MAX_ROWS);
    assert!(r.truncated);
}

#[test]
fn returning_is_drained_and_changes_are_not_lost_at_cap() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadWrite);
    run(&db, "CREATE TABLE t(x)").unwrap();
    let r = run(&db, "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1200) INSERT INTO t SELECT x FROM n RETURNING x").unwrap();
    assert_eq!(r.rows.len(), MAX_ROWS);
    assert!(r.truncated);
    assert_eq!(r.affected_rows, 1200);
    assert_eq!(
        run(&db, "SELECT count(*) FROM t").unwrap().rows[0],
        vec![Cell::Integer(1200)]
    );
}

#[test]
fn cancelled_request_does_not_poison_next_query() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadOnly);
    assert!(db
        .execute("SELECT 1", Arc::new(AtomicBool::new(true)))
        .is_err());
    run(&db, "SELECT 1").unwrap();
}

#[test]
fn worker_open_error_is_an_event() {
    let f = Fixture::new();
    let mut worker = Worker::open(f.path(), OpenMode::ReadOnly).unwrap();
    assert!(matches!(event(&mut worker), Event::Opened(Err(_))));
    assert!(worker.execute("SELECT 1".into()).is_err());
}

#[test]
fn worker_cancels_long_query_and_can_run_again() {
    let f = Fixture::new();
    f.create();
    let mut worker = Worker::open(f.path(), OpenMode::ReadOnly).unwrap();
    assert!(matches!(event(&mut worker), Event::Opened(Ok(()))));
    worker.execute("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000000000) SELECT sum(x) FROM n".into()).unwrap();
    assert!(worker.is_busy());
    assert!(worker.execute("SELECT 2".into()).is_err());
    worker.cancel();
    assert!(matches!(event(&mut worker), Event::Finished(Err(_))));
    assert!(!worker.is_busy());
    worker.execute("SELECT 1".into()).unwrap();
    assert!(matches!(event(&mut worker), Event::Finished(Ok(_))));
    // Tests wait for file handles to close before deleting the Windows fixture directory.
    worker.close().join().unwrap();
}

#[test]
fn closing_a_busy_worker_cancels_and_releases_its_connection() {
    let f = Fixture::new();
    f.create();
    let mut worker = Worker::open(f.path(), OpenMode::ReadOnly).unwrap();
    assert!(matches!(event(&mut worker), Event::Opened(Ok(()))));
    worker.execute("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000000000) SELECT sum(x) FROM n".into()).unwrap();
    let handle = worker.close();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !handle.is_finished() {
        assert!(
            Instant::now() < deadline,
            "closing did not cancel the query"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    handle.join().unwrap();
}

#[test]
fn progress_handler_interrupts_execution() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadOnly);
    let token = Arc::new(AtomicBool::new(false));
    let cancel = token.clone();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        cancel.store(true, Ordering::Relaxed);
    });
    assert!(db.execute("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000000000) SELECT sum(x) FROM n", token).is_err());
    thread.join().unwrap();
    run(&db, "SELECT 1").unwrap();
}

#[test]
fn unicode_truncation_does_not_split_a_character() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadOnly);
    let r = run(&db, &format!("SELECT '{}'", "你".repeat(2000))).unwrap();
    assert_eq!(
        r.rows[0][0],
        Cell::Text {
            text: "你".repeat(MAX_CELL_BYTES / 3),
            truncated: true
        }
    );
}

#[test]
fn busy_error_is_bounded_and_connection_remains_usable() {
    let f = Fixture::new();
    f.create();
    let a = f.db(OpenMode::ReadWrite);
    let b = f.db(OpenMode::ReadWrite);
    run(&a, "CREATE TABLE t(x)").unwrap();
    run(&a, "BEGIN EXCLUSIVE").unwrap();
    assert!(run(&b, "INSERT INTO t VALUES (1)").is_err());
    run(&a, "ROLLBACK").unwrap();
    run(&b, "INSERT INTO t VALUES (1)").unwrap();
}

fn read_only(db: &Database, sql: &str, rows: usize) -> anyhow::Result<QueryResult> {
    db.execute_read_only(sql, rows, Arc::new(AtomicBool::new(false)))
}

#[test]
fn read_only_execution_refuses_anything_that_could_change_the_database() {
    let fixture = Fixture::new();
    fixture.create();
    // Even on a writable connection.
    let db = fixture.db(OpenMode::ReadWrite);
    run(&db, "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT)").unwrap();
    run(&db, "INSERT INTO t(name) VALUES ('a'), ('b|c'), (NULL)").unwrap();
    for sql in [
        "INSERT INTO t(name) VALUES ('x')",
        "UPDATE t SET name = 'x'",
        "DELETE FROM t",
        "DROP TABLE t",
        "CREATE TABLE u(x)",
        "PRAGMA foreign_keys = ON",
        "PRAGMA writable_schema",
        "BEGIN",
        "-- comment first\n  /* and another */ begin immediate",
        "COMMIT",
        "SAVEPOINT s",
    ] {
        let err = read_only(&db, sql, 50).unwrap_err().to_string();
        assert_eq!(err, REFUSED_WRITE, "{sql}");
    }
    // The connection's authorizer refuses this one even earlier.
    assert!(read_only(&db, "/* x */ PRAGMA query_only = 0", 50).is_err());
    assert_eq!(
        run(&db, "SELECT count(*) FROM t").unwrap().rows[0][0],
        Cell::Integer(3)
    );
    // Reads, including introspection pragmas, run; rows are capped.
    let result = read_only(&db, "SELECT id, name FROM t ORDER BY id", 2).unwrap();
    assert_eq!(result.rows.len(), 2);
    assert!(result.truncated);
    assert!(read_only(&db, "PRAGMA table_info(t)", 50).is_ok());
    assert!(read_only(&db, "pragma main.index_list('t')", 50).is_ok());
    assert!(read_only(&db, "WITH x AS (SELECT 1) SELECT * FROM x", 50).is_ok());
    // One statement only, as for the user.
    assert!(read_only(&db, "SELECT 1; SELECT 2", 50).is_err());
}

#[test]
fn a_result_becomes_a_markdown_table() {
    let fixture = Fixture::new();
    fixture.create();
    let db = fixture.db(OpenMode::ReadWrite);
    run(&db, "CREATE TABLE t(id INTEGER, name TEXT, data BLOB)").unwrap();
    run(
        &db,
        "INSERT INTO t VALUES (1, 'a|b', x'0102'), (2, NULL, NULL), (3, 'two\nlines', NULL)",
    )
    .unwrap();
    let result = run(&db, "SELECT * FROM t ORDER BY id").unwrap();
    assert_eq!(
        export::markdown(&result, 2),
        "| id | name | data |\n| --- | --- | --- |\n| 1 | a\\|b | <blob 2 bytes> |\n\
         | 2 | NULL | NULL |\n\n2 rows shown; 1 more not shown\n"
    );
    assert!(export::markdown(&result, 10).ends_with("| 3 | two lines | NULL |\n\n3 rows\n"));
    let changed = run(&db, "UPDATE t SET id = id + 1").unwrap();
    assert_eq!(export::markdown(&changed, 10), "3 rows changed");
}

#[test]
fn the_worker_runs_read_only_requests() {
    let fixture = Fixture::new();
    fixture.create();
    let mut worker = Worker::open(fixture.path(), OpenMode::ReadWrite).unwrap();
    assert!(matches!(event(&mut worker), Event::Opened(Ok(()))));
    worker
        .execute_read_only("CREATE TABLE t(x)".into(), 10)
        .unwrap();
    match event(&mut worker) {
        Event::Finished(Err(err)) => assert_eq!(err, REFUSED_WRITE),
        other => panic!("{other:?}"),
    }
    worker
        .execute_read_only("SELECT 1 AS one".into(), 10)
        .unwrap();
    match event(&mut worker) {
        Event::Finished(Ok(result)) => assert_eq!(result.columns, ["one"]),
        other => panic!("{other:?}"),
    }
}

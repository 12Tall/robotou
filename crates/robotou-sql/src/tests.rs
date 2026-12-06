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

#[test]
fn export_formats_write_exact_cells_exactly() {
    use export::{export, Format};
    let fixture = Fixture::new();
    fixture.create();
    let db = fixture.db(OpenMode::ReadWrite);
    run(&db, "CREATE TABLE t(id INTEGER, name TEXT, x REAL)").unwrap();
    run(
        &db,
        "INSERT INTO t VALUES (1, 'a, \"b\"', NULL), (2, 'line\nbreak', 1.0), (3, 'it''s', -2.5)",
    )
    .unwrap();
    let result = run(&db, "SELECT * FROM t ORDER BY id").unwrap();

    let csv = export(&result, Format::Csv, "t").unwrap();
    assert_eq!(
        csv.text,
        "id,name,x\r\n1,\"a, \"\"b\"\"\",\r\n2,\"line\nbreak\",1.0\r\n3,it's,-2.5\r\n"
    );
    assert_eq!((csv.rows, csv.inexact_cells, csv.more_rows), (3, 0, false));
    assert_eq!(csv.summary(Format::Csv), "3 rows as CSV");

    let json: serde_json::Value =
        serde_json::from_str(&export(&result, Format::Json, "t").unwrap().text).unwrap();
    assert_eq!(json[0]["name"], "a, \"b\"");
    assert!(json[0]["x"].is_null());
    assert_eq!(json[1]["x"], 1.0);
    assert_eq!(json[2]["id"], 3);

    let md = export(&result, Format::Markdown, "t").unwrap().text;
    assert_eq!(
        md,
        "| id | name | x |\n| --- | --- | --- |\n| 1 | a, \"b\" | NULL |\n\
         | 2 | line break | 1 |\n| 3 | it's | -2.5 |\n"
    );

    // INSERTs read back to the same rows, types included.
    let inserts = export(&result, Format::Inserts, "copy \"of\" t")
        .unwrap()
        .text;
    assert!(inserts.starts_with(
        "INSERT INTO \"copy \"\"of\"\" t\" (\"id\", \"name\", \"x\") VALUES (1, 'a, \"b\"', NULL);\n"
    ));
    run(&db, "CREATE TABLE \"copy \"\"of\"\" t\"(id, name, x)").unwrap();
    for statement in inserts.split_inclusive(";\n") {
        run(&db, statement).unwrap();
    }
    let copied = run(
        &db,
        "SELECT id, name, x, typeof(x) FROM \"copy \"\"of\"\" t\" ORDER BY id",
    )
    .unwrap();
    for (a, b) in result.rows.iter().zip(&copied.rows) {
        assert_eq!(a[..], b[..3]);
    }
    assert_eq!(
        copied.rows[1][3],
        Cell::Text {
            text: "real".into(),
            truncated: false
        }
    );
}

#[test]
fn exports_count_inexact_cells_and_inserts_refuse_them() {
    use export::{export, Format};
    let fixture = Fixture::new();
    fixture.create();
    let db = fixture.db(OpenMode::ReadWrite);
    let result = run(
        &db,
        &format!(
            "SELECT x'0102' AS b, '{}' AS long, 'short' AS s",
            "y".repeat(MAX_CELL_BYTES + 10)
        ),
    )
    .unwrap();
    let csv = export(&result, Format::Csv, "t").unwrap();
    assert_eq!(csv.inexact_cells, 2);
    assert!(csv.text.contains("<blob 2 bytes>,"));
    assert!(csv.text.contains("y…,short"));
    assert!(csv
        .summary(Format::Csv)
        .ends_with("; 2 cut text or blob cells written as placeholders"));
    let err = export(&result, Format::Inserts, "t")
        .unwrap_err()
        .to_string();
    assert!(err.contains("2 cells hold cut text or blobs"), "{err}");

    let changed = run(&db, "CREATE TABLE t(a)").unwrap();
    assert!(export(&changed, Format::Csv, "t").is_err());

    // Rows past the cap are reported, not silently dropped.
    let many = run(
        &db,
        &format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT {}) SELECT i FROM n",
            MAX_ROWS + 5
        ),
    )
    .unwrap();
    let out = export(&many, Format::Json, "t").unwrap();
    assert!(out.more_rows);
    assert_eq!(out.rows, MAX_ROWS);
    assert!(out
        .summary(Format::Json)
        .contains("the query had more rows"));

    assert_eq!(Format::parse("MD"), Some(Format::Markdown));
    assert_eq!(Format::parse("sql"), Some(Format::Inserts));
    assert_eq!(Format::parse("xml"), None);
}

#[test]
fn structure_lists_columns_keys_links_triggers_checks_and_create() {
    use structure::{finish, query};
    let fixture = Fixture::new();
    fixture.create();
    let db = fixture.db(OpenMode::ReadWrite);
    for sql in [
        "CREATE TABLE owners(id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE)",
        "CREATE TABLE \"pet's\"(\n  owner INT REFERENCES owners ON DELETE CASCADE,\n  name TEXT DEFAULT 'rex' CHECK (length(name) > 0),\n  age INT,\n  next INT GENERATED ALWAYS AS (age + 1),\n  PRIMARY KEY (owner, name),\n  CHECK (age >= 0)\n)",
        "CREATE INDEX pets_age ON \"pet's\"(age, lower(name))",
        "CREATE TABLE visits(owner INT, pet TEXT, FOREIGN KEY (owner, pet) REFERENCES \"pet's\"(owner, name))",
        "CREATE TRIGGER pets_t AFTER INSERT ON \"pet's\" BEGIN SELECT 1; END",
        "CREATE VIEW v AS SELECT name FROM \"pet's\"",
    ] {
        run(&db, sql).unwrap();
    }
    let rows = |table: &str| -> Vec<String> {
        let result = finish(table, run(&db, &query(table)).unwrap()).unwrap();
        assert_eq!(result.columns, ["section", "name", "definition"]);
        result
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|c| match c {
                        Cell::Text { text, .. } => text.clone(),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .collect()
    };
    assert_eq!(
        rows("pet's"),
        [
            "column | owner | INT PRIMARY KEY (1)",
            "column | name | TEXT DEFAULT 'rex' PRIMARY KEY (2)",
            "column | age | INT",
            "column | next | INT GENERATED",
            "index | pets_age | (age, (expression))",
            "index | sqlite_autoindex_pet's_1 | UNIQUE (owner, name) primary key",
            "references | owners | (owner) -> (primary key) ON UPDATE NO ACTION ON DELETE CASCADE",
            "referenced by | visits | (owner, pet) -> (owner, name) ON UPDATE NO ACTION ON DELETE NO ACTION",
            "trigger | pets_t | CREATE TRIGGER pets_t AFTER INSERT ON \"pet's\" BEGIN SELECT 1; END",
            "check | pet's | CHECK (length(name) > 0)",
            "check | pet's | CHECK (age >= 0)",
            "create | pet's | CREATE TABLE \"pet's\"(",
            "create | pet's |   owner INT REFERENCES owners ON DELETE CASCADE,",
            "create | pet's |   name TEXT DEFAULT 'rex' CHECK (length(name) > 0),",
            "create | pet's |   age INT,",
            "create | pet's |   next INT GENERATED ALWAYS AS (age + 1),",
            "create | pet's |   PRIMARY KEY (owner, name),",
            "create | pet's |   CHECK (age >= 0)",
            "create | pet's | )",
        ]
    );
    let owners = rows("OWNERS");
    assert!(
        owners.contains(&"column | id | INTEGER PRIMARY KEY".to_string()),
        "{owners:?}"
    );
    assert!(owners.contains(
        &"index | sqlite_autoindex_owners_1 | UNIQUE (email) unique constraint".to_string()
    ));
    assert!(owners.contains(
        &"referenced by | pet's | (owner) -> (primary key) ON UPDATE NO ACTION ON DELETE CASCADE"
            .to_string()
    ));
    assert_eq!(
        rows("v"),
        [
            "column | name | TEXT",
            "create | v | CREATE VIEW v AS SELECT name FROM \"pet's\""
        ]
    );
    let missing = finish("nope", run(&db, &query("nope")).unwrap()).unwrap_err();
    assert_eq!(missing.to_string(), "no table or view named nope");
    // Read-only: it runs where the agent's queries run.
    assert!(read_only(&db, &query("pet's"), 1000).is_ok());
}

#[test]
fn transactions_are_seen_after_each_statement() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadWrite);
    run(&db, "CREATE TABLE t(x INTEGER)").unwrap();
    assert!(!db.in_transaction());

    run(&db, "BEGIN").unwrap();
    assert!(db.in_transaction());
    assert_eq!(
        run(&db, "INSERT INTO t VALUES (1), (2)")
            .unwrap()
            .affected_rows,
        2
    );
    run(&db, "ROLLBACK").unwrap();
    assert!(!db.in_transaction());
    assert!(run(&db, "SELECT x FROM t").unwrap().rows.is_empty());

    run(&db, "SAVEPOINT s").unwrap();
    assert!(
        db.in_transaction(),
        "an outer savepoint opens a transaction"
    );
    run(&db, "INSERT INTO t VALUES (5)").unwrap();
    run(&db, "RELEASE s").unwrap();
    assert!(!db.in_transaction());
    assert_eq!(run(&db, "SELECT x FROM t").unwrap().rows.len(), 1);

    // A failing statement leaves the transaction open; an interrupted one ends it.
    run(&db, "BEGIN").unwrap();
    run(&db, "INSERT INTO t VALUES (6)").unwrap();
    assert!(run(&db, "INSERT INTO missing VALUES (1)").is_err());
    assert!(db.in_transaction());
    let interrupted = db.execute(
        "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<100000000) \
         INSERT INTO t SELECT x FROM n",
        {
            let token = Arc::new(AtomicBool::new(false));
            let flag = token.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                flag.store(true, Ordering::Relaxed);
            });
            token
        },
    );
    assert!(interrupted.is_err());
    assert!(
        !db.in_transaction(),
        "SQLite rolls back an interrupted transaction"
    );
    assert_eq!(run(&db, "SELECT x FROM t").unwrap().rows.len(), 1);
}

#[test]
fn the_worker_reports_the_transaction_and_closing_rolls_it_back() {
    let f = Fixture::new();
    f.create();
    run(&f.db(OpenMode::ReadWrite), "CREATE TABLE t(x INTEGER)").unwrap();
    let mut worker = Worker::open(f.path(), OpenMode::ReadWrite).unwrap();
    assert!(matches!(event(&mut worker), Event::Opened(Ok(()))));
    assert!(!worker.in_transaction());
    for (sql, open) in [
        ("BEGIN", true),
        ("INSERT INTO t VALUES (1)", true),
        ("COMMIT", false),
        ("BEGIN", true),
        ("INSERT INTO t VALUES (2)", true),
    ] {
        worker.execute(sql.into()).unwrap();
        assert!(
            matches!(event(&mut worker), Event::Finished(Ok(_))),
            "{sql}"
        );
        assert_eq!(worker.in_transaction(), open, "after {sql}");
    }
    worker.close().join().unwrap();
    let rows = run(&f.db(OpenMode::ReadOnly), "SELECT x FROM t")
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![vec![Cell::Integer(1)]],
        "the open transaction was rolled back"
    );
}

#[test]
fn the_key_query_finds_primary_keys_rowids_and_refuses_views() {
    use crate::edits::{key_from, key_query, Key};
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadWrite);
    for sql in [
        "CREATE TABLE plain(a, b)",
        "CREATE TABLE ip(id INTEGER PRIMARY KEY, x)",
        "CREATE TABLE compound(x, b, a, PRIMARY KEY (a, b)) WITHOUT ROWID",
        "CREATE TABLE shadow(rowid, x)",
        "CREATE TABLE hidden(rowid, _rowid_, oid)",
        "CREATE VIEW v AS SELECT 1",
    ] {
        run(&db, sql).unwrap();
    }
    let key = |table: &str| {
        let result = db
            .execute_read_only(
                &key_query(table),
                MAX_ROWS,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
        key_from(&result).map_err(|e| e.to_string())
    };
    assert_eq!(key("plain"), Ok(Key::Rowid("rowid".into())));
    assert_eq!(
        key("PLAIN"),
        Ok(Key::Rowid("rowid".into())),
        "names ignore case"
    );
    assert_eq!(key("ip"), Ok(Key::Columns(vec!["id".into()])));
    assert_eq!(
        key("compound"),
        Ok(Key::Columns(vec!["a".into(), "b".into()]))
    );
    assert_eq!(key("shadow"), Ok(Key::Rowid("_rowid_".into())));
    assert!(key("hidden").unwrap_err().contains("hide its rowid"));
    assert!(key("v").unwrap_err().contains("this is a view"));
    assert!(key("missing").unwrap_err().contains("no such table"));
    assert!(key("x' OR 1 --").unwrap_err().contains("no such table"));
}

#[test]
fn saved_edits_change_exactly_the_rows_they_name() {
    use crate::dataview::DataView;
    use crate::edits::{key_from, key_query, Edits, Value};
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadWrite);
    run(&db, "CREATE TABLE t(name TEXT, n INTEGER, r REAL)").unwrap();
    run(
        &db,
        "INSERT INTO t VALUES ('a', 1, 0.1), ('b', 2, 0.2), ('c', NULL, NULL)",
    )
    .unwrap();
    let key = key_from(&run(&db, &key_query("t")).unwrap()).unwrap();
    let mut view = DataView::new("t");
    view.rowid = Some("rowid".into());
    let page = run(&db, &view.query()).unwrap();
    assert_eq!(page.columns, ["rowid", "name", "n", "r"]);
    let mut edits = Edits::new("t", key);
    let keys: Vec<_> = page
        .rows
        .iter()
        .map(|row| edits.row_key(&page.columns, row).unwrap())
        .collect();
    edits.set(
        keys[0].clone(),
        "n",
        Value::Text("10".into()),
        &page.rows[0][2],
    );
    edits.set(
        keys[0].clone(),
        "name",
        Value::Text("it's".into()),
        &page.rows[0][1],
    );
    edits.set(
        keys[2].clone(),
        "r",
        Value::Text("2.5".into()),
        &page.rows[2][3],
    );
    edits.toggle_delete(keys[1].clone());
    for sql in edits.statements() {
        assert_eq!(run(&db, &sql).unwrap().affected_rows, 1, "{sql}");
    }
    let rows = run(&db, "SELECT name, n, typeof(n), r FROM t ORDER BY rowid")
        .unwrap()
        .rows;
    let text = |t: &str| Cell::Text {
        text: t.into(),
        truncated: false,
    };
    assert_eq!(
        rows,
        vec![
            vec![
                text("it's"),
                Cell::Integer(10),
                text("integer"),
                Cell::Real(0.1)
            ],
            vec![text("c"), Cell::Null, text("null"), Cell::Real(2.5)],
        ],
        "typed text takes the column's affinity"
    );
}

#[test]
fn the_schema_query_is_read_only_and_lists_tables_views_and_columns() {
    use crate::complete::{Schema, SCHEMA_QUERY};
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadWrite);
    for sql in [
        "CREATE TABLE p(k TEXT PRIMARY KEY)",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, \"odd name\" TEXT, pk TEXT REFERENCES p(k))",
        "CREATE VIEW v AS SELECT id FROM t",
        "CREATE INDEX j ON t(pk)",
    ] {
        run(&db, sql).unwrap();
    }
    let result = db
        .execute_read_only(SCHEMA_QUERY, MAX_ROWS, Arc::new(AtomicBool::new(false)))
        .unwrap();
    let schema = Schema::from_result(&result);
    let names: Vec<_> = schema
        .tables
        .iter()
        .map(|t| (t.name.as_str(), t.view, t.columns.len()))
        .collect();
    assert_eq!(names, [("p", false, 1), ("t", false, 3), ("v", true, 1)]);
    let t = &schema.tables[1];
    assert_eq!((t.columns[0].name.as_str(), t.columns[0].pk), ("id", 1));
    assert_eq!(t.columns[1].name, "odd name");
    assert_eq!(t.columns[1].decl, "TEXT");
    // The rowid key needs no index of its own; `pk` has one.
    assert!(!t.columns[0].indexed && !t.columns[1].indexed && t.columns[2].indexed);
    assert_eq!(t.columns[2].references.as_deref(), Some("p.k"));
    assert_eq!(t.columns[0].references, None);
}

#[test]
fn the_worker_reads_the_schema_after_opening_and_after_schema_changes() {
    let f = Fixture::new();
    f.create();
    let mut worker = Worker::open(f.path(), OpenMode::ReadWrite).unwrap();
    // Every event in order, Schema included: until a Finished, or the first two after opening.
    fn events(worker: &mut Worker, until_finished: bool) -> Vec<Event> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut out = Vec::new();
        loop {
            let Some(event) = worker.poll() else {
                assert!(Instant::now() < deadline, "worker timed out");
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            let finished = matches!(event, Event::Finished(_));
            out.push(event);
            if (until_finished && finished) || (!until_finished && out.len() == 2) {
                return out;
            }
        }
    }
    let opened = events(&mut worker, false);
    assert!(matches!(opened[0], Event::Opened(Ok(()))));
    assert!(matches!(&opened[1], Event::Schema(Ok(r)) if r.rows.is_empty()));

    worker
        .execute("CREATE TABLE t(a INTEGER, b TEXT)".into())
        .unwrap();
    let created = events(&mut worker, true);
    assert_eq!(created.len(), 2, "the schema comes before the result");
    let Event::Schema(Ok(schema)) = &created[0] else {
        panic!("{created:?}");
    };
    assert_eq!(schema.rows.len(), 2);

    worker
        .execute("INSERT INTO t VALUES (1, 'x')".into())
        .unwrap();
    assert_eq!(events(&mut worker, true).len(), 1, "no schema change");
    worker.execute_and_read_schema("SELECT 1".into()).unwrap();
    assert!(matches!(events(&mut worker, true)[0], Event::Schema(Ok(_))));
    worker.close().join().unwrap();
}

#[test]
fn the_worker_says_where_sqlite_found_an_error() {
    let f = Fixture::new();
    f.create();
    let mut worker = Worker::open(f.path(), OpenMode::ReadWrite).unwrap();
    assert!(matches!(event(&mut worker), Event::Opened(Ok(()))));
    for (sql, offset, message) in [
        (
            "SELECT nope FROM sqlite_schema",
            Some(7),
            "no such column: nope",
        ),
        // SQLite names no place for a missing table; errors::place finds the name.
        ("SELECT 1 FROM missing", None, "no such table: missing"),
        ("SELECT 1 FRM x", Some(13), "near \"x\": syntax error"),
        ("SELECT 1", None, ""),
    ] {
        worker.execute(sql.into()).unwrap();
        let Event::Finished(result) = event(&mut worker) else {
            panic!("{sql}");
        };
        assert_eq!(worker.error_offset(), offset, "{sql}");
        if let Err(err) = result {
            assert_eq!(err, message, "SQLite's own message");
        }
    }
    // A failure while running has no place.
    worker
        .execute("SELECT abs(-9223372036854775808)".into())
        .unwrap();
    assert!(matches!(event(&mut worker), Event::Finished(Err(_))));
    assert_eq!(worker.error_offset(), None);
    worker.close().join().unwrap();
}

#[test]
fn typed_values_become_parameters() {
    assert_eq!(Param::parse("NULL"), Param::Null);
    assert_eq!(Param::parse(" null "), Param::Null);
    assert_eq!(Param::parse("42"), Param::Integer(42));
    assert_eq!(Param::parse("-7"), Param::Integer(-7));
    assert_eq!(Param::parse("1.5"), Param::Real(1.5));
    assert_eq!(Param::parse("2e3"), Param::Real(2000.0));
    assert_eq!(Param::parse("'42'"), Param::Text("42".into()));
    assert_eq!(Param::parse("'it''s'"), Param::Text("it's".into()));
    assert_eq!(Param::parse("'null'"), Param::Text("null".into()));
    assert_eq!(
        Param::parse("Ada Lovelace"),
        Param::Text("Ada Lovelace".into())
    );
    assert_eq!(Param::parse("inf"), Param::Text("inf".into()));
    assert_eq!(Param::parse(""), Param::Text(String::new()));
}

#[test]
fn a_statement_with_parameters_asks_for_them_and_runs_with_them() {
    let f = Fixture::new();
    f.create();
    let db = f.db(OpenMode::ReadWrite);
    run(&db, "CREATE TABLE t(id INTEGER, name TEXT)").unwrap();
    let insert = "INSERT INTO t VALUES (?, :name)";
    let err = run(&db, insert).unwrap_err();
    assert_eq!(
        err.downcast_ref::<NeedsParameters>(),
        Some(&NeedsParameters(vec!["?1".into(), ":name".into()]))
    );
    assert_eq!(
        run(&db, "SELECT count(*) FROM t").unwrap().rows[0][0],
        Cell::Integer(0)
    );
    let token = || Arc::new(AtomicBool::new(false));
    let values = [Param::Integer(1), Param::Text("it's".into())];
    db.execute_with(insert, Some(&values), token()).unwrap();
    // A name used twice is one parameter.
    let select = "SELECT name FROM t WHERE id = :id OR id = :id + 0";
    let found = db
        .execute_with(select, Some(&[Param::Integer(1)]), token())
        .unwrap();
    assert_eq!(found.rows.len(), 1);
    assert!(db
        .execute_with(select, Some(&[]), token())
        .unwrap_err()
        .to_string()
        .contains("1 parameter(s), 0 value(s)"));
    // The agent's read-only path cannot be asked for values.
    let err = db
        .execute_read_only("SELECT ?", 10, token())
        .unwrap_err()
        .to_string();
    assert!(err.contains("not supported"), "{err}");
}

#[test]
fn the_worker_answers_a_statement_without_values_with_its_parameters() {
    let f = Fixture::new();
    f.create();
    let mut worker = Worker::open(f.path(), OpenMode::ReadWrite).unwrap();
    assert!(matches!(event(&mut worker), Event::Opened(Ok(()))));
    worker.execute("SELECT :a, ?".into()).unwrap();
    match event(&mut worker) {
        Event::Parameters(names) => assert_eq!(names, [":a", "?2"]),
        other => panic!("{other:?}"),
    }
    assert!(!worker.is_busy(), "free again");
    worker
        .execute_with("SELECT :a, ?".into(), vec![Param::Integer(1), Param::Null])
        .unwrap();
    match event(&mut worker) {
        Event::Finished(Ok(result)) => assert_eq!(result.rows.len(), 1),
        other => panic!("{other:?}"),
    }
}

//! The SQL log: every statement the pane sent to the database this session, whoever asked for
//! it, with when, how long, and what came back. Ported from draft PR #8's log strip. Kept in
//! memory only; history (`robotou_sql::history`) is what persists.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use robotou_core::t;
use robotou_sql::QueryResult;

/// Entries kept; the oldest are dropped.
pub const LOG_MAX: usize = 1000;
/// Lines the log shows when expanded.
pub const LOG_LINES: usize = 12;

/// Who a statement was run for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Typed and run by the user.
    User,
    /// The pane's own queries: `sql tables`, `sql columns`.
    Schema,
    /// Pages of the data view (`sql go`).
    View,
    /// The agent's `sql_query`.
    Agent,
    /// Saving the data view's edits (`sql save`).
    Edit,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::User => "you",
            Self::Schema => "schema",
            Self::View => "view",
            Self::Agent => "agent",
            Self::Edit => "edit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// UTC time of day the statement finished, `HH:MM:SSZ`.
    pub time: String,
    pub ms: u64,
    pub source: Source,
    /// `12 rows`, `3 changes`, or `error: …`.
    pub detail: String,
    /// The statement on one line.
    pub sql: String,
    pub error: bool,
}

impl Entry {
    pub fn new(
        source: Source,
        sql: &str,
        elapsed: Duration,
        result: &Result<QueryResult, String>,
    ) -> Self {
        let (detail, error) = match result {
            Ok(r) if r.columns.is_empty() => (t!("{n} changes", n = r.affected_rows), false),
            Ok(r) => (
                format!(
                    "{}{}",
                    t!("{n} rows", n = r.rows.len()),
                    if r.truncated { "+" } else { "" }
                ),
                false,
            ),
            Err(err) => (
                t!("error: {err}", err = err.lines().next().unwrap_or_default()),
                true,
            ),
        };
        Self {
            time: utc_time(SystemTime::now()),
            ms: elapsed.as_millis().try_into().unwrap_or(u64::MAX),
            source,
            detail,
            sql: sql.split_whitespace().collect::<Vec<_>>().join(" "),
            error,
        }
    }

    /// One line: `09:41:07Z     3 ms  you     12 rows   SELECT …`.
    pub fn line(&self) -> String {
        format!(
            "{} {:>6} ms  {:<6}  {:<10} {}",
            self.time,
            self.ms,
            robotou_core::i18n::tr(self.source.label()),
            self.detail,
            self.sql
        )
    }
}

/// `HH:MM:SSZ` of `time` in UTC.
fn utc_time(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() % 86_400);
    format!("{:02}:{:02}:{:02}Z", secs / 3600, secs / 60 % 60, secs % 60)
}

/// Adds `entry`, dropping the oldest past [`LOG_MAX`].
pub fn push(log: &mut VecDeque<Entry>, entry: Entry) {
    log.push_back(entry);
    while log.len() > LOG_MAX {
        log.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(columns: usize, rows: usize, truncated: bool, changes: u64) -> QueryResult {
        QueryResult {
            columns: (0..columns).map(|i| format!("c{i}")).collect(),
            rows: (0..rows).map(|_| Vec::new()).collect(),
            truncated,
            affected_rows: changes,
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn entries_say_what_came_back() {
        let ms = Duration::from_millis(7);
        let rows = Entry::new(
            Source::User,
            "SELECT *\n  FROM t",
            ms,
            &Ok(result(2, 12, false, 0)),
        );
        assert_eq!(
            (rows.detail.as_str(), rows.sql.as_str(), rows.ms),
            ("12 rows", "SELECT * FROM t", 7)
        );
        let cut = Entry::new(Source::Agent, "SELECT 1", ms, &Ok(result(1, 1000, true, 0)));
        assert_eq!(cut.detail, "1000 rows+");
        let changed = Entry::new(
            Source::User,
            "DELETE FROM t",
            ms,
            &Ok(result(0, 0, false, 3)),
        );
        assert_eq!(changed.detail, "3 changes");
        let failed = Entry::new(
            Source::Schema,
            "SELECT x",
            ms,
            &Err("no such column: x\nmore".into()),
        );
        assert!(failed.error);
        assert_eq!(failed.detail, "error: no such column: x");
        assert!(failed
            .line()
            .contains("  schema  error: no such column: x SELECT x"));
    }

    #[test]
    fn time_is_utc_time_of_day_and_the_log_is_capped() {
        let t = UNIX_EPOCH + Duration::from_secs(3 * 86_400 + 9 * 3600 + 41 * 60 + 7);
        assert_eq!(utc_time(t), "09:41:07Z");
        let mut log = VecDeque::new();
        for i in 0..LOG_MAX + 2 {
            push(
                &mut log,
                Entry::new(
                    Source::User,
                    &format!("SELECT {i}"),
                    Duration::ZERO,
                    &Ok(result(1, 1, false, 0)),
                ),
            );
        }
        assert_eq!(log.len(), LOG_MAX);
        assert_eq!(log[0].sql, "SELECT 2");
    }
}

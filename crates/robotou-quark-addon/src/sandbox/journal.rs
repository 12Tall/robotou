use rusqlite::{params, types::Type, Connection, Error, Result};
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Queued,
    InFlight,
    Unknown,
    Conflict,
    Done,
}

impl State {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::InFlight => "InFlight",
            Self::Unknown => "Unknown",
            Self::Conflict => "Conflict",
            Self::Done => "Done",
        }
    }

    fn from_sql_str(s: &str) -> Result<Self> {
        match s {
            "Queued" => Ok(Self::Queued),
            "InFlight" => Ok(Self::InFlight),
            "Unknown" => Ok(Self::Unknown),
            "Conflict" => Ok(Self::Conflict),
            "Done" => Ok(Self::Done),
            _ => Err(Error::FromSqlConversionFailure(
                0,
                Type::Text,
                "invalid state".into(),
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    Matches,
    #[cfg(test)]
    DefinitelyNotCommitted,
    Mismatch,
    Inconclusive,
}

pub struct Journal {
    conn: Connection,
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS intents (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL,
                digest TEXT NOT NULL,
                state TEXT NOT NULL
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_intents_active_path
                ON intents(path) WHERE state != 'Done';",
        )?;
        Ok(Self { conn })
    }

    pub fn enqueue(&self, path: &str, digest: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO intents (path, digest, state) VALUES (?1, ?2, ?3)",
            params![path, digest, State::Queued.as_str()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn begin(&self, id: i64) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE intents SET state = ?1 WHERE id = ?2 AND state = ?3",
            params![State::InFlight.as_str(), id, State::Queued.as_str()],
        )?;
        Ok(updated == 1)
    }

    pub fn uncertain(&self, id: i64) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE intents SET state = ?1 WHERE id = ?2 AND state = ?3",
            params![State::Unknown.as_str(), id, State::InFlight.as_str()],
        )?;
        Ok(updated == 1)
    }

    pub fn reconcile(&self, id: i64, e: Evidence) -> Result<bool> {
        let next = match e {
            Evidence::Matches => State::Done,
            #[cfg(test)]
            Evidence::DefinitelyNotCommitted => State::Queued,
            Evidence::Mismatch => State::Conflict,
            Evidence::Inconclusive => State::Unknown,
        };
        let updated = self.conn.execute(
            "UPDATE intents SET state = ?1 WHERE id = ?2 AND state IN (?3, ?4)",
            params![
                next.as_str(),
                id,
                State::Unknown.as_str(),
                State::InFlight.as_str()
            ],
        )?;
        Ok(updated == 1)
    }

    #[cfg(test)]
    pub fn state(&self, id: i64) -> Result<State> {
        self.conn.query_row(
            "SELECT state FROM intents WHERE id = ?1",
            params![id],
            |row| {
                let s: String = row.get(0)?;
                State::from_sql_str(&s)
            },
        )
    }

    pub fn pending(&self) -> Result<Vec<(i64, String, String, State)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, path, digest, state FROM intents WHERE state != ?1 ORDER BY id")?;
        let rows = stmt.query_map(params![State::Done.as_str()], |row| {
            let s: String = row.get(3)?;
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                State::from_sql_str(&s)?,
            ))
        })?;
        rows.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{Evidence, Journal, State};
    use std::error::Error;

    #[test]
    fn lifecycle_and_uniqueness() -> std::result::Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let j = Journal::open(&dir.path().join("journal.db"))?;
        let id = j.enqueue("synthetic/a.bin", "sha256:111")?;
        assert!(j.enqueue("synthetic/a.bin", "sha256:222").is_err());
        assert_eq!(j.state(id)?, State::Queued);
        assert!(!j.reconcile(id, Evidence::Matches)?);
        assert!(j.begin(id)?);
        assert!(!j.begin(id)?);
        assert!(j.uncertain(id)?);
        assert!(j.reconcile(id, Evidence::Inconclusive)?);
        assert_eq!(j.state(id)?, State::Unknown);
        assert!(j.reconcile(id, Evidence::DefinitelyNotCommitted)?);
        assert_eq!(j.state(id)?, State::Queued);
        assert!(j.begin(id)?);
        assert!(j.reconcile(id, Evidence::Matches)?);
        assert_eq!(j.state(id)?, State::Done);
        let id2 = j.enqueue("synthetic/a.bin", "sha256:333")?;
        assert!(j.begin(id2)?);
        assert!(j.reconcile(id2, Evidence::Mismatch)?);
        assert_eq!(j.state(id2)?, State::Conflict);
        Ok(())
    }

    #[test]
    fn reopen_preserves_in_flight_without_resend() -> std::result::Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("reopen.db");
        let id = {
            let j = Journal::open(&db)?;
            let id = j.enqueue("synthetic/b.bin", "sha256:aaa")?;
            assert!(j.begin(id)?);
            id
        };
        let j = Journal::open(&db)?;
        assert_eq!(j.state(id)?, State::InFlight);
        assert!(!j.begin(id)?);
        assert_eq!(j.pending()?.len(), 1);
        assert!(j.reconcile(id, Evidence::Matches)?);
        assert!(j.pending()?.is_empty());
        Ok(())
    }
}

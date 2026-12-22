//! Local contract simulator. No production endpoints, accounts or application keys.
//! The mock server and the write journal commit independently to model a lost reply.
mod auth;
mod journal;

use journal::{Evidence, Journal, State};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::path::Path;
use uuid::Uuid;

const SAMPLE: &[u8] = b"Robotou Quark Drive simulation. This file was generated locally.\n";

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    SignedOut,
    Offline,
    Authorization,
    Storage,
    Conflict,
    Limit,
}
impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    SignedOut,
    Authorized,
    PendingRevocation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Browser,
    Device,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Summary {
    pub queued: usize,
    pub uncertain: usize,
    pub conflicts: usize,
}

pub struct Sandbox {
    server: Connection,
    journal: Journal,
    access: Access,
    online: bool,
}

fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

impl Sandbox {
    pub fn open(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root).map_err(|_| Error::Storage)?;
        let server = Connection::open(root.join("samples.sqlite"))?;
        server.execute_batch(
            "CREATE TABLE IF NOT EXISTS samples (
             name TEXT PRIMARY KEY, body BLOB NOT NULL, digest TEXT NOT NULL
        )",
        )?;
        server.execute(
            "INSERT OR IGNORE INTO samples VALUES ('welcome.txt', ?1, ?2)",
            params![SAMPLE, digest(SAMPLE)],
        )?;
        Ok(Self {
            server,
            journal: Journal::open(&root.join("intents.sqlite"))?,
            access: Access::SignedOut,
            online: true,
        })
    }

    pub fn access(&self) -> Access {
        self.access
    }
    pub fn online(&self) -> bool {
        self.online
    }

    pub fn authorize(&mut self, flow: Flow, cancel: &std::sync::atomic::AtomicBool) -> Result<()> {
        if self.access != Access::SignedOut || !self.online {
            return Err(Error::Authorization);
        }
        let ok = match flow {
            Flow::Browser => auth::simulate_browser(),
            Flow::Device => auth::simulate_device(cancel),
        };
        if !ok || cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Error::Authorization);
        }
        self.access = Access::Authorized;
        Ok(())
    }

    // There is no token in this simulator. Dropping a sandbox ends its local grant.
    pub fn revoke(&mut self) {
        if self.access != Access::SignedOut {
            self.access = if self.online {
                Access::SignedOut
            } else {
                Access::PendingRevocation
            };
        }
    }

    pub fn set_online(&mut self, online: bool) -> Result<()> {
        self.online = online;
        if online {
            match self.access {
                Access::PendingRevocation => self.revoke(),
                Access::Authorized => self.sync()?,
                Access::SignedOut => (),
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        if self.access != Access::Authorized {
            return Err(Error::SignedOut);
        }
        if !self.online {
            return Err(Error::Offline);
        }
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<(String, String, i64)>> {
        self.check()?;
        let mut stmt = self
            .server
            .prepare("SELECT name,digest,length(body) FROM samples ORDER BY name DESC LIMIT 513")?;
        let entries = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if entries.len() > 512 {
            return Err(Error::Limit);
        }
        Ok(entries)
    }

    pub fn download(&self, name: &str, expected: &str) -> Result<Vec<u8>> {
        self.check()?;
        let data: Vec<u8> = self.server.query_row(
            "SELECT body FROM samples WHERE name=?1 AND length(body)<=?2",
            params![name, SAMPLE.len() as i64],
            |row| row.get(0),
        )?;
        if digest(&data) != expected || data != SAMPLE {
            return Err(Error::Conflict);
        }
        Ok(data)
    }

    pub fn summary(&self) -> Result<Summary> {
        let mut result = Summary::default();
        for (_, _, _, state) in self.journal.pending()? {
            match state {
                State::InFlight | State::Unknown => result.uncertain += 1,
                State::Conflict => result.conflicts += 1,
                State::Queued => result.queued += 1,
                State::Done => (),
            }
        }
        Ok(result)
    }

    /// Only generated fixtures are accepted. The queue never needs real local paths.
    pub fn upload_sample(&self, lose_reply: bool) -> Result<()> {
        if self.access != Access::Authorized {
            return Err(Error::SignedOut);
        }
        let count: i64 = self
            .server
            .query_row("SELECT count(*) FROM samples", [], |r| r.get(0))?;
        if count + self.journal.pending()?.len() as i64 >= 512 {
            return Err(Error::Limit);
        }
        let name = format!("demo-{}.txt", Uuid::new_v4().simple());
        let id = self.journal.enqueue(&name, &digest(SAMPLE))?;
        if self.online {
            self.send(id, &name, lose_reply)?;
        }
        Ok(())
    }

    fn send(&self, id: i64, name: &str, lose_reply: bool) -> Result<()> {
        self.check()?;
        if !self.journal.begin(id)? {
            return Ok(());
        }
        // Never upsert. A competing writer must not clobber a different file.
        let inserted = self.server.execute(
            "INSERT OR IGNORE INTO samples VALUES (?1,?2,?3)",
            params![name, SAMPLE, digest(SAMPLE)],
        );
        match inserted {
            Ok(1) if !lose_reply => {
                self.journal.reconcile(id, Evidence::Matches)?;
            }
            Ok(_) => {
                self.journal.uncertain(id)?;
            }
            Err(_) => {
                self.journal.uncertain(id)?;
                return Err(Error::Storage);
            }
        }
        Ok(())
    }

    pub fn sync(&self) -> Result<()> {
        self.check()?;
        for (id, name, hash, state) in self.journal.pending()? {
            if state == State::Conflict {
                continue;
            }
            let remote: Option<Vec<u8>> = self
                .server
                .query_row(
                    "SELECT body FROM samples WHERE name=?1 AND length(body)<=?2",
                    params![name, SAMPLE.len() as i64],
                    |r| r.get(0),
                )
                .optional()?;
            if state == State::Queued && remote.is_none() && hash == digest(SAMPLE) {
                self.send(id, &name, false)?;
                continue;
            }
            if state == State::Queued && !self.journal.begin(id)? {
                continue;
            }
            let evidence = match remote {
                Some(body) if digest(&body) == hash => Evidence::Matches,
                Some(_) => Evidence::Mismatch,
                // A missing listing isn't proof that a submission failed.
                None => Evidence::Inconclusive,
            };
            self.journal.reconcile(id, evidence)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

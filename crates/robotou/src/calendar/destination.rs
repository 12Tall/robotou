//! The outbox is also the source of truth for an event's destination.
//! Never put routing metadata in the editable event text or Graph payload.
use super::*;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Status {
    Local,
    Queued,
    Unconfirmed,
    Changed,
    Synced,
    Review,
}

impl Status {
    pub fn label(self) -> &'static str {
        tr(match self {
            Self::Local => "Local only",
            Self::Queued | Self::Changed => "Pending upload",
            Self::Unconfirmed => "Upload unconfirmed",
            Self::Synced => "Outlook ✓",
            Self::Review => "Review needed",
        })
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum Access {
    Setup,
    Manual,
    Locked,
    Download,
    TwoWay,
}

impl Access {
    pub fn label(self) -> &'static str {
        tr(match self {
            Self::Setup => "Set up Outlook",
            Self::Manual => "Outlook · manual",
            Self::Locked => "Outlook · locked",
            Self::Download => "Outlook · download only",
            Self::TwoWay => "Outlook · two-way",
        })
    }
}

pub(crate) struct Overview {
    bound: bool,
    pub direction: Access,
    pub pending: usize,
    pub review: usize,
    events: HashMap<i64, Status>,
}

fn bound(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='sync_scope')",
        [],
        |r| r.get(0),
    )?)
}

pub(crate) fn local_events(db: &Connection) -> Result<i64> {
    if !bound(db)? {
        return Ok(db.query_row("SELECT count(*) FROM events", [], |r| r.get(0))?);
    }
    Ok(db.query_row(
        "SELECT count(*) FROM events e WHERE NOT EXISTS(
            SELECT 1 FROM sync_link WHERE local_id=e.id)",
        [],
        |r| r.get(0),
    )?)
}

/// The calendar needs per-event state. The sync center only needs counters.
/// Classify once so an unconfirmed upload can never appear as queued in either view.
fn visit_statuses(db: &Connection, mut visit: impl FnMut(i64, Status) -> Result<()>) -> Result<()> {
    let mut query = db.prepare(
        "SELECT l.local_id, e.id IS NULL OR c.local_id IS NOT NULL OR u.remote_id IS NOT NULL,
                    l.sent IS NOT NULL, l.remote_id IS NULL, e.spec IS NOT l.base
             FROM sync_link l LEFT JOIN events e ON e.id=l.local_id
             LEFT JOIN sync_conflicts c ON c.local_id=l.local_id
             LEFT JOIN sync_unsupported u ON u.remote_id=l.remote_id
             WHERE e.id IS NOT NULL OR l.remote_id IS NOT NULL OR l.sent IS NOT NULL",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let status = if row.get(1)? {
            Status::Review
        } else if row.get(2)? {
            Status::Unconfirmed
        } else if row.get(3)? {
            Status::Queued
        } else if row.get(4)? {
            Status::Changed
        } else {
            Status::Synced
        };
        visit(row.get(0)?, status)?;
    }
    Ok(())
}

pub(crate) fn summary(
    db: &Connection,
    root: &Path,
    cancelled: impl Fn() -> bool,
) -> Result<(Access, [usize; 4])> {
    let mut counts = [0; 4];
    if !bound(db)? {
        return Ok((Access::Setup, counts));
    }
    visit_statuses(db, |_, status| {
        ensure!(!cancelled(), "calendar summary closed");
        counts[match status {
            Status::Queued | Status::Changed => 0,
            Status::Unconfirmed => 1,
            Status::Review => 2,
            Status::Synced => 3,
            Status::Local => return Ok(()),
        }] += 1;
        Ok(())
    })?;
    Ok((sync::calendar_direction(root), counts))
}

impl Overview {
    pub fn load(db: &Connection, root: &Path) -> Result<Self> {
        let mut info = Self {
            bound: bound(db)?,
            direction: Access::Setup,
            pending: 0,
            review: 0,
            events: HashMap::new(),
        };
        if !info.bound {
            return Ok(info);
        }
        info.direction = sync::calendar_direction(root);
        visit_statuses(db, |id, status| {
            match status {
                Status::Review | Status::Unconfirmed => info.review += 1,
                Status::Queued | Status::Changed => info.pending += 1,
                _ => (),
            }
            info.events.insert(id, status);
            Ok(())
        })?;
        Ok(info)
    }

    pub fn status(&self, Key(id, _): Key) -> Status {
        self.events.get(&id).copied().unwrap_or(Status::Local)
    }

    pub fn choice(&self, key: Option<Key>) -> Destination {
        let original = key.map(|key| self.status(key));
        Destination {
            outlook: self.bound && original != Some(Status::Local),
            selectable: self.bound
                && matches!(original, None | Some(Status::Queued | Status::Local)),
            focused: false,
            original,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Destination {
    pub outlook: bool,
    pub selectable: bool,
    pub focused: bool,
    original: Option<Status>,
}

impl Destination {
    pub fn label(self) -> &'static str {
        if self.outlook {
            "Outlook"
        } else {
            tr("Local only")
        }
    }

    // Called in the same transaction as the insert/update, before a sync worker
    // can observe the automatic sync_track trigger. A frozen POST may already
    // have reached Outlook, so it must never be detached.
    pub fn apply(self, tx: &rusqlite::Transaction<'_>, id: i64) -> Result<()> {
        if !bound(tx)? {
            ensure!(!self.outlook, "{}", tr("Set up Outlook"));
            return Ok(());
        }
        let linked: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_link WHERE local_id=?)",
            [id],
            |r| r.get(0),
        )?;
        if let Some(original) = self.original {
            ensure!(
                linked == (original != Status::Local),
                "{}",
                tr("Calendar changed. Reopen the event.")
            );
        }
        if self.outlook && !linked {
            tx.execute(
                "INSERT INTO sync_link(local_id,txid) VALUES(?,lower(hex(randomblob(16))))",
                [id],
            )?;
        } else if !self.outlook && linked {
            let removed = tx.execute(
                "DELETE FROM sync_link WHERE local_id=? AND remote_id IS NULL AND sent IS NULL
                 AND local_id NOT IN (SELECT local_id FROM sync_conflicts)",
                [id],
            )?;
            ensure!(
                removed == 1,
                "{}",
                tr("Calendar changed. Reopen the event.")
            );
        }
        Ok(())
    }
}

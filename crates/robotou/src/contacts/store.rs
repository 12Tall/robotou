//! Profile-local contacts. Relationships use stable IDs, never names or row indices.
use crate::personal::{self, Key};
use anyhow::{ensure, Context, Result};
use robotou_core::i18n::tr;
use rusqlite::{params, Connection};
use std::{
    io::{Cursor, Read},
    path::Path,
};

pub(super) const SCHEMA: &str = "PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS people(
 id INTEGER PRIMARY KEY AUTOINCREMENT, revision INTEGER NOT NULL DEFAULT 1,
 fields TEXT NOT NULL, extras TEXT NOT NULL, avatar BLOB);
CREATE TABLE IF NOT EXISTS sender_defaults(
 address TEXT COLLATE NOCASE PRIMARY KEY NOT NULL,
 person INTEGER UNIQUE NOT NULL REFERENCES people ON DELETE CASCADE);
CREATE TABLE IF NOT EXISTS links(
 owner INTEGER REFERENCES people ON DELETE CASCADE,
 peer INTEGER REFERENCES people ON DELETE CASCADE,
 relation TEXT NOT NULL, CHECK(owner<>peer), PRIMARY KEY(owner,peer,relation));";

pub(super) const COMPANY: usize = 3;
pub(super) const AVATAR: usize = 7;
pub(super) const LABELS: [&str; 8] = [
    "Name *",
    "Phone",
    "Email",
    "Company",
    "Job title",
    "Address",
    "Notes",
    "Avatar path",
];
#[derive(Clone, Default)]
pub(super) struct Person {
    pub key: Option<Key>,
    pub fields: [String; 8],
    pub extras: Vec<(String, String)>,
    pub links: Vec<(i64, String)>,
}
impl Person {
    pub fn id(&self) -> i64 {
        self.key.map_or(0, |k| k.0)
    }
    pub fn label(&self) -> String {
        format!(
            "{} · {} #{}",
            self.fields[0],
            self.fields[COMPANY],
            self.id()
        )
    }
    pub fn vcard(&self) -> String {
        let mut text = "BEGIN:VCARD\r\nVERSION:3.0\r\n".to_owned();
        for (tag, value) in ["FN", "TEL", "EMAIL", "ORG", "TITLE", "ADR:;;"]
            .into_iter()
            .zip(&self.fields)
        {
            if value.is_empty() {
                continue;
            }
            let value = value
                .replace('\\', "\\\\")
                .replace(';', "\\;")
                .replace(',', "\\,")
                .replace("\r\n", "\n")
                .replace(['\r', '\n'], "\\n");
            let line = match tag {
                "FN" => format!("FN:{value}\r\nN:{value};;;;"),
                "ADR:;;" => format!("{tag}{value};;;;"),
                _ => format!("{tag}:{value}"),
            };
            for row in line.split("\r\n") {
                let mut used = 0;
                for c in row.chars() {
                    if used + c.len_utf8() > 75 {
                        text.push_str("\r\n ");
                        used = 1;
                    }
                    text.push(c);
                    used += c.len_utf8();
                }
                text.push_str("\r\n");
            }
        }
        text.push_str("END:VCARD\r\n");
        text
    }
}

pub(super) fn load(db: &Connection) -> Result<Vec<Person>> {
    let tx = db.unchecked_transaction()?;
    let mut rows = Vec::new();
    {
        let mut stmt = tx.prepare("SELECT id,revision,fields,extras FROM people")?;
        let mut query = stmt.query([])?;
        while let Some(row) = query.next()? {
            rows.push(Person {
                key: Some(Key(row.get(0)?, row.get(1)?)),
                fields: serde_json::from_str(&row.get::<_, String>(2)?)?,
                extras: serde_json::from_str(&row.get::<_, String>(3)?)?,
                ..Default::default()
            });
        }
        let mut links = tx.prepare("SELECT owner,peer,relation FROM links ORDER BY rowid")?;
        let mut query = links.query([])?;
        let mut by_id = rows
            .iter_mut()
            .map(|r| (r.id(), r))
            .collect::<std::collections::HashMap<_, _>>();
        while let Some(row) = query.next()? {
            if let Some(owner) = by_id.get_mut(&row.get::<_, i64>(0)?) {
                owner.links.push((row.get(1)?, row.get(2)?));
            }
        }
    }
    tx.commit()?;
    rows.sort_by_cached_key(|p| p.fields[0].to_lowercase());
    Ok(rows)
}

pub(super) fn avatar(db: &Connection, id: i64) -> Result<Option<image::RgbImage>> {
    let bytes: Option<Vec<u8>> =
        db.query_row("SELECT avatar FROM people WHERE id=?", [id], |r| r.get(0))?;
    Ok(bytes.and_then(|v| image::RgbImage::from_raw(128, 128, v)))
}
fn import(path: &str) -> Result<Vec<u8>> {
    let file = std::fs::File::open(crate::workspaces::expand(path))?;
    let mut bytes = Vec::new();
    ensure!(
        file.metadata()?.is_file(),
        "{}",
        tr("Choose a PNG or JPEG file")
    );
    file.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 8 * 1024 * 1024,
        "{}",
        tr("Avatar exceeds 8 MiB")
    );
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    ensure!(
        matches!(
            reader.format(),
            Some(image::ImageFormat::Png | image::ImageFormat::Jpeg)
        ),
        "{}",
        tr("Choose a PNG or JPEG file")
    );
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode()?;
    Ok(img
        .resize_to_fill(128, 128, image::imageops::FilterType::Triangle)
        .into_rgb8()
        .into_raw())
}

pub(super) fn save(db: &Connection, p: &Person, replace: bool) -> Result<i64> {
    ensure!(
        !p.fields[0].trim().is_empty(),
        "{}",
        tr("Enter a contact name")
    );
    let photo = if replace && !p.fields[AVATAR].is_empty() {
        Some(import(&p.fields[AVATAR]).context(tr("Choose a PNG or JPEG file"))?)
    } else {
        None
    };
    let mut fields = p.fields.clone();
    // Keep only the filename for display. Never re-open the source while browsing.
    if replace {
        fields[AVATAR] = Path::new(&fields[AVATAR])
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
    }
    let fields = serde_json::to_string(&fields)?;
    let extra = serde_json::to_string(&p.extras)?;
    let tx = db.unchecked_transaction()?;
    let id = if let Some(Key(id, rev)) = p.key {
        personal::changed(tx.execute(
            "UPDATE people SET fields=?,extras=?,revision=revision+1 WHERE id=? AND revision=?",
            params![fields, extra, id, rev],
        )?)?;
        id
    } else {
        tx.execute(
            "INSERT INTO people(fields,extras) VALUES(?,?)",
            params![fields, extra],
        )?;
        tx.last_insert_rowid()
    };
    if replace {
        tx.execute("UPDATE people SET avatar=? WHERE id=?", params![photo, id])?;
    }
    tx.execute(
        "DELETE FROM sender_defaults WHERE person=? AND address<>?",
        params![id, p.fields[2].trim()],
    )?;
    tx.execute("DELETE FROM links WHERE owner=?", [id])?;
    for (peer, name) in &p.links {
        tx.execute("INSERT INTO links VALUES(?,?,?)", params![id, peer, name])?;
    }
    tx.commit()?;
    Ok(id)
}
pub(super) fn delete(db: &Connection, Key(id, rev): Key) -> Result<()> {
    personal::changed(db.execute(
        "DELETE FROM people WHERE id=? AND revision=?",
        params![id, rev],
    )?)
}

pub(super) fn defaults(db: &Connection) -> Result<std::collections::HashMap<String, i64>> {
    let mut query = db.prepare("SELECT address,person FROM sender_defaults")?;
    let pairs = query.query_map([], |r| {
        Ok((r.get::<_, String>(0)?.to_ascii_lowercase(), r.get(1)?))
    })?;
    Ok(pairs.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn prefer(db: &Connection, p: &Person, clear: bool) -> Result<()> {
    let Key(id, rev) = p.key.context("Missing contact")?;
    let address = p.fields[2].trim();
    let count = if clear {
        db.execute(
            "DELETE FROM sender_defaults WHERE address=? AND person=?",
            params![address, id],
        )?
    } else {
        db.execute(
            "INSERT INTO sender_defaults(address,person)
            SELECT ?,id FROM people WHERE id=? AND revision=?
            ON CONFLICT(address) DO UPDATE SET person=excluded.person",
            params![address, id, rev],
        )?
    };
    personal::changed(count)
}

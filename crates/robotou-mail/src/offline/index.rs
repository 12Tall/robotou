//! Bounded per-row trigram signatures. The sealed catalog is the sole disk
//! index. A collision only adds a candidate, never a match. Older catalogs
//! without signatures remain searchable by exact comparison.
use super::*;
use icu_normalizer::ComposingNormalizer;
use sha2::{Digest, Sha256};

pub const PAGE_SIZE: usize = 50;

#[derive(Clone, Default, Serialize)]
pub enum Scope {
    Folder(String),
    #[default]
    Account,
    /// The trusted UI supplies its active accounts, never a list from JSON.
    Accounts(Vec<Owner>),
}

#[derive(Clone, Default, Serialize)]
pub struct Query {
    pub scope: Scope,
    pub filter: SearchFilter,
    #[serde(skip)]
    pub cursor: Option<Cursor>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    offset: usize,
    snapshot: [u8; 32],
}

fn fold(text: &str) -> String {
    let nfc = ComposingNormalizer::new_nfc();
    nfc.normalize(&nfc.normalize(text).to_lowercase())
        .into_owned()
}

// One field per string so matches cannot span field boundaries.
pub(super) struct Fields([Zeroizing<String>; 5]);

impl Row {
    pub(super) fn set_body(&mut self, body: Option<Body>) {
        self.body = body;
        self.grams_v1.clear();
        self.folded.take();
    }

    fn fields(&self) -> &Fields {
        self.folded.get_or_init(|| {
            let b = self.body.as_ref();
            Fields(
                [
                    self.summary.subject.as_str(),
                    self.summary.from.as_str(),
                    self.summary.preview.text.as_deref().unwrap_or_default(),
                    b.map_or("", |b| b.participants.as_str()),
                    b.map_or("", |b| b.text.as_str()),
                ]
                .map(|s| Zeroizing::new(fold(s))),
            )
        })
    }

    pub(super) fn index(&mut self) {
        if !self.grams_v1.is_empty() {
            return;
        }
        let fields = &self.fields().0;
        let bytes = fields.iter().map(|s| s.len()).sum::<usize>();
        let mut words = vec![0u64; bytes.div_ceil(16).clamp(2, 128)];
        for gram in fields.iter().flat_map(|s| grams(s)) {
            let (word, bit) = position(gram, words.len());
            words[word] |= bit;
        }
        self.grams_v1 = words;
    }

    fn matches(&self, q: &Needle) -> bool {
        let s = &self.summary;
        if (q.filter.unread_only && s.seen)
            || (q.filter.starred_only && !s.flagged)
            || (q.filter.has_attachment && !s.has_attachments)
        {
            return false;
        }
        if q.text.is_empty() && q.from.is_empty() && q.subject.is_empty() {
            return true;
        }
        if !self.grams_v1.is_empty()
            && q.grams.iter().any(|&g| {
                let (word, bit) = position(g, self.grams_v1.len());
                self.grams_v1[word] & bit == 0
            })
        {
            return false;
        }
        let fields = &self.fields().0;
        fields[0].contains(&q.subject)
            && fields[1].contains(&q.from)
            && fields.iter().any(|s| s.contains(&q.text))
    }
}

// Stable across platforms. Byte trigrams work for any UTF-8 substring,
// including single CJK characters. Shorter queries use the exact pass.
fn grams(text: &str) -> impl Iterator<Item = u32> + '_ {
    text.as_bytes()
        .windows(3)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], 0]).wrapping_mul(0x9e3779b1) >> 8)
}

fn position(gram: u32, len: usize) -> (usize, u64) {
    ((gram as usize >> 6) % len, 1u64 << (gram & 63))
}

struct Needle<'a> {
    filter: &'a SearchFilter,
    text: String,
    from: String,
    subject: String,
    grams: Vec<u32>,
}

impl<'a> Needle<'a> {
    fn new(filter: &'a SearchFilter) -> Option<Self> {
        let [text, from, subject] = [
            filter.query.as_str(),
            filter.from.as_deref().unwrap_or(""),
            filter.subject.as_deref().unwrap_or(""),
        ];
        if [text, from, subject].iter().any(|s| s.len() > 2048) {
            return None;
        }
        let [text, from, subject] = [text, from, subject].map(|s| fold(s.trim()));
        let grams = [&text, &from, &subject]
            .into_iter()
            .flat_map(|s| grams(s))
            .take(64)
            .collect();
        Some(Self {
            filter,
            text,
            from,
            subject,
            grams,
        })
    }
}

impl Store {
    pub(super) fn search(
        &self,
        owner: &Owner,
        query: &Query,
        snapshot: &[u8; 32],
        generation: u64,
        paged: bool,
        valid: impl Fn() -> bool,
    ) -> Option<Results> {
        let mut out = Results {
            enabled: self.enabled.contains(owner),
            page: 1,
            ..Default::default()
        };
        if !out.enabled {
            return Some(out);
        }
        out.folders = self
            .folders
            .iter()
            .filter(|f| &f.owner == owner)
            .map(|f| f.name.clone())
            .collect();
        let needle = Needle::new(&query.filter)?;
        // A cursor is only a freshness check. Every request independently
        // resolves its account(s) against the unlocked vault.
        let mut hash = Sha256::new();
        hash.update(snapshot);
        hash.update(serde_json::to_vec(&(generation, owner, query)).ok()?);
        let cursor = |offset: usize| Cursor {
            offset,
            snapshot: hash
                .clone()
                .chain_update((offset as u64).to_le_bytes())
                .finalize()
                .into(),
        };
        let mut offset = 0;
        if let Some(c) = &query.cursor {
            if c.snapshot != cursor(c.offset).snapshot || !c.offset.is_multiple_of(PAGE_SIZE) {
                out.stale = true;
                return Some(out);
            }
            offset = c.offset;
        }
        let mut hits = Vec::new();
        for f in &self.folders {
            let include = match &query.scope {
                Scope::Folder(name) => &f.owner == owner && &f.name == name,
                Scope::Account => &f.owner == owner,
                Scope::Accounts(active) => {
                    active.contains(&f.owner) && self.enabled.contains(&f.owner)
                }
            };
            if !include {
                continue;
            }
            out.known += u64::from(f.total);
            for row in &f.rows {
                if out.headers.is_multiple_of(32) && !valid() {
                    return None;
                }
                out.headers += 1;
                out.bodies += usize::from(row.body.is_some());
                if row.matches(&needle) {
                    hits.push((f, row));
                }
            }
        }
        if !valid() {
            return None;
        }
        // Stable sort preserves catalog order for identical dates and UIDs.
        hits.sort_by_key(|(_, r)| std::cmp::Reverse((r.summary.date, r.summary.uid)));
        out.matches = hits.len();
        out.page = offset / PAGE_SIZE + 1;
        out.previous = offset.checked_sub(PAGE_SIZE).map(cursor);
        if paged && offset.saturating_add(PAGE_SIZE) < out.matches {
            out.next = Some(cursor(offset + PAGE_SIZE));
        }
        for (f, r) in hits
            .into_iter()
            .skip(offset)
            .take(if paged { PAGE_SIZE } else { usize::MAX })
        {
            out.hits.push(Hit {
                owner: f.owner.clone(),
                account: f.owner.address.clone(),
                epoch: f.epoch,
                folder: f.name.clone(),
                synced: f.synced,
                summary: r.summary.clone(),
                body: r.body.clone(),
                complete: r.blob.is_some(),
                attachments: r.blob.as_ref().map(|b| b.names.clone()).unwrap_or_default(),
            });
        }
        Some(out)
    }
}

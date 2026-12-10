//! Deterministic conversation threading for message lists.
//!
//! Messages are grouped by `Message-ID` / `In-Reply-To` / `References` linkage first, falling back
//! to normalized subjects (stripping common reply/forward prefixes) when reply headers are absent.

use std::cmp::Reverse;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::message::Summary;

/// A grouped mail conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadGroup {
    /// Deterministic thread identifier (root Message-ID when available, else normalized subject
    /// or earliest UID).
    pub id: String,
    /// Display subject of the conversation (normalized of leading reply/forward prefixes when
    /// non-empty).
    pub subject: String,
    /// Messages belonging to this thread, ordered oldest to newest by `(date, uid)`.
    pub messages: Vec<Summary>,
    /// Unix timestamp of the newest message in the thread.
    pub latest_timestamp: i64,
    /// UID of the newest message in the thread.
    pub latest_uid: u32,
    /// Count of unread (`!seen`) messages in the thread.
    pub unread_count: usize,
    /// Whether any message in the thread is flagged/starred.
    pub starred: bool,
    /// Unique non-empty senders in order of first appearance (oldest to newest, deduplicated
    /// case-insensitively).
    pub participants: Vec<String>,
}

/// Strips repeated reply/forward prefixes (`Re:`, `Fwd:`, `Fw:`, `回复:`, `转发:`, `答复:`,
/// including fullwidth `：` and numbered forms like `Re[2]:`) and normalizes whitespace.
pub fn normalize_subject(subject: &str) -> String {
    let mut rest = subject.trim();
    while let Some(next) = strip_reply_prefix(rest) {
        rest = next.trim_start();
    }
    rest.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_reply_prefix(s: &str) -> Option<&str> {
    let s = s.trim_start();
    // Unicode prefixes (Chinese reply/forward) with ASCII or fullwidth colon.
    for prefix in ["回复", "转发", "答复"] {
        if let Some(after) = s.strip_prefix(prefix) {
            let after = after.trim_start();
            if let Some(rest) = after.strip_prefix(':').or_else(|| after.strip_prefix('：')) {
                return Some(rest);
            }
        }
    }
    // ASCII prefixes: Re, Fwd, Fw (case-insensitive), optionally followed by `[digits]`.
    let bytes = s.as_bytes();
    for prefix in ["fwd", "fw", "re"] {
        if bytes.len() > prefix.len()
            && s.is_char_boundary(prefix.len())
            && s[..prefix.len()].eq_ignore_ascii_case(prefix)
        {
            let mut after = &s[prefix.len()..];
            if let Some(bracketed) = after.strip_prefix('[') {
                if let Some(close) = bracketed.find(']') {
                    if !bracketed[..close].is_empty()
                        && bracketed[..close].bytes().all(|b| b.is_ascii_digit())
                    {
                        after = &bracketed[close + 1..];
                    }
                }
            }
            let after = after.trim_start();
            if let Some(rest) = after.strip_prefix(':').or_else(|| after.strip_prefix('：')) {
                return Some(rest);
            }
        }
    }
    None
}

fn normalize_msg_id(raw: &str) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_ascii_lowercase())
    }
}

struct DisjointSet {
    parent: Vec<usize>,
}

impl DisjointSet {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            if ra < rb {
                self.parent[rb] = ra;
            } else {
                self.parent[ra] = rb;
            }
        }
    }
}

/// Groups `messages` into deterministic conversation threads sorted newest-first.
///
/// Grouping links messages by `Message-ID`, `In-Reply-To`, and `References` first. Messages
/// without reply headers (`in_reply_to` and `references` empty) fall back to matching by
/// normalized subject when non-empty. Messages within each [`ThreadGroup`] are ordered oldest to
/// newest by `(date, uid)`.
pub fn group_threads(messages: &[Summary]) -> Vec<ThreadGroup> {
    if messages.is_empty() {
        return Vec::new();
    }

    // Work in deterministic oldest-to-newest order so input permutation cannot change grouping.
    let mut ordered: Vec<&Summary> = messages.iter().collect();
    ordered.sort_by_key(|m| (m.date, m.uid));

    let n = ordered.len();
    let mut dsu = DisjointSet::new(n);

    // Pass 1: link messages via Message-ID, In-Reply-To, and References.
    let mut id_owner: HashMap<String, usize> = HashMap::new();
    for (idx, msg) in ordered.iter().enumerate() {
        let ids = msg
            .message_id
            .iter()
            .chain(msg.in_reply_to.iter())
            .chain(msg.references.iter())
            .filter_map(|raw| normalize_msg_id(raw));
        for id in ids {
            if let Some(&other) = id_owner.get(&id) {
                dsu.union(idx, other);
            } else {
                id_owner.insert(id, idx);
            }
        }
    }

    // Determine which components have any reply header linkage.
    let mut comp_has_reply_headers = vec![false; n];
    let mut comp_subject_key: Vec<Option<String>> = vec![None; n];
    for (idx, msg) in ordered.iter().enumerate() {
        let root = dsu.find(idx);
        let has_reply = msg
            .in_reply_to
            .as_deref()
            .and_then(normalize_msg_id)
            .is_some()
            || msg.references.iter().any(|r| normalize_msg_id(r).is_some());
        if has_reply {
            comp_has_reply_headers[root] = true;
        }
        if comp_subject_key[root].is_none() {
            let norm = normalize_subject(&msg.subject);
            if !norm.is_empty() {
                comp_subject_key[root] = Some(norm.to_lowercase());
            }
        }
    }

    // Pass 2: subject fallback when reply headers are absent.
    // Seed subjects from header-linked components first so reply-headerless messages attach to
    // existing conversations, while two distinct header-linked threads with the same subject
    // stay separate.
    let mut subject_owner: HashMap<String, usize> = HashMap::new();
    for root in 0..n {
        if dsu.find(root) != root || !comp_has_reply_headers[root] {
            continue;
        }
        if let Some(ref key) = comp_subject_key[root] {
            subject_owner.entry(key.clone()).or_insert(root);
        }
    }
    for root in 0..n {
        if dsu.find(root) != root || comp_has_reply_headers[root] {
            continue;
        }
        if let Some(ref key) = comp_subject_key[root] {
            if let Some(&target) = subject_owner.get(key) {
                dsu.union(root, target);
            } else {
                subject_owner.insert(key.clone(), root);
            }
        }
    }

    // Pass 3: collect groups and build ThreadGroup metadata.
    let mut buckets: HashMap<usize, Vec<Summary>> = HashMap::new();
    for (idx, msg) in ordered.into_iter().enumerate() {
        let root = dsu.find(idx);
        buckets.entry(root).or_default().push(msg.clone());
    }

    let mut groups: Vec<ThreadGroup> = buckets
        .into_values()
        .map(|mut msgs| {
            msgs.sort_by_key(|m| (m.date, m.uid));
            let latest = msgs.last().expect("group is non-empty");
            let latest_timestamp = latest.date;
            let latest_uid = latest.uid;
            let unread_count = msgs.iter().filter(|m| !m.seen).count();
            let starred = msgs.iter().any(|m| m.flagged);

            let mut participants = Vec::new();
            let mut seen_participants = Vec::new();
            for m in &msgs {
                let name = m.from.trim();
                if name.is_empty() {
                    continue;
                }
                let lower = name.to_lowercase();
                if !seen_participants.contains(&lower) {
                    seen_participants.push(lower);
                    participants.push(name.to_string());
                }
            }

            let subject = msgs
                .iter()
                .find_map(|m| {
                    let norm = normalize_subject(&m.subject);
                    (!norm.is_empty()).then_some(norm)
                })
                .or_else(|| {
                    msgs.iter()
                        .map(|m| m.subject.trim())
                        .find(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_default();

            let id = msgs[0]
                .references
                .iter()
                .find_map(|r| normalize_msg_id(r))
                .or_else(|| msgs[0].in_reply_to.as_deref().and_then(normalize_msg_id))
                .or_else(|| {
                    msgs.iter()
                        .find_map(|m| m.message_id.as_deref().and_then(normalize_msg_id))
                })
                .or_else(|| {
                    let norm = normalize_subject(&subject);
                    (!norm.is_empty()).then(|| format!("subj:{}", norm.to_lowercase()))
                })
                .unwrap_or_else(|| format!("uid:{}", msgs[0].uid));

            ThreadGroup {
                id,
                subject,
                messages: msgs,
                latest_timestamp,
                latest_uid,
                unread_count,
                starred,
                participants,
            }
        })
        .collect();

    groups.sort_by_key(|g| Reverse((g.latest_timestamp, g.latest_uid)));
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(uid: u32, from: &str, subject: &str, date: i64) -> Summary {
        Summary {
            uid,
            from: from.into(),
            subject: subject.into(),
            date,
            seen: true,
            ..Summary::default()
        }
    }

    #[test]
    fn normalize_subject_strips_english_and_chinese_prefixes() {
        assert_eq!(normalize_subject("Re: Project Plan"), "Project Plan");
        assert_eq!(
            normalize_subject("RE: Fwd: fw:  Project   Plan "),
            "Project Plan"
        );
        assert_eq!(normalize_subject("回复: 转发：项目计划"), "项目计划");
        assert_eq!(normalize_subject("Re[2]: 回复：Hello"), "Hello");
        assert_eq!(normalize_subject("Plain subject"), "Plain subject");
        assert_eq!(normalize_subject("   "), "");
    }

    #[test]
    fn groups_by_references_chain_and_in_reply_to_even_when_out_of_order() {
        let mut m1 = msg(1, "Alice", "Release v2", 100);
        m1.message_id = Some("m1@example.com".into());
        m1.seen = true;

        let mut m2 = msg(2, "Bob", "Re: Release v2", 200);
        m2.message_id = Some("m2@example.com".into());
        m2.in_reply_to = Some("<m1@example.com>".into());
        m2.seen = false;

        // m3 changes subject but links via References chain to m1/m2.
        let mut m3 = msg(3, "Carol", "New subject line", 300);
        m3.message_id = Some("m3@example.com".into());
        m3.references = vec!["m1@example.com".into(), "m2@example.com".into()];
        m3.flagged = true;
        m3.seen = false;

        let mut m4 = msg(4, "Dave", "Unrelated", 150);
        m4.message_id = Some("m4@example.com".into());

        // Shuffled input order.
        let groups = group_threads(&[m3.clone(), m4.clone(), m1.clone(), m2.clone()]);
        assert_eq!(groups.len(), 2);

        // Newest thread first (latest_timestamp 300 > 150).
        let main = &groups[0];
        assert_eq!(main.id, "m1@example.com");
        assert_eq!(main.subject, "Release v2");
        assert_eq!(
            main.messages.iter().map(|m| m.uid).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(main.latest_timestamp, 300);
        assert_eq!(main.latest_uid, 3);
        assert_eq!(main.unread_count, 2);
        assert!(main.starred);
        assert_eq!(main.participants, ["Alice", "Bob", "Carol"]);

        let other = &groups[1];
        assert_eq!(other.messages.len(), 1);
        assert_eq!(other.latest_uid, 4);
        assert_eq!(other.unread_count, 0);
        assert!(!other.starred);
    }

    #[test]
    fn falls_back_to_normalized_subject_when_reply_headers_are_absent() {
        let m1 = msg(10, "Alice", "季度评审", 100);
        let mut m2 = msg(11, "Bob", "回复：季度评审", 200);
        m2.seen = false;
        let m3 = msg(12, "alice", "转发: 季度评审", 300);

        let groups = group_threads(&[m3, m1, m2]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].subject, "季度评审");
        assert_eq!(
            groups[0].messages.iter().map(|m| m.uid).collect::<Vec<_>>(),
            [10, 11, 12]
        );
        assert_eq!(groups[0].unread_count, 1);
        assert_eq!(groups[0].participants, ["Alice", "Bob"]);
    }

    #[test]
    fn distinct_header_linked_threads_with_same_subject_stay_separate() {
        let mut a1 = msg(1, "Alice", "Weekly Sync", 100);
        a1.message_id = Some("a1@x".into());
        let mut a2 = msg(2, "Bob", "Re: Weekly Sync", 200);
        a2.message_id = Some("a2@x".into());
        a2.in_reply_to = Some("a1@x".into());

        let mut b1 = msg(3, "Carol", "Weekly Sync", 300);
        b1.message_id = Some("b1@x".into());
        let mut b2 = msg(4, "Dave", "Re: Weekly Sync", 400);
        b2.message_id = Some("b2@x".into());
        b2.in_reply_to = Some("b1@x".into());

        let groups = group_threads(&[a1, a2, b1, b2]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].latest_uid, 4);
        assert_eq!(groups[1].latest_uid, 2);
    }

    #[test]
    fn empty_subjects_without_reply_headers_are_not_merged() {
        let m1 = msg(1, "Alice", "", 100);
        let m2 = msg(2, "Bob", "   ", 200);
        let groups = group_threads(&[m1, m2]);
        assert_eq!(groups.len(), 2);
    }
}

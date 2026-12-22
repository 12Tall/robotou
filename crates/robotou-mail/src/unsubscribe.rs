//! Bounded unsubscribe metadata and explicit, authenticated user actions.
use crate::{
    offline::{Identity, Local, Owner},
    Draft,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct Offer {
    pub to: String,
    pub subject: String,
    pub body: String,
}
impl Offer {
    pub fn draft(&self) -> Draft {
        Draft {
            to: self.to.clone(),
            subject: self.subject.clone(),
            body: self.body.clone(),
            ..Default::default()
        }
    }
}

fn decode(input: &str, limit: usize) -> Option<String> {
    // mailto is not form data. A literal '+' stays a plus.
    let mut bytes = input.bytes();
    let mut out = vec![];
    while let Some(b) = bytes.next() {
        if out.len() >= limit {
            return None;
        }
        out.push(if b == b'%' {
            let hi = (bytes.next()? as char).to_digit(16)?;
            let lo = (bytes.next()? as char).to_digit(16)?;
            (hi * 16 + lo) as u8
        } else {
            b
        });
    }
    let s = String::from_utf8(out).ok()?;
    (!s.chars()
        .any(|c| c.is_control() || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')))
    .then_some(s)
}
fn offer(uri: &str) -> Option<Offer> {
    if !uri.is_ascii() || uri.bytes().any(|b| b <= 32 || b == 127) || uri.contains(['#', '<', '>'])
    {
        return None;
    }
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("mailto") {
        return None;
    }
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    let to = decode(address, 254)?;
    let (user, host) = to.split_once('@')?;
    if user.is_empty()
        || user.len() > 64
        || user.starts_with('.')
        || user.ends_with('.')
        || user.contains("..")
        || !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-=".contains(&b))
        || !host.contains('.')
        || !host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return None;
    }
    let (mut subject, mut body) = (None, None);
    if !query.is_empty() {
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=')?;
            match k.to_ascii_lowercase().as_str() {
                "subject" if subject.is_none() => subject = Some(decode(v, 256)?),
                "body" if body.is_none() => body = Some(decode(v, 1024)?),
                _ => return None,
            }
        }
    }
    Some(Offer {
        to,
        subject: subject.unwrap_or_default(),
        body: body.unwrap_or_default(),
    })
}

#[derive(Default)]
struct Headers {
    list: Option<String>,
    post: Option<String>,
    malformed: bool,
    invalid_post: bool,
}
impl Headers {
    fn read(raw: &[u8]) -> Self {
        let mut result = Self::default();
        let mut current = None;
        for line in raw[..raw.len().min(65536)].split_inclusive(|b| *b == b'\n') {
            let Some(line) = line.strip_suffix(b"\n") else {
                break;
            };
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                return result;
            }
            let part = if line.starts_with(b" ") || line.starts_with(b"\t") {
                line
            } else {
                current = None;
                let Some(at) = line.iter().position(|b| *b == b':') else {
                    result.malformed = true;
                    continue;
                };
                let name = &line[..at];
                if name.is_empty() || !name.iter().all(|b| (33..=126).contains(b)) {
                    result.malformed = true;
                    continue;
                }
                if name.eq_ignore_ascii_case(b"List-Unsubscribe") {
                    if result.list.replace(String::new()).is_some() {
                        result.malformed = true
                    }
                    current = Some(false);
                } else if name.eq_ignore_ascii_case(b"List-Unsubscribe-Post") {
                    if result.post.replace(String::new()).is_some() {
                        result.invalid_post = true
                    }
                    current = Some(true);
                } else {
                    continue;
                }
                &line[at + 1..]
            };
            let Some(post) = current else { continue };
            let field = if post {
                &mut result.post
            } else {
                &mut result.list
            };
            let Some(value) = field.as_mut() else {
                continue;
            };
            if value.len() + part.len() + 1 > 4096
                || !part.iter().all(|b| *b == 9 || (32..=126).contains(b))
            {
                if post {
                    result.invalid_post = true
                } else {
                    result.malformed = true
                }
                current = None;
                continue;
            }
            if !value.is_empty() {
                value.push(' ')
            }
            value.push_str(std::str::from_utf8(part).unwrap().trim_matches([' ', '\t']));
        }
        result.malformed = true;
        result
    }
    fn alternatives(&self) -> Option<Vec<&str>> {
        if self.malformed {
            return None;
        }
        let mut rest = self.list.as_ref()?.trim();
        let mut items = vec![];
        for _ in 0..8 {
            let (uri, tail) = rest.strip_prefix('<')?.split_once('>')?;
            if uri.is_empty() || uri.contains('<') {
                return None;
            }
            items.push(uri);
            if tail.trim().is_empty() {
                return Some(items);
            }
            rest = tail.trim_start().strip_prefix(',')?.trim_start();
        }
        None
    }
    fn endpoint(&self) -> Result<Endpoint, Outcome> {
        if self.invalid_post {
            return Err(Outcome::Invalid);
        }
        let alternatives = self.alternatives().ok_or(Outcome::Invalid)?;
        let mut endpoint = None;
        for item in alternatives {
            let (scheme, _) = item.split_once(':').ok_or(Outcome::Invalid)?;
            if scheme.eq_ignore_ascii_case("https") {
                if endpoint.is_some() {
                    return Err(Outcome::Invalid);
                }
                endpoint = Some(Endpoint::parse(item).ok_or(Outcome::Invalid)?);
            } else if !scheme.eq_ignore_ascii_case("mailto") || offer(item).is_none() {
                return Err(Outcome::Invalid);
            }
        }
        match self.post.as_deref() {
            Some(http_policy::FORM) => endpoint.ok_or(Outcome::Invalid),
            None => Err(Outcome::Manual),
            _ => Err(Outcome::Invalid),
        }
    }
}

pub fn offers(raw: &[u8]) -> Vec<Offer> {
    let headers = Headers::read(raw);
    let mut out = vec![];
    for uri in headers.alternatives().unwrap_or_default() {
        if let Some(item) = offer(uri) {
            if !out.contains(&item) {
                out.push(item)
            }
        }
    }
    out
}

mod provider;
use crate::http_policy::{self, Endpoint, Transport};
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

fn fingerprint(raw: &[u8]) -> String {
    format!("{:x}", Sha256::digest(raw))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsubscribeAuthentication {
    MissingEvidence,
    Verified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Manual,
    Invalid,
    Ready,
    Denied,
    Unavailable,
    Accepted,
    Refused,
    Unknown,
}

/// Only this display data crosses the Web boundary. No URL, query,
/// attestation or authority supplied by the browser can select a target.
#[derive(Serialize)]
pub struct Preview {
    pub status: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<String>,
    #[serde(skip)]
    pub ticket: Option<Ticket>,
}

pub struct Ticket {
    nonce: String,
    local: Weak<Local>,
    identity: Identity,
    digest: String,
    deadline: Instant,
    endpoint: Endpoint,
}
#[derive(Serialize, Deserialize)]
struct Attempt {
    owner: Owner,
    digest: String,
    outcome: Outcome,
}

impl Local {
    fn attempts<T>(
        &self,
        write: bool,
        apply: impl FnOnce(&mut Vec<Attempt>) -> Option<T>,
    ) -> Option<T> {
        self.records(
            "one-click",
            "RTO-ONE-CLICK-1\n",
            "robotou/mail/one-click-history/v1",
            write,
            apply,
        )
    }
    fn previous(&self, digest: &str) -> Option<Option<Outcome>> {
        self.attempts(false, |rows| {
            Some(
                rows.iter()
                    .find(|r| r.owner == self.owner && r.digest == digest)
                    .map(|r| r.outcome),
            )
        })
    }
    pub fn one_click(self: &Arc<Self>, message: &Identity, raw: &[u8]) -> Option<Preview> {
        let headers = Headers::read(raw);
        if headers.post.is_none()
            && headers.list.as_ref().is_none_or(|list| {
                !list.to_ascii_lowercase().contains("https:")
                    && !headers.malformed
                    && headers
                        .alternatives()
                        .is_some_and(|v| v.iter().all(|s| offer(s).is_some()))
            })
        {
            return None;
        }
        let status = |status| {
            Some(Preview {
                status,
                host: None,
                confirmation: None,
                ticket: None,
            })
        };
        let endpoint = match headers.endpoint() {
            Ok(e) => e,
            Err(e) => return status(e),
        };
        if message.epoch == 0
            || message.uid == 0
            || message.folder.is_empty()
            || !self.client.unlocked()
        {
            return status(Outcome::Denied);
        }
        let digest = fingerprint(raw);
        match self.previous(&digest) {
            None => return status(Outcome::Denied),
            Some(Some(old)) => return status(old),
            _ => (),
        }
        if provider::authenticate(self, &digest) != UnsubscribeAuthentication::Verified {
            return status(Outcome::Manual);
        }
        let nonce = robotou_core::capability::random_text(24);
        Some(Preview {
            status: Outcome::Ready,
            host: Some(endpoint.host.clone()),
            confirmation: Some(nonce.clone()),
            ticket: Some(Ticket {
                nonce,
                local: Arc::downgrade(self),
                identity: message.clone(),
                digest,
                deadline: Instant::now() + Duration::from_secs(120),
                endpoint,
            }),
        })
    }
}

impl Ticket {
    pub fn current(&self) -> bool {
        Instant::now() < self.deadline && self.local.upgrade().is_some_and(|l| l.client.unlocked())
    }
    pub fn matches(&self, local: &Arc<Local>, message: &Identity, confirmation: &str) -> bool {
        self.current()
            && &self.identity == message
            && self.nonce == confirmation
            && self.local.ptr_eq(&Arc::downgrade(local))
    }
    pub fn confirm(self, enabled: impl Fn() -> bool) -> Outcome {
        self.dispatch(&http_policy::Direct, enabled)
    }
    fn dispatch(self, t: &impl Transport, enabled: impl Fn() -> bool) -> Outcome {
        let Some(local) = self.local.upgrade() else {
            return Outcome::Denied;
        };
        let same = |r: &Attempt| r.owner == local.owner && r.digest == self.digest;
        let verified = || {
            self.current()
                && enabled()
                && provider::authenticate(&local, &self.digest)
                    == UnsubscribeAuthentication::Verified
                && local
                    .client
                    .accounts()
                    .is_some_and(|v| v.iter().any(|a| Owner::from(a) == local.owner))
        };
        if !verified() || local.previous(&self.digest) != Some(None) {
            return Outcome::Denied;
        }
        let claimed = std::cell::Cell::new(false);
        let outcome = http_policy::post(
            t,
            &self.endpoint,
            || self.current() && enabled(),
            || {
                if !verified() {
                    return false;
                }
                // Competing previews and other processes share this encrypted
                // write-ahead marker. A crash never authorizes another POST.
                let won = local
                    .attempts(true, |rows| {
                        if rows.iter().any(same) {
                            return None;
                        }
                        rows.insert(
                            0,
                            Attempt {
                                owner: local.owner.clone(),
                                digest: self.digest.clone(),
                                outcome: Outcome::Unknown,
                            },
                        );
                        rows.truncate(1024);
                        Some(())
                    })
                    .is_some();
                claimed.set(won);
                won
            },
        );
        if claimed.get() && outcome != Outcome::Unknown {
            let _ = local.attempts(true, |rows| {
                let record = rows.iter_mut().find(|r| same(r))?;
                if outcome == Outcome::Denied {
                    rows.retain(|r| !same(r));
                } else {
                    record.outcome = outcome;
                }
                Some(())
            });
        }
        outcome
    }
}

// Record only the local draft action. No URL, address, message contents
// or assertion that the list accepted the request.
#[derive(Serialize, Deserialize)]
struct History {
    owner: Owner,
    message: Identity,
    count: u32,
}
impl Local {
    pub fn unsubscribe_history(&self, message: &Identity, confirm: Option<u32>) -> Option<u32> {
        if message.uid == 0
            || message.epoch == 0
            || message.folder.is_empty()
            || message.folder.len() > 1024
        {
            return None;
        }
        self.records(
            "unsubscribe",
            "RTO-UNSUB-1\n",
            "robotou/mail/unsubscribe/v1",
            confirm.is_some(),
            |rows: &mut Vec<History>| {
                let index = rows
                    .iter()
                    .position(|r| r.owner == self.owner && &r.message == message);
                let count = index.map_or(0, |i| rows[i].count);
                let Some(expected) = confirm else {
                    return Some(count);
                };
                if count != expected {
                    return None;
                }
                if let Some(i) = index {
                    rows.remove(i);
                }
                let count = count.checked_add(1)?;
                rows.insert(
                    0,
                    History {
                        owner: self.owner.clone(),
                        message: message.clone(),
                        count,
                    },
                );
                rows.truncate(256);
                Some(count)
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn folded_alternatives_are_inert_and_only_populate_draft_fields() {
        let list=offers(b"From: sender@example.test\r\nlIsT-UnSuBsCrIbE: <https://example.test/list>,\r\n <MAILTO:leave+123@example.test?Subject=Stop%20now&body=%E9%80%80%E8%AE%A2>, <mailto:b@example.test>\r\n\r\n");
        assert_eq!(list.len(), 2);
        let d = list[0].draft();
        assert_eq!(d.recipients().unwrap(), ["leave+123@example.test"]);
        assert_eq!(d.subject, "Stop now");
        assert_eq!(d.body, "退订");
        assert!(d.cc.is_empty() && d.bcc.is_empty() && d.attachments.is_empty());
    }
    #[test]
    fn malformed_injected_duplicate_and_oversize_headers_fail_closed() {
        for value in [
            "a@example.test,b@example.test",
            "a@example.test%2Cb@example.test",
            "%0d%0aBcc:a@example.test",
            "a@example.test?subject=x%0ABcc:b@example.test",
            "a@example.test?body=%0d",
            "a@example.test?subject=X&Subject=Y",
            "a@example.test?subject=%ff",
            "a@example.test?body=%XY",
            "a@example.test?bcc=b@example.test",
            "a@example.test?to=b@example.test",
            "a@example.test?body=%E2%80%AE",
            "a@example.test?attach=x",
            "a@example.test#target",
            "a@@example.test",
        ] {
            assert!(
                offers(format!("List-Unsubscribe: <mailto:{value}>\r\n\r\n").as_bytes()).is_empty(),
                "{value}"
            );
        }
        let field = "List-Unsubscribe: <mailto:a@example.test>\r\n";
        for raw in [
            format!("\r\n{field}\r\n"),
            format!("{field}{field}\r\n"),
            format!("Subject: {}\r\n{field}\r\n", "a".repeat(65536)),
            format!(
                "List-Unsubscribe: <mailto:a@example.test?subject={}>\r\n\r\n",
                "x".repeat(257)
            ),
        ] {
            assert!(offers(raw.as_bytes()).is_empty())
        }
    }
}

#[cfg(test)]
mod one_click_tests;

use super::*;
use crate::{
    net::{Security, Server},
    offline::Client,
    Account, Auth, Vault,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ring::signature::{Ed25519KeyPair, KeyPair};
use robotou_otp::{Cost, Keyring, SealKey, Unlocked};
use serde_json::{json, Value};
use std::{
    cell::Cell,
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr},
    sync::Mutex,
};
use zeroize::Zeroizing;

const RAW:&[u8]=b"Authentication-Results: trusted.example; dkim=pass\r\nList-Unsubscribe: <mailto:leave@example.test>,\r\n <https://list.example.org/u/opaque?k=secret>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\nBody";
const OK: &[u8] = b"HTTP/1.1 204 No Content\r\n\r\n";
struct Fixture {
    _dir: tempfile::TempDir,
    ring: Arc<Keyring>,
    local: Arc<Local>,
    id: Identity,
    signer: Ed25519KeyPair,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let key = SealKey::new("fixture", Cost::MIN).unwrap();
        let mut vault = Vault::create_with_key(&path, key.clone()).unwrap();
        let account = Account {
            login: "test".into(),
            address: "me@example.test".into(),
            display_name: String::new(),
            imap: Server::new("imap.example.test", 993, Security::Tls),
            smtp: Server::new("smtp.example.test", 465, Security::Tls),
            auth: Auth::Password {
                password: Zeroizing::new("fixture".into()),
            },
        };
        vault.accounts.push(account.clone());
        vault.save().unwrap();
        let ring = Keyring::new();
        let generation = ring.unlock(Unlocked {
            key,
            passphrase: Zeroizing::new("fixture".into()),
        });
        let local = Arc::new(Local {
            feed: Default::default(),
            client: Client::new(&ring, generation, &path),
            owner: Owner::from(&account),
        });
        let signer = Ed25519KeyPair::from_pkcs8(
            Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .unwrap()
                .as_ref(),
        )
        .unwrap();
        Self {
            _dir: dir,
            ring,
            local,
            id: Identity {
                folder: "INBOX".into(),
                epoch: 1,
                uid: 3,
            },
            signer,
        }
    }
    fn assertion(&self) -> Value {
        json!({"purpose":"robotou/mail/one-click/v1","owner_sha256":fingerprint(&serde_json::to_vec(&self.local.owner).unwrap()),
            "message_sha256":fingerprint(RAW),"expires_at":chrono::Utc::now().timestamp()+120,
            "untrusted_results_excluded":true,"dkim":{"valid":true,"signed_headers":["from","List-Unsubscribe","list-unsubscribe-post"]}})
    }
    fn sign(&self, a: Value) {
        let bytes = serde_json::to_vec(&a).unwrap();
        let proof = json!({"payload":STANDARD.encode(&bytes),"signature":STANDARD.encode(self.signer.sign(&bytes))});
        let dir = provider::sidecar(&self.local, ".unsubscribe-proofs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{}.json", fingerprint(RAW))),
            proof.to_string(),
        )
        .unwrap();
        std::fs::write(
            provider::sidecar(&self.local, ".unsubscribe-provider"),
            STANDARD.encode(self.signer.public_key()),
        )
        .unwrap();
    }
    fn preview(&self) -> Preview {
        self.local.one_click(&self.id, RAW).unwrap()
    }
    fn ticket(&self) -> Ticket {
        self.preview().ticket.unwrap()
    }
}
struct Wire {
    response: io::Cursor<Vec<u8>>,
    written: Arc<Mutex<Vec<u8>>>,
}
impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.response.get_ref().is_empty() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.response.read(buf)
    }
}
impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.written.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
struct Fake {
    resolved: Cell<u32>,
    connected: Cell<u32>,
    ips: Vec<IpAddr>,
    response: Vec<u8>,
    written: Arc<Mutex<Vec<u8>>>,
}
impl Fake {
    fn new(response: &[u8]) -> Self {
        Self {
            resolved: Cell::new(0),
            connected: Cell::new(0),
            ips: vec!["93.184.216.34".parse().unwrap()],
            response: response.into(),
            written: Default::default(),
        }
    }
}
impl Transport for Fake {
    type Stream = Wire;
    fn resolve(&self, host: &str, _: Instant) -> Option<Vec<IpAddr>> {
        assert_eq!(host, "list.example.org");
        self.resolved.set(self.resolved.get() + 1);
        Some(self.ips.clone())
    }
    fn connect(&self, addr: SocketAddr, host: &str, _: Instant) -> Option<Wire> {
        assert_eq!(addr, "93.184.216.34:443".parse().unwrap());
        assert_eq!(host, "list.example.org");
        self.connected.set(self.connected.get() + 1);
        Some(Wire {
            response: io::Cursor::new(self.response.clone()),
            written: self.written.clone(),
        })
    }
}

#[test]
fn untrusted_or_incomplete_evidence_never_enables_a_post() {
    let f = Fixture::new();
    assert_eq!(f.preview().status, Outcome::Manual);
    assert_eq!(offers(RAW).len(), 1);
    for (path, bad) in [
        ("/owner_sha256", json!("other")),
        ("/message_sha256", json!("other")),
        ("/expires_at", json!(0)),
        ("/untrusted_results_excluded", json!(false)),
        ("/dkim/valid", json!(false)),
        ("/dkim/signed_headers", json!(["list-unsubscribe"])),
        ("/dkim/signed_headers", json!(["list-unsubscribe-post"])),
    ] {
        let mut a = f.assertion();
        *a.pointer_mut(path).unwrap() = bad;
        f.sign(a);
        let preview = f.preview();
        assert_eq!(preview.status, Outcome::Manual);
        assert!(preview.confirmation.is_none() && preview.ticket.is_none());
    }
    f.sign(f.assertion());
    let ticket = f.ticket();
    std::fs::write(
        provider::sidecar(&f.local, ".unsubscribe-provider"),
        STANDARD.encode([0; 32]),
    )
    .unwrap();
    let fake = Fake::new(OK);
    assert_eq!(f.preview().status, Outcome::Manual);
    assert_eq!(ticket.dispatch(&fake, || true), Outcome::Denied);
    assert_eq!(fake.resolved.get(), 0);
}
#[test]
fn require_exact_single_headers_and_public_https_host_syntax() {
    let raw = String::from_utf8(RAW.to_vec()).unwrap();
    for uri in [
        "http://list.example.org/",
        "https://localhost/",
        "https://user@list.example.org/",
        "https://@list.example.org/",
        "https://list.example.org:8443/",
        "https://[::1]/",
        "https://127.0.0.1/",
        "https://2130706433/",
        "https://list.example.org/%0d%0a",
        "https://list.example.org/#fragment",
        "https://list.example.org/%",
        "https://list.example.org/a/../b",
        "https://list.example.org/>, <https://other.example.org/",
    ] {
        let s = raw.replace("https://list.example.org/u/opaque?k=secret", uri);
        assert!(Headers::read(s.as_bytes()).endpoint().is_err(), "{uri}");
    }
    for s in [
        raw.replace("One-Click", "One-Click&x=y"),
        raw.replace("One-Click", "one-click"),
        raw.replace(
            "One-Click",
            "One-Click\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click",
        ),
        raw.replace(
            "One-Click",
            "One-Click\r\nList-Unsubscribe: <https://other.example.org/>",
        ),
        raw.replace("\r\n\r\n", "\r\n"),
    ] {
        assert!(matches!(
            Headers::read(s.as_bytes()).endpoint(),
            Err(Outcome::Invalid)
        ));
    }
}
#[test]
fn rejects_every_mixed_answer_before_connecting() {
    let endpoint = Headers::read(RAW).endpoint().unwrap();
    for blocked in [
        "0.0.0.0",
        "10.0.0.1",
        "100.64.0.1",
        "127.0.0.1",
        "169.254.1.1",
        "172.16.1.1",
        "192.168.0.1",
        "192.0.2.1",
        "198.18.0.1",
        "203.0.113.1",
        "224.0.0.1",
        "255.255.255.255",
        "::1",
        "::",
        "::ffff:127.0.0.1",
        "64:ff9b::1",
        "fc00::1",
        "fe80::1",
        "ff02::1",
        "2001:db8::1",
        "2002::1",
        "3fff::1",
    ] {
        let mut fake = Fake::new(OK);
        fake.ips.push(blocked.parse().unwrap());
        assert_eq!(
            http_policy::post(&fake, &endpoint, || true, || panic!("claim")),
            Outcome::Denied
        );
        assert_eq!(fake.connected.get(), 0);
        assert!(fake.written.lock().unwrap().is_empty());
    }
}
#[test]
fn explicit_confirmation_pins_one_request_without_context_or_replay() {
    let f = Fixture::new();
    f.sign(f.assertion());
    let fake = Fake::new(OK);
    let p = f.preview();
    assert_eq!(p.status, Outcome::Ready);
    let public = serde_json::to_string(&p).unwrap();
    assert!(
        public.contains("list.example.org")
            && !public.contains("opaque")
            && !public.contains("secret")
    );
    let ticket = p.ticket.unwrap();
    let second = f.ticket();
    let mut stale = f.id.clone();
    stale.epoch += 1;
    assert!(!ticket.matches(&f.local, &stale, p.confirmation.as_ref().unwrap()));
    assert!(!ticket.matches(&f.local, &f.id, "wrong"));
    assert!(ticket.matches(&f.local, &f.id, p.confirmation.as_ref().unwrap()));
    assert_eq!(fake.resolved.get(), 0);
    assert_eq!(ticket.dispatch(&fake, || true), Outcome::Accepted);
    assert_eq!(second.dispatch(&fake, || true), Outcome::Denied);
    assert_eq!(fake.resolved.get(), 1);
    assert_eq!(fake.connected.get(), 1);
    assert_eq!(fake.written.lock().unwrap().as_slice(),b"POST /u/opaque?k=secret HTTP/1.1\r\nHost: list.example.org\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: 26\r\nConnection: close\r\n\r\nList-Unsubscribe=One-Click");
    assert_eq!(f.preview().status, Outcome::Accepted);
    let saved = std::fs::read_to_string(provider::sidecar(&f.local, ".one-click")).unwrap();
    assert!(!saved.contains("secret") && !saved.contains("accepted") && !saved.contains("opaque"));
}
#[test]
fn redirects_timeout_and_large_or_broken_responses_are_never_retried() {
    for (response, expected) in [
        (
            b"HTTP/1.1 302 Found\r\nLocation: https://other.example.org/\r\n\r\n".to_vec(),
            Outcome::Refused,
        ),
        (vec![], Outcome::Unknown),
        (vec![b'X'; 10000], Outcome::Unknown),
        (
            b"HTTP/1.1 503 Unavailable\r\n\r\n".to_vec(),
            Outcome::Unknown,
        ),
    ] {
        let f = Fixture::new();
        f.sign(f.assertion());
        let fake = Fake::new(&response);
        assert_eq!(f.ticket().dispatch(&fake, || true), expected);
        assert_eq!(fake.connected.get(), 1);
        assert_eq!(fake.resolved.get(), 1);
        assert_eq!(f.preview().status, expected);
        assert!(f.preview().ticket.is_none());
    }
}
#[test]
fn disabled_expired_locked_or_failed_history_write_cannot_dispatch() {
    let f = Fixture::new();
    f.sign(f.assertion());
    let fake = Fake::new(OK);
    assert_eq!(f.ticket().dispatch(&fake, || false), Outcome::Denied);
    let mut ticket = f.ticket();
    ticket.deadline = Instant::now();
    assert_eq!(ticket.dispatch(&fake, || true), Outcome::Denied);
    assert_eq!(fake.resolved.get(), 0);
    let ticket = f.ticket();
    f.local.fail_next_write_for_test();
    assert_eq!(ticket.dispatch(&fake, || true), Outcome::Denied);
    assert!(fake.written.lock().unwrap().is_empty());
    let ticket = f.ticket();
    f.ring.lock();
    assert_eq!(ticket.dispatch(&fake, || true), Outcome::Denied);
    assert_eq!(fake.resolved.get(), 1);
}

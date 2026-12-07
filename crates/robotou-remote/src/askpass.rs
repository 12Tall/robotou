//! Passwords for hosts that do not take a key, and the keys of hosts not seen before. `ssh` asks a helper program
//! (`SSH_ASKPASS`), and robotou is that helper: started by `ssh`, it asks the robotou that started
//! `ssh` over a loopback connection, named by a token made for that one run.
//!
//! - Passwords are in memory only: never on disk, a command line or in an environment.
//! - Each belongs to a destination and to the `user@host` that `ssh` names when it asks, so a jump
//!   host is never given the password of the host behind it.
//! - A new host's key is trusted only once the user has seen its fingerprint and said so. The answer
//!   is that fingerprint, never `yes`, so `ssh` itself refuses any other key. A changed key is never
//!   asked about: `ssh` refuses it.
//! - Anything else (a key's passphrase, a one-time code) is refused, as `BatchMode` does.
//! - A password is given once per run, and forgotten when the host refuses it.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

/// Tells the helper where to ask: `<port> <token>`.
const ENV: &str = "ROBOTOU_ASKPASS";
/// How long a run may ask: logging in takes less.
const TICKET_LIFE: Duration = Duration::from_secs(120);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest question read.
const MAX_QUESTION: u64 = 4096;

/// A password `ssh` asked for and robotou does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    /// `user@host`, as `ssh` names it.
    pub who: String,
    /// The host refused the password given before.
    pub wrong: bool,
}

/// The key of a host that is not in `known_hosts`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NewKey {
    /// The host, as `ssh` names it: `dev (10.0.0.9)`.
    pub host: String,
    /// `ED25519`, `RSA`, …
    pub kind: String,
    /// `SHA256:…`
    pub fingerprint: String,
}

/// One run of `ssh`, which may ask for passwords.
#[derive(Debug)]
pub struct Ticket(String);

struct Run {
    destination: String,
    until: Instant,
    /// Whose passwords were given, in order.
    given: Vec<String>,
    /// Something other than a password was asked after one was given (a one-time code).
    other: bool,
}

#[derive(Default)]
struct State {
    /// By destination and `user@host`.
    passwords: HashMap<(String, String), Zeroizing<String>>,
    runs: HashMap<String, Run>,
    /// By destination.
    wanted: HashMap<String, Wanted>,
    /// The key `ssh` asked about and the user has not trusted, by destination.
    new_keys: HashMap<String, NewKey>,
    /// Keys the user trusted, by destination. `ssh` adds them to `known_hosts`; when it cannot, it
    /// asks again.
    trusted: HashSet<(String, NewKey)>,
}

/// Keeps the passwords and answers the helper.
pub struct Askpass {
    /// The program `ssh` starts to ask: robotou.
    helper: PathBuf,
    state: Arc<Mutex<State>>,
    /// The port it answers on, once something may ask; `None` when there is none to be had.
    port: OnceLock<Option<u16>>,
    /// Whether the `ssh` in use asks a helper when told to.
    supported: OnceLock<bool>,
}

impl std::fmt::Debug for Askpass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Askpass").finish_non_exhaustive()
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl Askpass {
    /// `helper` is a program that calls [`help`] first thing.
    pub fn new(helper: PathBuf) -> Askpass {
        Askpass {
            helper,
            state: Arc::default(),
            port: OnceLock::new(),
            supported: OnceLock::new(),
        }
    }

    /// Keeps `password` for `who` on the way to `destination`.
    pub fn set(&self, destination: &str, who: &str, password: Zeroizing<String>) {
        lock(&self.state)
            .passwords
            .insert((destination.into(), who.into()), password);
    }

    /// The user trusts `key` on the way to `destination`.
    pub fn trust(&self, destination: &str, key: NewKey) {
        lock(&self.state).trusted.insert((destination.into(), key));
    }

    /// The new key `ssh` asked about on the way to `destination`, told once.
    pub fn take_new_key(&self, destination: &str) -> Option<NewKey> {
        lock(&self.state).new_keys.remove(destination)
    }

    /// Says that `destination` has a new key, as a run of `ssh` does by asking; for tests.
    #[doc(hidden)]
    pub fn ask_about(&self, destination: &str, key: NewKey) {
        lock(&self.state).new_keys.insert(destination.into(), key);
    }

    /// Forgets the passwords of `destination`.
    pub fn forget(&self, destination: &str) {
        let mut state = lock(&self.state);
        state.passwords.retain(|(d, _), _| d != destination);
        state.wanted.remove(destination);
        state.new_keys.remove(destination);
        state.trusted.retain(|(d, _)| d != destination);
    }

    /// Says that `destination` needs a password, as a run of `ssh` does by asking; for tests.
    #[doc(hidden)]
    pub fn want(&self, destination: &str, wanted: Wanted) {
        lock(&self.state).wanted.insert(destination.into(), wanted);
    }

    /// The password `destination` needs, told once.
    pub fn take_wanted(&self, destination: &str) -> Option<Wanted> {
        lock(&self.state).wanted.remove(destination)
    }

    /// Lets `command`, a run of `ssh` to `destination`, ask for passwords. `None` when that `ssh`
    /// cannot: it must then run in `BatchMode`, or it would ask on robotou's own screen.
    pub(crate) fn admit(&self, destination: &str, command: &mut Command) -> Option<Ticket> {
        let program = Path::new(command.get_program()).to_path_buf();
        if !*self.supported.get_or_init(|| asks_a_helper(&program)) {
            return None;
        }
        let port = (*self
            .port
            .get_or_init(|| serve(Arc::clone(&self.state)).ok()))?;
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).ok()?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let now = Instant::now();
        let mut state = lock(&self.state);
        state.runs.retain(|_, run| run.until > now);
        state.runs.insert(
            token.clone(),
            Run {
                destination: destination.into(),
                until: now + TICKET_LIFE,
                given: Vec::new(),
                other: false,
            },
        );
        command
            .env("SSH_ASKPASS", &self.helper)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(ENV, format!("{port} {token}"));
        Some(Ticket(token))
    }

    /// The run is over; with `refused`, because the login was. The password given last is then
    /// wrong: the ones before it were taken, or `ssh` had not come as far.
    pub(crate) fn done(&self, ticket: Ticket, refused: bool) {
        let mut state = lock(&self.state);
        let Some(mut run) = state.runs.remove(&ticket.0) else {
            return;
        };
        let Some(who) = run.given.pop().filter(|_| refused) else {
            return;
        };
        // Another password on the way was asked for after it, so this one was right.
        if state.wanted.contains_key(&run.destination) {
            return;
        }
        state
            .passwords
            .remove(&(run.destination.clone(), who.clone()));
        // A host that also wants a code cannot be logged in to; asking again would not help.
        if !run.other {
            state
                .wanted
                .insert(run.destination, Wanted { who, wrong: true });
        }
    }
}

/// Whether `program` is an OpenSSH that obeys `SSH_ASKPASS_REQUIRE` (8.4 or newer).
fn asks_a_helper(program: &Path) -> bool {
    Command::new(program)
        .arg("-V")
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|out| {
            version(&String::from_utf8_lossy(&out.stderr)).is_some_and(|v| v >= (8, 4))
        })
}

/// The version in `OpenSSH_10.0p2 Debian-7, …` or `OpenSSH_for_Windows_9.5p1, …`.
fn version(text: &str) -> Option<(u32, u32)> {
    let rest = text.trim_start().strip_prefix("OpenSSH_")?;
    let rest = rest.strip_prefix("for_Windows_").unwrap_or(rest);
    let (major, rest) = rest.split_once('.')?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    Some((major.parse().ok()?, rest[..end].parse().ok()?))
}

/// Whose password `question` asks for: `user@host's password: `, or a prompt of the host's that
/// `ssh` puts `(user@host) ` before. `None` for any other question.
fn asked_for(question: &str) -> Option<&str> {
    let question = question.trim();
    let who = if let Some(rest) = question.strip_prefix('(') {
        let (who, prompt) = rest.split_once(") ")?;
        let prompt = prompt.trim().trim_end_matches(':').to_ascii_lowercase();
        // `Password`, `Password for deb@dev`, `deb's password`; not `One-time password`.
        let plain = prompt == "password"
            || prompt.starts_with("password for ")
            || prompt.ends_with("'s password");
        plain.then_some(who)?
    } else {
        question.strip_suffix("'s password:")?
    };
    (who.contains('@') && !who.contains(char::is_whitespace)).then_some(who)
}

/// The key `question` asks whether to trust. A prompt of a host's own never passes for this one:
/// `ssh` puts `(user@host) ` before those.
fn new_key(question: &str) -> Option<NewKey> {
    let rest = question
        .trim_start()
        .strip_prefix("The authenticity of host '")?;
    let (host, rest) = rest.split_once("' can't be established")?;
    let (before, after) = rest.split_once(" key fingerprint is")?;
    let word = |text: Option<&str>| text.filter(|t| !t.is_empty()).map(str::to_string);
    // `is SHA256:….` up to OpenSSH 10.0, `is: SHA256:…` in 10.2.
    let after = after.strip_prefix(':').unwrap_or(after);
    let fingerprint = word(after.split_whitespace().next())?;
    let fingerprint = fingerprint.trim_end_matches('.').to_string();
    fingerprint.starts_with("SHA256:").then_some(NewKey {
        host: host.to_string(),
        kind: word(before.split_whitespace().last())?,
        fingerprint,
    })
}

/// The answer to `question` from the run `token`.
fn answer(state: &Mutex<State>, token: &str, question: &str) -> Option<Zeroizing<String>> {
    let mut state = lock(state);
    let State {
        passwords,
        runs,
        wanted,
        new_keys,
        trusted,
    } = &mut *state;
    let run = runs
        .get_mut(token)
        .filter(|run| run.until > Instant::now())?;
    if let Some(key) = new_key(question) {
        let asked = (run.destination.clone(), key);
        if trusted.contains(&asked) {
            return Some(Zeroizing::new(asked.1.fingerprint));
        }
        new_keys.insert(asked.0, asked.1);
        return None;
    }
    let Some(who) = asked_for(question) else {
        run.other |= !run.given.is_empty();
        return None;
    };
    if run.given.iter().any(|given| given == who) {
        return None;
    }
    match passwords.get(&(run.destination.clone(), who.to_string())) {
        Some(password) => {
            run.given.push(who.to_string());
            wanted.remove(&run.destination);
            Some(password.clone())
        }
        None => {
            wanted.insert(
                run.destination.clone(),
                Wanted {
                    who: who.to_string(),
                    wrong: false,
                },
            );
            None
        }
    }
}

/// Answers helpers on a loopback port for as long as robotou runs.
fn serve(state: Arc<Mutex<State>>) -> io::Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    thread::Builder::new()
        .name("askpass".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&state);
                // Its own thread, so that one that says nothing holds up nobody.
                let _ = thread::Builder::new().spawn(move || reply(&state, stream));
            }
        })?;
    Ok(port)
}

fn reply(state: &Mutex<State>, mut stream: TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut reader = BufReader::new(stream.try_clone()?.take(MAX_QUESTION));
    let (mut token, mut question) = (String::new(), String::new());
    reader.read_line(&mut token)?;
    reader.read_line(&mut question)?;
    if let Some(password) = answer(state, token.trim(), &question) {
        stream.write_all(b"+")?;
        stream.write_all(password.as_bytes())?;
    }
    Ok(())
}

/// The helper's part: when `ssh` started this program to ask for a password, prints it and returns
/// the exit code. `None` when this is an ordinary start.
pub fn help() -> Option<i32> {
    let place = std::env::var(ENV).ok()?;
    let question = std::env::args().nth(1).unwrap_or_default();
    Some(match ask(&place, &question) {
        Ok(Some(password)) => {
            let mut out = io::stdout();
            let printed = out
                .write_all(password.as_bytes())
                .and_then(|()| out.write_all(b"\n"))
                .and_then(|()| out.flush());
            i32::from(printed.is_err())
        }
        _ => 1,
    })
}

fn ask(place: &str, question: &str) -> io::Result<Option<Zeroizing<String>>> {
    let (port, token) = place
        .split_once(' ')
        .and_then(|(port, token)| Some((port.parse::<u16>().ok()?, token)))
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    let question = question.replace(['\r', '\n'], " ");
    stream.write_all(format!("{token}\n{question}\n").as_bytes())?;
    let mut said = Zeroizing::new(String::new());
    stream.read_to_string(&mut said)?;
    Ok(said.strip_prefix('+').map(|p| Zeroizing::new(p.into())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(text: &str) -> Zeroizing<String> {
        Zeroizing::new(text.into())
    }

    /// An [`Askpass`] with one run to `dev`.
    fn with_run() -> (Askpass, Ticket) {
        let askpass = Askpass::new("robotou".into());
        let ticket = another_run(&askpass, "one");
        (askpass, ticket)
    }

    fn another_run(askpass: &Askpass, token: &str) -> Ticket {
        lock(&askpass.state).runs.insert(
            token.into(),
            Run {
                destination: "dev".into(),
                until: Instant::now() + TICKET_LIFE,
                given: Vec::new(),
                other: false,
            },
        );
        Ticket(token.into())
    }

    fn says(askpass: &Askpass, ticket: &Ticket, question: &str) -> Option<String> {
        answer(&askpass.state, &ticket.0, question).map(|p| p.to_string())
    }

    #[test]
    fn only_password_questions_name_someone() {
        for (question, who) in [
            ("deb@dev's password: ", Some("deb@dev")),
            ("(deb@dev) Password: ", Some("deb@dev")),
            ("(deb@dev) Password for deb@box:", Some("deb@dev")),
            ("(deb@dev) Verification code: ", None),
            ("(deb@dev) One-time password: ", None),
            // The host's own words never pass for another host's question.
            ("(u@jump) deb@dev's password: ", Some("u@jump")),
            ("Enter passphrase for key '/home/deb/.ssh/id_ed25519': ", None),
            ("Enter deb@dev's new password: ", None),
            (
                "The authenticity of host 'dev' can't be established. Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
                None,
            ),
            ("Password: ", None),
            ("", None),
        ] {
            assert_eq!(asked_for(question), who, "{question:?}");
        }
    }

    /// As OpenSSH 10.0 asks, after the helper made it one line.
    const NEW_HOST: &str = "The authenticity of host '[127.0.0.1]:22922 ([127.0.0.1]:22922)' can't be established. ED25519 key fingerprint is SHA256:xvZrVJicM5d0fZdSNwbDzd+ztdQv0/X80Ex1wZ8TcRI. This key is not known by any other names. Are you sure you want to continue connecting (yes/no/[fingerprint])? ";

    #[test]
    fn a_new_key_is_trusted_by_its_fingerprint_once_the_user_says_so() {
        let (askpass, run) = with_run();
        assert_eq!(says(&askpass, &run, NEW_HOST), None);
        let key = askpass.take_new_key("dev").unwrap();
        assert_eq!(key.host, "[127.0.0.1]:22922 ([127.0.0.1]:22922)");
        assert_eq!(key.kind, "ED25519");
        assert_eq!(askpass.take_new_key("dev"), None, "told once");

        askpass.trust("dev", key.clone());
        assert_eq!(
            says(&askpass, &run, NEW_HOST),
            Some(key.fingerprint.clone())
        );
        // Another key than the one shown, or the same on the way elsewhere, is asked about.
        let other = NEW_HOST.replace("xvZr", "AAAA");
        assert_eq!(says(&askpass, &run, &other), None);
        assert_ne!(askpass.take_new_key("dev").unwrap(), key);
        askpass.forget("dev");
        assert_eq!(says(&askpass, &run, NEW_HOST), None);

        // As OpenSSH 10.2 asks: the same key.
        let newer = NEW_HOST
            .replace("fingerprint is ", "fingerprint is: ")
            .replace("TcRI. ", "TcRI ");
        assert_ne!(newer, NEW_HOST);
        assert_eq!(new_key(&newer), Some(key));

        // What ssh says when the answer was not the key's fingerprint, and a host's own prompt.
        for question in [
            "Please type 'yes', 'no' or the fingerprint: ".to_string(),
            format!("(deb@dev) {NEW_HOST}"),
        ] {
            assert_eq!(new_key(&question), None, "{question}");
        }
    }

    #[test]
    fn versions_are_read() {
        assert_eq!(version("OpenSSH_10.0p2 Debian-7, OpenSSL"), Some((10, 0)));
        assert_eq!(version("OpenSSH_for_Windows_9.5p1, LibreSSL"), Some((9, 5)));
        assert_eq!(version("OpenSSH_8.3p1"), Some((8, 3)));
        assert_eq!(version("Dropbear v2022.83"), None);
    }

    #[test]
    fn a_password_is_wanted_then_given_once() {
        let (askpass, run) = with_run();
        let question = "deb@dev's password: ";
        assert_eq!(says(&askpass, &run, question), None);
        askpass.done(run, true);
        let wanted = askpass.take_wanted("dev").unwrap();
        assert_eq!((wanted.who.as_str(), wanted.wrong), ("deb@dev", false));
        assert_eq!(askpass.take_wanted("dev"), None, "told once");

        askpass.set("dev", "deb@dev", secret("s3cret"));
        let run = another_run(&askpass, "two");
        assert_eq!(says(&askpass, &run, question).as_deref(), Some("s3cret"));
        assert_eq!(says(&askpass, &run, question), None, "once per run");
        askpass.done(run, false);
        assert_eq!(askpass.take_wanted("dev"), None);
        assert_eq!(says(&askpass, &Ticket("two".into()), question), None);
        assert_eq!(says(&askpass, &Ticket("made up".into()), question), None);
    }

    #[test]
    fn a_refused_password_is_forgotten_and_wanted_again() {
        let (askpass, run) = with_run();
        askpass.set("dev", "deb@dev", secret("wrong"));
        assert!(says(&askpass, &run, "deb@dev's password: ").is_some());
        askpass.done(run, true);
        assert!(askpass.take_wanted("dev").unwrap().wrong);
        let run = another_run(&askpass, "two");
        assert_eq!(says(&askpass, &run, "deb@dev's password: "), None);
    }

    #[test]
    fn a_jump_host_gets_its_own_password_only() {
        let (askpass, run) = with_run();
        askpass.set("dev", "deb@dev", secret("inner"));
        assert_eq!(says(&askpass, &run, "u@jump's password: "), None);
        assert_eq!(says(&askpass, &run, "(u@jump) deb@dev's password: "), None);
        askpass.done(run, true);
        assert_eq!(askpass.take_wanted("dev").unwrap().who, "u@jump");

        // The jump host's is right, and the host behind it asks next: it is kept.
        let (askpass, run) = with_run();
        askpass.set("dev", "u@jump", secret("outer"));
        assert!(says(&askpass, &run, "u@jump's password: ").is_some());
        assert_eq!(says(&askpass, &run, "deb@dev's password: "), None);
        askpass.done(run, true);
        let wanted = askpass.take_wanted("dev").unwrap();
        assert_eq!((wanted.who.as_str(), wanted.wrong), ("deb@dev", false));
        let run = another_run(&askpass, "two");
        assert!(says(&askpass, &run, "u@jump's password: ").is_some());
    }

    #[test]
    fn a_host_that_also_wants_a_code_is_not_asked_about_again() {
        let (askpass, run) = with_run();
        askpass.set("dev", "deb@dev", secret("right"));
        assert!(says(&askpass, &run, "(deb@dev) Password: ").is_some());
        assert_eq!(says(&askpass, &run, "(deb@dev) Verification code: "), None);
        askpass.done(run, true);
        assert_eq!(askpass.take_wanted("dev"), None);
    }

    #[test]
    fn the_helper_is_answered_over_the_loopback_port() {
        let (askpass, _run) = with_run();
        askpass.set("dev", "deb@dev", secret("pässword with spaces"));
        let port = serve(Arc::clone(&askpass.state)).unwrap();
        let said = |token: &str| ask(&format!("{port} {token}"), "deb@dev's password: ").unwrap();
        assert_eq!(said("other"), None);
        assert_eq!(
            said("one").as_deref().map(String::as_str),
            Some("pässword with spaces")
        );
        assert!(!format!("{askpass:?}").contains("word"));
    }

    #[test]
    fn forgetting_is_per_destination() {
        let (askpass, run) = with_run();
        askpass.set("dev", "deb@dev", secret("a"));
        askpass.forget("other");
        assert!(says(&askpass, &run, "deb@dev's password: ").is_some());
        askpass.forget("dev");
        let run = another_run(&askpass, "two");
        assert_eq!(says(&askpass, &run, "deb@dev's password: "), None);
    }
}

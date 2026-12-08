//! What `ssh` asks while logging in: passwords, passphrases of keys, one-time codes, and whether to
//! trust the key of a host not seen before. It asks a helper program
//! (`SSH_ASKPASS`), and robotou is that helper: started by `ssh`, it asks the robotou that started
//! `ssh` over a loopback connection, named by a token made for that one run.
//!
//! - Passwords are in memory only: never on disk, a command line or in an environment.
//! - Each belongs to a destination and to the `user@host` that `ssh` names when it asks, so a jump
//!   host is never given the password of the host behind it.
//! - A new host's key is trusted only once the user has seen its fingerprint and said so. The answer
//!   is that fingerprint, never `yes`, so `ssh` itself refuses any other key. A changed key is never
//!   asked about: `ssh` refuses it.
//! - A password is given once per run, and forgotten when the host refuses it.
//! - A passphrase belongs to a destination and a key file, and is forgotten when it does not open the
//!   key. An empty one means: go on without that key.
//! - A one-time code cannot be kept for a later run, so the run that asks waits for the user, and
//!   only runs the user is waiting for may ask ([`may_ask`]).
//! - Anything else is refused, as `BatchMode` does.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

/// Tells the helper where to ask: `<port> <token>`.
const ENV: &str = "ROBOTOU_ASKPASS";
/// How long a run may ask: logging in takes less.
const TICKET_LIFE: Duration = Duration::from_secs(120);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a run waits for a code; hosts commonly give a login two minutes.
const CODE_WAIT: Duration = Duration::from_secs(110);
/// The longest question read.
const MAX_QUESTION: u64 = 4096;

/// A password or passphrase `ssh` asked for and robotou does not have.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wanted {
    /// `user@host`, as `ssh` names it, or the key's file.
    pub who: String,
    /// The one given before was refused.
    pub wrong: bool,
    /// It is the passphrase of the key `who`.
    pub passphrase: bool,
    /// A code was given with the refused password, and may have been what was wrong.
    pub with_code: bool,
}

/// A one-time code (or another answer of the moment) that a run of `ssh` waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeAsked {
    /// The run, for [`Askpass::give_code`].
    id: String,
    /// `user@host`, as `ssh` names it.
    pub who: String,
    /// The host's own words.
    pub prompt: String,
}

thread_local! {
    static MAY_ASK: Cell<bool> = const { Cell::new(false) };
}

/// Runs `work`, which the user is waiting for: the `ssh` runs this thread starts in it may ask for a
/// one-time code. Never for the thread that shows the question.
pub fn may_ask<T>(work: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            MAY_ASK.set(self.0);
        }
    }
    let _restore = Restore(MAY_ASK.replace(true));
    work()
}

/// Whether work started on this thread may ask for a one-time code.
pub(crate) fn may_ask_now() -> bool {
    MAY_ASK.get()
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunEnd {
    Succeeded,
    Refused,
    Failed,
}

struct Run {
    destination: String,
    until: Instant,
    /// Whose passwords were given, in order.
    given: Vec<String>,
    /// The keys whose passphrase was given.
    unlocked: Vec<String>,
    /// A key's passphrase is wanted: that comes before a password asked for after it.
    locked: bool,
    /// Something other than a password was asked after one was given, and not answered.
    other: bool,
    /// A code was given.
    code: bool,
    /// The user is waiting for this run, and can be asked for a code.
    may_ask: bool,
    /// A run that may not ask had a question robotou could not answer.
    declined: bool,
}

impl Run {
    fn new(destination: &str) -> Run {
        Run {
            destination: destination.into(),
            until: Instant::now() + TICKET_LIFE,
            given: Vec::new(),
            unlocked: Vec::new(),
            locked: false,
            other: false,
            code: false,
            may_ask: MAY_ASK.get(),
            declined: false,
        }
    }
}

#[derive(Default)]
struct State {
    /// By destination and `user@host`.
    passwords: HashMap<(String, String), Zeroizing<String>>,
    /// By destination and key file; an empty one is for a key to go on without.
    passphrases: HashMap<(String, String), Zeroizing<String>>,
    runs: HashMap<String, Run>,
    /// By destination.
    wanted: HashMap<String, Wanted>,
    /// The key `ssh` asked about and the user has not trusted, by destination.
    new_keys: HashMap<String, NewKey>,
    /// Keys the user trusted, by destination. `ssh` adds them to `known_hosts`; when it cannot, it
    /// asks again.
    trusted: HashSet<(String, NewKey)>,
    /// Codes waited for, by the run's token. One taken out unanswered is refused.
    codes: HashMap<String, (CodeAsked, Sender<Zeroizing<String>>)>,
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

    /// Keeps the passphrase of the key file `key` on the way to `destination`; an empty one goes on
    /// without that key.
    pub fn set_passphrase(&self, destination: &str, key: &str, passphrase: Zeroizing<String>) {
        lock(&self.state)
            .passphrases
            .insert((destination.into(), key.into()), passphrase);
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
        state.passphrases.retain(|(d, _), _| d != destination);
        state.wanted.remove(destination);
        state.new_keys.remove(destination);
        state.trusted.retain(|(d, _)| d != destination);
        let State { codes, runs, .. } = &mut *state;
        codes.retain(|token, _| {
            runs.get(token)
                .is_some_and(|r| r.destination != destination)
        });
    }

    /// The code a run to `destination` waits for now.
    pub fn code_asked(&self, destination: &str) -> Option<CodeAsked> {
        let state = lock(&self.state);
        state
            .codes
            .iter()
            .find(|(token, _)| {
                let run = state.runs.get(*token);
                run.is_some_and(|run| run.destination == destination)
            })
            .map(|(_, (asked, _))| asked.clone())
    }

    /// Whether the run that asked still waits.
    pub fn is_waiting(&self, asked: &CodeAsked) -> bool {
        lock(&self.state).codes.contains_key(&asked.id)
    }

    /// Answers `asked`; `None` refuses. The code goes to that run only and is not kept.
    pub fn give_code(&self, asked: &CodeAsked, code: Option<Zeroizing<String>>) {
        let mut state = lock(&self.state);
        let Some((_, waiting)) = state.codes.remove(&asked.id) else {
            return;
        };
        let Some(run) = state.runs.get_mut(&asked.id) else {
            return;
        };
        run.until = Instant::now() + TICKET_LIFE;
        match code {
            Some(code) => {
                run.code = true;
                let _ = waiting.send(code);
            }
            None => run.other = true,
        }
    }

    /// Lets a run to `destination` ask for a code, as `ssh` does; for tests. The code arrives at
    /// the receiver.
    #[doc(hidden)]
    pub fn ask_code(&self, destination: &str, question: &str) -> Receiver<Zeroizing<String>> {
        let token = format!("test {question}");
        let run = may_ask(|| Run::new(destination));
        lock(&self.state).runs.insert(token.clone(), run);
        wait_for_code(&self.state, &token, question).expect("a question for a code")
    }

    /// Whether the run of `ticket` waits for the user.
    pub(crate) fn waits(&self, ticket: &Ticket) -> bool {
        lock(&self.state).codes.contains_key(&ticket.0)
    }

    /// Whether a passphrase is kept for a key on the way to `destination`.
    pub(crate) fn has_passphrase(&self, destination: &str) -> bool {
        lock(&self.state)
            .passphrases
            .iter()
            .any(|((d, _), passphrase)| d == destination && !passphrase.is_empty())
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
        state.runs.insert(token.clone(), Run::new(destination));
        command
            .env("SSH_ASKPASS", &self.helper)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env(ENV, format!("{port} {token}"));
        Some(Ticket(token))
    }

    /// The run is over. A refused login forgets the password given last; a successful one clears
    /// a passphrase question that another method made unnecessary. Returns whether a run that may
    /// not ask had a question robotou could not answer.
    pub(crate) fn done(&self, ticket: Ticket, end: RunEnd) -> bool {
        let mut state = lock(&self.state);
        state.codes.remove(&ticket.0);
        let Some(mut run) = state.runs.remove(&ticket.0) else {
            return false;
        };
        let declined = run.declined;
        // Another key or a password did it: the locked key is not needed.
        if run.locked && end == RunEnd::Succeeded {
            state.wanted.remove(&run.destination);
        }
        let Some(who) = run.given.pop().filter(|_| end == RunEnd::Refused) else {
            return declined;
        };
        // Another password on the way was asked for after it, so this one was right.
        if !run.locked && state.wanted.contains_key(&run.destination) {
            return declined;
        }
        state
            .passwords
            .remove(&(run.destination.clone(), who.clone()));
        // Without the code the host also wants, asking for the password again would not help.
        if !run.other && !run.locked {
            let wanted = Wanted {
                who,
                wrong: true,
                with_code: run.code,
                ..Wanted::default()
            };
            state.wanted.insert(run.destination, wanted);
        }
        declined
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

/// The key file whose passphrase `question` asks for. A host's own prompt never passes for it.
fn locked_key(question: &str) -> Option<&str> {
    question
        .trim()
        .strip_prefix("Enter passphrase for key '")?
        .strip_suffix("':")
        .filter(|key| !key.is_empty())
}

/// Who asks for a code (or anything else that is not a password) and in what words: a prompt of the
/// host's, which `ssh` puts `(user@host) ` before.
fn code_question(question: &str) -> Option<(String, String)> {
    if asked_for(question).is_some() {
        return None;
    }
    let (who, prompt) = question.trim().strip_prefix('(')?.split_once(") ")?;
    let named = who.contains('@') && !who.contains(char::is_whitespace);
    // The host's words go to the screen.
    let prompt: String = prompt
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    named.then(|| (who.to_string(), prompt.trim().to_string()))
}

/// When `question` is for a code and the run `token` may ask: where the code will arrive.
fn wait_for_code(
    state: &Mutex<State>,
    token: &str,
    question: &str,
) -> Option<Receiver<Zeroizing<String>>> {
    let (who, prompt) = code_question(question)?;
    let mut state = lock(state);
    let now = Instant::now();
    let run = state.runs.get_mut(token)?;
    if !run.may_ask {
        run.declined = true;
        return None;
    }
    if run.until <= now {
        return None;
    }
    // Still this run's while it waits, and for what it asks next.
    run.until = now + CODE_WAIT + TICKET_LIFE;
    let (tx, rx) = channel();
    let asked = CodeAsked {
        id: token.to_string(),
        who,
        prompt,
    };
    state.codes.insert(token.to_string(), (asked, tx));
    Some(rx)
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
        passphrases,
        runs,
        wanted,
        new_keys,
        trusted,
        ..
    } = &mut *state;
    let run = runs
        .get_mut(token)
        .filter(|run| run.until > Instant::now())?;
    if let Some(key) = new_key(question) {
        let asked = (run.destination.clone(), key);
        if trusted.contains(&asked) {
            return Some(Zeroizing::new(asked.1.fingerprint));
        }
        run.declined |= !run.may_ask;
        new_keys.insert(asked.0, asked.1);
        return None;
    }
    if let Some(key) = locked_key(question) {
        let place = (run.destination.clone(), key.to_string());
        // `ssh` asks again when the passphrase did not open the key.
        let wrong = run.unlocked.iter().any(|k| k == key);
        if wrong {
            passphrases.remove(&place);
        }
        return match passphrases.get(&place) {
            Some(skip) if skip.is_empty() => None,
            Some(passphrase) => {
                run.unlocked.push(place.1);
                Some(passphrase.clone())
            }
            None => {
                run.declined |= !run.may_ask;
                // The first one is asked about first.
                if !run.locked {
                    run.locked = true;
                    let wanted_key = Wanted {
                        who: place.1,
                        wrong,
                        passphrase: true,
                        ..Wanted::default()
                    };
                    wanted.insert(place.0, wanted_key);
                }
                None
            }
        };
    }
    let Some(who) = asked_for(question) else {
        run.declined |= !run.may_ask;
        run.other |= !run.given.is_empty();
        return None;
    };
    if run.given.iter().any(|given| given == who) {
        run.declined |= !run.may_ask;
        return None;
    }
    match passwords.get(&(run.destination.clone(), who.to_string())) {
        Some(password) => {
            run.given.push(who.to_string());
            if !run.locked {
                wanted.remove(&run.destination);
            }
            Some(password.clone())
        }
        None => {
            run.declined |= !run.may_ask;
            if !run.locked {
                let password = Wanted {
                    who: who.to_string(),
                    ..Wanted::default()
                };
                wanted.insert(run.destination.clone(), password);
            }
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
    let token = token.trim();
    let said = match wait_for_code(state, token, &question) {
        Some(code) => {
            let code = code.recv_timeout(CODE_WAIT).ok();
            if code.is_none() {
                lock(state).codes.remove(token);
            }
            code
        }
        None => answer(state, token, &question),
    };
    if let Some(password) = said {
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
    stream.set_read_timeout(Some(CODE_WAIT + IO_TIMEOUT))?;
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
        lock(&askpass.state)
            .runs
            .insert(token.into(), Run::new("dev"));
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
        askpass.done(run, RunEnd::Refused);
        let wanted = askpass.take_wanted("dev").unwrap();
        assert_eq!((wanted.who.as_str(), wanted.wrong), ("deb@dev", false));
        assert_eq!(askpass.take_wanted("dev"), None, "told once");

        askpass.set("dev", "deb@dev", secret("s3cret"));
        let run = another_run(&askpass, "two");
        assert_eq!(says(&askpass, &run, question).as_deref(), Some("s3cret"));
        assert_eq!(says(&askpass, &run, question), None, "once per run");
        askpass.done(run, RunEnd::Succeeded);
        assert_eq!(askpass.take_wanted("dev"), None);
        assert_eq!(says(&askpass, &Ticket("two".into()), question), None);
        assert_eq!(says(&askpass, &Ticket("made up".into()), question), None);
    }

    #[test]
    fn a_refused_password_is_forgotten_and_wanted_again() {
        let (askpass, run) = with_run();
        askpass.set("dev", "deb@dev", secret("wrong"));
        assert!(says(&askpass, &run, "deb@dev's password: ").is_some());
        askpass.done(run, RunEnd::Refused);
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
        askpass.done(run, RunEnd::Refused);
        assert_eq!(askpass.take_wanted("dev").unwrap().who, "u@jump");

        // The jump host's is right, and the host behind it asks next: it is kept.
        let (askpass, run) = with_run();
        askpass.set("dev", "u@jump", secret("outer"));
        assert!(says(&askpass, &run, "u@jump's password: ").is_some());
        assert_eq!(says(&askpass, &run, "deb@dev's password: "), None);
        askpass.done(run, RunEnd::Refused);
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
        askpass.done(run, RunEnd::Refused);
        assert_eq!(askpass.take_wanted("dev"), None);
    }

    const LOCKED: &str = "Enter passphrase for key '/home/deb/.ssh/id_ed25519': ";
    const CODE: &str = "(deb@dev) Verification code: ";

    #[test]
    fn a_passphrase_is_wanted_before_a_password_and_forgotten_when_wrong() {
        let (askpass, run) = with_run();
        let key = "/home/deb/.ssh/id_ed25519";
        assert_eq!(says(&askpass, &run, LOCKED), None);
        assert_eq!(says(&askpass, &run, "deb@dev's password: "), None);
        askpass.done(run, RunEnd::Refused);
        let wanted = askpass.take_wanted("dev").unwrap();
        assert!(wanted.passphrase && !wanted.wrong);
        assert_eq!(wanted.who, key);

        // `ssh` asks a second time: it was wrong.
        askpass.set_passphrase("dev", key, secret("wrong"));
        assert!(askpass.has_passphrase("dev") && !askpass.has_passphrase("other"));
        let run = another_run(&askpass, "two");
        assert_eq!(says(&askpass, &run, LOCKED).as_deref(), Some("wrong"));
        assert_eq!(says(&askpass, &run, LOCKED), None);
        askpass.done(run, RunEnd::Refused);
        let wanted = askpass.take_wanted("dev").unwrap();
        assert!(wanted.passphrase && wanted.wrong);

        askpass.set_passphrase("dev", key, secret("right"));
        for token in ["three", "four"] {
            let run = another_run(&askpass, token);
            assert_eq!(says(&askpass, &run, LOCKED).as_deref(), Some("right"));
            askpass.done(run, RunEnd::Succeeded);
            assert_eq!(askpass.take_wanted("dev"), None);
        }

        // An empty one goes on without the key, to the password.
        askpass.set_passphrase("dev", key, secret(""));
        let run = another_run(&askpass, "five");
        assert_eq!(says(&askpass, &run, LOCKED), None);
        assert_eq!(says(&askpass, &run, "deb@dev's password: "), None);
        askpass.done(run, RunEnd::Refused);
        assert_eq!(askpass.take_wanted("dev").unwrap().who, "deb@dev");

        askpass.forget("dev");
        assert!(!askpass.has_passphrase("dev"));
        assert_eq!(locked_key(&format!("(deb@dev) {LOCKED}")), None);
    }

    #[test]
    fn a_key_left_locked_is_not_asked_about_when_the_login_works_without_it() {
        let (askpass, run) = with_run();
        askpass.set("dev", "deb@dev", secret("right"));
        assert_eq!(says(&askpass, &run, LOCKED), None);
        assert!(says(&askpass, &run, "deb@dev's password: ").is_some());
        askpass.done(run, RunEnd::Succeeded);
        assert_eq!(askpass.take_wanted("dev"), None);
    }

    #[test]
    fn a_code_is_waited_for_only_by_a_run_that_may_ask() {
        let (askpass, _run) = with_run();
        assert!(wait_for_code(&askpass.state, "one", CODE).is_none());
        assert!(may_ask(|| MAY_ASK.get()) && !MAY_ASK.get());

        let port = serve(Arc::clone(&askpass.state)).unwrap();
        let ticket = may_ask(|| another_run(&askpass, "two"));
        for question in [LOCKED, "(deb@dev) Password: ", "Verification code: "] {
            assert!(wait_for_code(&askpass.state, "two", question).is_none());
        }
        let helper = || thread::spawn(move || ask(&format!("{port} two"), CODE).unwrap());
        let asked = || loop {
            match askpass.code_asked("dev") {
                Some(asked) => break asked,
                None => thread::sleep(Duration::from_millis(5)),
            }
        };

        let said = helper();
        let code = asked();
        assert_eq!(
            (code.who.as_str(), code.prompt.as_str()),
            ("deb@dev", "Verification code:")
        );
        assert_eq!(askpass.code_asked("other"), None);
        assert!(askpass.waits(&ticket));
        askpass.give_code(&code, Some(secret("123456")));
        assert_eq!(said.join().unwrap().unwrap().as_str(), "123456");
        assert!(!askpass.waits(&ticket) && !askpass.is_waiting(&code));

        // Not kept: asked for again. Refusing, disconnecting and the end of the run all end it.
        let said = helper();
        askpass.give_code(&asked(), None);
        assert_eq!(said.join().unwrap(), None);
        let said = helper();
        asked();
        askpass.forget("dev");
        assert_eq!(said.join().unwrap(), None);
        let said = helper();
        asked();
        askpass.done(ticket, RunEnd::Succeeded);
        assert_eq!(said.join().unwrap(), None);
    }

    #[test]
    fn a_password_refused_with_a_code_is_asked_for_again() {
        let (askpass, _run) = with_run();
        askpass.set("dev", "deb@dev", secret("right"));
        let run = may_ask(|| another_run(&askpass, "two"));
        assert!(says(&askpass, &run, "(deb@dev) Password: ").is_some());
        let code = wait_for_code(&askpass.state, "two", CODE).unwrap();
        askpass.give_code(&askpass.code_asked("dev").unwrap(), Some(secret("1")));
        assert!(code.recv().is_ok());
        askpass.done(run, RunEnd::Refused);
        let wanted = askpass.take_wanted("dev").unwrap();
        assert!(wanted.wrong && wanted.with_code);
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

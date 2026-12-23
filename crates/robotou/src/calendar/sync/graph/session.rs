//! Interactive sessions are ephemeral. Persisting a grant requires separate
//! consent in the panel and an unlocked vault; never reuse mail credentials.
use super::*;
use robotou_core::config::THUNDERBIRD_MICROSOFT;
use std::io::{self, IsTerminal, Write as _};
use zeroize::Zeroizing;

const DEVICE: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/devicecode";
const TOKEN: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const SCOPE: &str = "https://graph.microsoft.com/Calendars.ReadWrite";
const READ_SCOPE: &str = "https://graph.microsoft.com/Calendars.Read";
const IDENTITY: &str = "https://graph.microsoft.com/v1.0/me/calendar?$select=id,owner";

fn choose_client(
    configured: Option<&str>,
    prompt: impl FnOnce() -> io::Result<String>,
) -> Result<Option<String>> {
    let input;
    let id = if let Some(id) = configured {
        id
    } else {
        input = prompt()?;
        let id = input.trim();
        if id.is_empty() {
            return Ok(None);
        }
        id
    };
    validated_id(id).map(Some)
}

fn validated_id(id: &str) -> Result<String> {
    let valid = id.len() == 36
        && id != "00000000-0000-0000-0000-000000000000"
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        });
    ensure!(
        valid,
        "{}",
        tr("Invalid Microsoft application (client) ID. No connection was made.")
    );
    Ok(id.to_owned())
}

/// Profile and distributor overrides keep their existing priority. To Do has
/// separate permissions and keeps its one-time prompt when no ID is configured.
fn sync_client(
    path: &Path,
    module: &str,
    build: Option<&str>,
    manual: Option<&str>,
) -> Result<Option<String>> {
    let saved = saved_client(path)?;
    let configured = saved
        .as_deref()
        .or(build)
        .or_else(|| (module == Calendar::ID).then_some(THUNDERBIRD_MICROSOFT));
    choose_client(configured, || Ok(manual.unwrap_or_default().to_owned()))
}

fn saved_client(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(None),
        Ok(text) => validated_id(text.trim()).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn set_client(path: &Path, input: &str) -> Result<()> {
    use robotou_core::session::{atomic_write, AtomicWrite};
    let id = if input == "clear" {
        String::new()
    } else {
        validated_id(input)?
    };
    atomic_write(path, id.as_bytes(), AtomicWrite::Replace)?;
    Ok(())
}

fn configure_client(path: &Path) -> Result<()> {
    eprintln!(
        "{}",
        tr("Use only a Microsoft app authorized for robotou. Do not enter a client secret.")
    );
    let input = prompt(tr(
        "Default application ID (clear to reset, Enter to cancel):",
    ))?;
    let value = input.trim();
    if value.is_empty() {
        return Ok(());
    }
    set_client(path, value)?;
    eprintln!(
        "{}",
        if value == "clear" {
            tr("Profile default cleared.")
        } else {
            tr("Default application ID saved for this profile.")
        }
    );
    Ok(())
}

fn agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .build(),
    )
}

// Never surface transport errors containing an opaque URL, response or header.
fn response(
    reply: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    limit: u64,
) -> Result<Reply> {
    let mut reply = reply.map_err(|_| anyhow::anyhow!("Microsoft request failed"))?;
    let status = reply.status().as_u16();
    ensure!(!(300..400).contains(&status), "Microsoft redirect rejected");
    if status == 204 {
        return Ok((status, Value::Null));
    }
    let data = reply
        .body_mut()
        .with_config()
        .limit(limit)
        .read_json::<Value>()
        .map_err(|_| anyhow::anyhow!("invalid Microsoft response ({status})"))?;
    Ok((status, data))
}

fn microsoft(agent: &ureq::Agent, token: &str, r: Request) -> Result<Reply> {
    if r.method == "POST" && r.url.path().starts_with("/v1.0/me/todo/") {
        let wire = graph_request(token, r).context(tasks::NotSent)?;
        return post_task(agent, wire);
    }
    let delta = r.method == "GET"
        && (is_calendar_delta(&r.url)
            || (r.url.path().starts_with("/v1.0/me/todo/lists/")
                && r.url.path().ends_with("/tasks/delta")));
    let reply = agent.run(graph_request(token, r)?);
    // Graph can signal an expired delta with just 410 and a Location header.
    // Never follow that URL. The bound resource decides whether to rescan.
    if delta && reply.as_ref().is_ok_and(|res| res.status() == 410) {
        return Ok((410, Value::Null));
    }
    response(reply, 8 * 1024 * 1024)
}

// A reader lets us distinguish failure before the client even requested
// the JSON body from a lost response. Once read, delivery is uncertain.
fn post_task(agent: &ureq::Agent, wire: ureq::http::Request<Vec<u8>>) -> Result<Reply> {
    let (mut parts, bytes) = wire.into_parts();
    ensure!(!bytes.is_empty(), tasks::NotSent);
    parts.headers.insert("Content-Length", bytes.len().into());
    let mut body = io::Cursor::new(bytes);
    let req = ureq::http::Request::from_parts(parts, ureq::SendBody::from_reader(&mut body));
    let reply = agent.run(req);
    match &reply {
        Err(_) if body.position() == 0 => anyhow::bail!(tasks::NotSent),
        // A rejection need not contain a parseable JSON error body.
        Ok(res) if tasks::rejected(res.status().as_u16()) => {
            return Ok((res.status().as_u16(), Value::Null))
        }
        _ => {}
    }
    response(reply, 8 * 1024 * 1024)
}

fn graph_request(token: &str, r: Request) -> Result<ureq::http::Request<Vec<u8>>> {
    ensure!(
        r.url.origin().ascii_serialization() == "https://graph.microsoft.com"
            && r.url.username().is_empty()
            && r.url.password().is_none()
            && r.url.path().starts_with("/v1.0/me/"),
        "invalid Graph target"
    );
    let mut auth = ureq::http::HeaderValue::from_str(&Zeroizing::new(format!("Bearer {token}")))
        .map_err(|_| anyhow::anyhow!("invalid authorization"))?;
    auth.set_sensitive(true);
    let mut request = ureq::http::Request::builder()
        .method(r.method)
        .uri(r.url.as_str())
        .header("Authorization", auth)
        .header("Accept", "application/json")
        .header("Prefer", r.prefer);
    if let Some(tag) = r.if_match {
        validate_etag(&tag)?;
        request = request.header("If-Match", tag);
    }
    let body = if r.body.is_null() {
        Vec::new()
    } else {
        request = request.header("Content-Type", "application/json");
        serde_json::to_vec(&r.body)?
    };
    request
        .body(body)
        .map_err(|_| anyhow::anyhow!("invalid Graph request"))
}

struct Tokens {
    access: Zeroizing<String>,
    refresh: Option<Zeroizing<String>>,
}

fn tokens(scope: &str, mut data: Value) -> Result<Tokens> {
    ensure!(
        data["token_type"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("bearer")),
        "unexpected Microsoft token type"
    );
    ensure!(
        required(&data, "scope")?
            .split_ascii_whitespace()
            .any(|s| s.eq_ignore_ascii_case(scope)
                || s.eq_ignore_ascii_case(scope.rsplit('/').next().unwrap_or(scope))),
        "calendar permission not granted"
    );
    if let Value::String(token) = data["access_token"].take() {
        ensure!(!token.is_empty(), "empty Microsoft authorization");
        let refresh = match data["refresh_token"].take() {
            Value::String(v) if !v.is_empty() => Some(Zeroizing::new(v)),
            _ => None,
        };
        return Ok(Tokens {
            access: Zeroizing::new(token),
            refresh,
        });
    }

    anyhow::bail!("missing Microsoft authorization")
}

fn poll(
    scope: &str,
    mut interval: u64,
    lifetime: u64,
    mut wait: impl FnMut(u64) -> bool,
    mut post: impl FnMut() -> Result<Reply>,
) -> Result<Tokens> {
    let mut remaining = lifetime.min(1800);
    interval = interval.max(5);
    while interval < remaining && wait(interval) {
        remaining -= interval;
        let (status, data) = post()?;
        if status == 200 {
            return tokens(scope, data);
        }
        match (status, data["error"].as_str()) {
            (400, Some("authorization_pending")) => {}
            (400, Some("slow_down")) => interval += 5,
            _ => anyhow::bail!("{}", tr("Microsoft sign-in was declined or expired")),
        }
    }
    anyhow::bail!("{}", tr("Microsoft sign-in was declined or expired"))
}

mod automatic;
mod tasks;
pub(crate) use automatic::{calendar_direction, scheduled, todo_summary};
mod panel;
pub(crate) use panel::SyncPanel;

trait Dialog {
    fn active(&self) -> bool {
        true
    }
    fn challenge(&self, message: String) -> Result<()>;
    fn ask(&self, message: String) -> Result<bool>;
    fn conflict(&self, message: String) -> Result<bool> {
        self.ask(message)
    }
    fn finish(&self, message: String) -> Result<()>;
    fn enrolled(&self, message: String) -> Result<()> {
        self.finish(message)
    }
}

struct Terminal;
impl Dialog for Terminal {
    fn challenge(&self, message: String) -> Result<()> {
        eprintln!("{message}");
        Ok(())
    }
    fn ask(&self, message: String) -> Result<bool> {
        confirm(&message)
    }
    fn finish(&self, message: String) -> Result<()> {
        eprintln!("{message}\n{}", tr("Press r in Calendar to refresh."));
        Ok(())
    }
}

fn sign_in_message(client: &str, prompt: &str) -> String {
    let mut message = String::new();
    if client.eq_ignore_ascii_case(THUNDERBIRD_MICROSOFT) {
        message.push_str(tr("robotou uses Thunderbird's public application ID. Microsoft may show Mozilla Thunderbird. Review the requested permissions."));
        message.push('\n');
    }
    message.push_str(tr(
        "Open this page and enter the code. Check the application and account before accepting:",
    ));
    format!("{message}\nhttps://microsoft.com/devicelogin\n{prompt}")
}

fn authorize(
    agent: &ureq::Agent,
    client: &str,
    scope: &str,
    offline: bool,
    ui: &dyn Dialog,
) -> Result<Tokens> {
    let requested = if offline {
        format!("{scope} offline_access")
    } else {
        scope.to_owned()
    };
    let (status, mut challenge) = response(
        agent
            .post(DEVICE)
            .send_form([("client_id", client), ("scope", requested.as_str())]),
        65536,
    )?;
    ensure!(
        status == 200,
        "Microsoft device authorization unavailable ({status})"
    );
    let lifetime = challenge["expires_in"]
        .as_u64()
        .context("missing sign-in expiry")?
        .min(1800);
    let interval = challenge["interval"].as_u64().unwrap_or(5);
    let Value::String(code) = challenge["device_code"].take() else {
        anyhow::bail!("missing device authorization")
    };
    let code = Zeroizing::new(code);
    let prompt = required(&challenge, "user_code")?;
    ensure!(
        prompt.len() <= 32
            && prompt
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid sign-in challenge"
    );
    ui.challenge(sign_in_message(client, prompt))?;
    let deadline = Instant::now() + Duration::from_secs(lifetime);
    poll(
        scope,
        interval,
        lifetime,
        |delay| {
            for _ in 0..delay {
                if !ui.active() {
                    return false;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            ui.active() && Instant::now() < deadline
        },
        || {
            response(
                agent.post(TOKEN).send_form([
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("client_id", client),
                    ("device_code", code.as_str()),
                ]),
                65536,
            )
        },
    )
}

fn prompt(label: &str) -> io::Result<String> {
    eprint!("{label} ");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line)
}

fn confirm(label: &str) -> Result<bool> {
    Ok(prompt(&format!("{label} [y/N]"))?
        .trim()
        .eq_ignore_ascii_case("y"))
}

fn conflict_message(local: Option<&str>, remote: Option<&str>) -> String {
    let action = match (local, remote) {
        (Some(_), Some(_)) => {
            "Keep the local version private and track the Outlook version separately?"
        }
        (Some(_), None) => "Keep the local event private without recreating it in Outlook?",
        (None, Some(_)) => "Restore the Outlook event locally and resume sync?",
        (None, None) => "Clear the conflict for this deleted event?",
    };
    let deleted = tr("(deleted)");
    format!(
        "{}\nrobotou: {}\nOutlook: {}\n{}\n{}",
        tr("Calendar conflict"),
        local.unwrap_or(deleted),
        remote.unwrap_or(deleted),
        tr("Outlook stays unchanged. Choose No to decide later."),
        tr(action)
    )
}

fn review(ui: &dyn Dialog, write: &Write, base: &str) -> Result<bool> {
    let mut message = String::new();
    if !base.is_empty() {
        message.push_str(&format!("Outlook: {base}\n"));
    }
    let (label, spec) = match write {
        Write::Create { spec, .. } => (tr("Create this event in Outlook?"), Some(spec)),
        Write::Update { spec, .. } => (tr("Update this event in Outlook?"), Some(spec)),
        Write::Delete { .. } => (tr("Delete this event or entire series from Outlook?"), None),
    };
    if let Some(spec) = spec {
        message.push_str(&format!("robotou: {spec}\n"));
    }
    message.push_str(label);
    ui.ask(message)
}

// Count Graph acknowledgements, not selected records. A task and its
// checklist can use multiple requests. Reads and failed writes do not count.
#[derive(Default)]
struct CloudWrites(std::cell::Cell<u32>);

impl CloudWrites {
    fn record(&self, method: &str, status: u16) {
        if matches!(method, "POST" | "PATCH" | "DELETE") && matches!(status, 200 | 201 | 204) {
            self.0.set(self.0.get() + 1);
        }
    }
    fn count(&self) -> u32 {
        self.0.get()
    }
}

fn primary_calendar(
    mut transport: impl FnMut(Request) -> Result<Reply>,
) -> Result<(String, String)> {
    let (status, identity) = transport(Request {
        method: "GET",
        url: Url::parse(IDENTITY)?,
        if_match: None,
        prefer: PREFER,
        body: Value::Null,
    })?;
    ensure!(status == 200, "cannot identify primary calendar ({status})");
    Ok((
        required(&identity, "id")?.to_owned(),
        required(&identity["owner"], "address")?.to_owned(),
    ))
}

pub(crate) fn outlook_sync(command: Outlook) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "{}",
        tr("Outlook sync requires an interactive terminal")
    );
    let client_path = robotou_core::config::config_dir()
        .context("no profile directory")?
        .join("outlook-client-id");
    if command == Outlook::Client {
        return configure_client(&client_path);
    }
    crate::addons::configure(&crate::persist::user_config_text()).map_err(anyhow::Error::msg)?;
    ensure!(
        crate::addons::is_enabled(Calendar::ID),
        "{}",
        tr("Enable Calendar first (calendar.open)")
    );
    let root = crate::addons::registry()
        .lock()
        .map_err(|_| anyhow::anyhow!("calendar unavailable"))?
        .allocated_data_roots()
        .into_iter()
        .find(|r| r.addon.as_str() == Calendar::ID)
        .context("missing calendar store")?
        .path;
    let diagnostics = if command == Outlook::Diagnose {
        let db = Connection::open_with_flags(
            root.join("local.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .context(tr("No local Outlook sync history"))?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON")?;
        let bound: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='sync_scope')",
            [],
            |r| r.get(0),
        )?;
        ensure!(bound, "{}", tr("No local Outlook sync history"));
        if !report(&db)?
            || !confirm(tr(
                "Recheck skipped events with read-only Microsoft access?",
            ))?
        {
            return Ok(());
        }
        Some(db)
    } else {
        None
    };
    let client = sync_client(
        &client_path,
        Calendar::ID,
        option_env!("ROBOTOU_OUTLOOK_CLIENT_ID"),
        None,
    )?
    .context("missing Outlook application ID")?;
    if diagnostics.is_none() && !confirm(tr("Sign in to Microsoft for this sync only?"))? {
        return Ok(());
    }
    execute(&root, &client, diagnostics, &Terminal)
}

use crate::calendar::destination::local_events;

// Only an interactive, write-authorized session may enroll a private row.
// Freeze exactly the version shown, using the same durable outbox as new events.
fn offer_events(db: &Connection, peer: &mut impl Peer, ui: &dyn Dialog) -> Result<()> {
    let count = local_events(db)?;
    if count == 0
        || !ui.ask(format!(
            "{} ({count})",
            tr("Review local-only events for upload to Outlook?")
        ))?
    {
        return Ok(());
    }
    let ids = db
        .prepare(
            "SELECT id FROM events e WHERE NOT EXISTS(
                SELECT 1 FROM sync_link WHERE local_id=e.id) ORDER BY id",
        )?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (account, folder) = peer.scope();
    let scope = (account.to_owned(), folder.to_owned());
    let bound = (scope.0.as_str(), scope.1.as_str());
    for id in ids {
        let Some(spec) = db
            .query_row(
                "SELECT spec FROM events WHERE id=?1 AND NOT EXISTS(
                SELECT 1 FROM sync_link WHERE local_id=?1)",
                [id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        else {
            continue;
        };
        let question = tr("Create this event in Outlook and link future edits? Check for duplicates first. Saved sync settings will apply.");
        if encode(&spec).is_err() || !ui.ask(format!("robotou: {spec}\n{question}"))? {
            continue;
        }
        ensure!(ui.active() && peer.scope() == bound, "cancelled");
        let tx = db.unchecked_transaction()?;
        let generation = state(&tx, bound)?.1;
        let transaction = tx.query_row(
            "INSERT INTO sync_link(local_id,txid,sent)
             SELECT id,lower(hex(randomblob(16))),spec FROM events
             WHERE id=? AND spec=? RETURNING txid",
            params![id, spec],
            |r| r.get(0),
        )?;
        tx.commit()?;
        dispatch(
            db,
            peer,
            bound,
            generation,
            id,
            &Write::Create { transaction, spec },
        )?;
    }
    Ok(())
}

fn execute(
    root: &Path,
    client: &str,
    diagnostics: Option<Connection>,
    ui: &dyn Dialog,
) -> Result<()> {
    ensure!(ui.active(), "cancelled");
    let agent = agent();
    let scope = if diagnostics.is_some() {
        READ_SCOPE
    } else {
        SCOPE
    };
    let _lock = if diagnostics.is_none() {
        Some(automatic::lock(root)?)
    } else {
        None
    };
    let token = authorize(&agent, client, scope, false, ui)?.access;
    let writes = CloudWrites::default();
    let transport = |r: Request| {
        ensure!(ui.active(), "cancelled");
        ensure!(
            diagnostics.is_none() || r.method == "GET",
            "diagnostic session is read-only"
        );
        let method = r.method;
        let reply = microsoft(&agent, &token, r)?;
        writes.record(method, reply.0);
        ensure!(ui.active(), "cancelled");
        Ok(reply)
    };
    let (account, address) = primary_calendar(transport)?;
    let today = Utc::now().date_naive();
    let mut peer = Graph {
        account,
        start: today - Days::new(90),
        end: today + Days::new(366),
        transport,
    };
    if let Some(db) = &diagnostics {
        return peer.print_diagnosis(db);
    }
    let notice = tr("Import changes and verified removals. Existing private events stay local. Review each upload separately.");
    let question = tr("Sync this primary calendar with the current profile?");
    if !ui.ask(format!("Outlook: {address}\n{notice}\n{question}"))? {
        return Ok(());
    }
    ensure!(ui.active(), "cancelled");
    let db = crate::personal::open(root, Calendar::SCHEMA)?;
    let (account, calendar) = peer.scope();
    bind(&db, account, calendar)?;
    reviewed_run(&db, &mut peer, |write, base, _| review(ui, write, base))?;
    offer_events(&db, &mut peer, ui)?;
    resolve(&db, |local, remote| {
        ui.conflict(conflict_message(local, remote))
    })?;
    let (summary, _) = diagnostics::summary(&db)?;
    let (pending, conflicts): (i64, i64) = db.query_row(
        "SELECT count(*),(SELECT count(*) FROM sync_conflicts) FROM sync_link l
        LEFT JOIN events e ON e.id=l.local_id WHERE l.remote_id IS NULL OR e.spec IS NOT l.base",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    ui.finish(format!(
        "{}: {}\n{summary}\n{}: {pending}   {}: {conflicts}   {}: {}",
        tr("Successful cloud writes"),
        writes.count(),
        tr("Pending changes"),
        tr("Conflicts"),
        tr("Local only"),
        local_events(&db)?
    ))
}

#[cfg(test)]
mod tests;

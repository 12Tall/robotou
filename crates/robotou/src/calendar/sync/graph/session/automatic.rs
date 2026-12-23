//! Explicit per-module offline grants. The scheduler cannot bind a new account,
//! interact with a prompt, upgrade a grant, resolve conflicts or issue DELETE.
use super::*;
use crate::calendar::destination::Access;
use crate::sync_hub::{Outcome, PlannerReport};
use robotou_vault::{Keyring, SealKey};
use std::sync::atomic::{AtomicBool, Ordering};
use zeroize::Zeroize;
#[cfg(test)]
mod tests;

pub(super) const FILE: &str = "microsoft.grant";

// Display the saved direction only. This never starts sign-in, unlocks
// the vault or changes the authorization used by the worker.
pub(crate) fn calendar_direction(root: &Path) -> Access {
    direction(root, "calendar")
}

pub(crate) fn todo_summary(
    db: &Connection,
    root: &Path,
    cancelled: impl Fn() -> bool,
) -> Result<(Access, [usize; 4])> {
    let bound: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='todo_scope')",
        [],
        |r| r.get(0),
    )?;
    if !bound {
        let local: i64 = db.query_row(
            "SELECT count(*) FROM tasks t LEFT JOIN task_info i ON i.task_id=t.id WHERE i.parent_id IS NULL",
            [], |r| r.get(0))?;
        return Ok((Access::Setup, [0, 0, usize::try_from(local)?, 0]));
    }
    let counts = tasks::counts(db, cancelled)?;
    Ok((direction(root, "todo"), counts))
}

fn direction(root: &Path, module: &str) -> Access {
    if !root.join(FILE).is_file() {
        return Access::Manual;
    }
    let Some(unlocked) = Keyring::shared().get().0 else {
        return Access::Locked;
    };
    match Grant::load(root, module, &unlocked.key) {
        Ok(grant) if grant.upload => Access::TwoWay,
        Ok(_) => Access::Download,
        Err(_) => Access::Setup,
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Once,
    Enroll,
    Forget,
}

pub(super) fn lock(root: &Path) -> Result<std::fs::File> {
    let mut dir = std::fs::DirBuilder::new();
    dir.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.create(root)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(".sync.lock"))?;
    file.try_lock()
        .map_err(|_| anyhow::anyhow!("Another sync is running"))?;
    Ok(file)
}

fn scope(module: &str, upload: bool) -> &'static str {
    match (module, upload) {
        ("calendar", true) => SCOPE,
        ("calendar", false) => READ_SCOPE,
        ("todo", true) => "https://graph.microsoft.com/Tasks.ReadWrite",
        ("todo", false) => "https://graph.microsoft.com/Tasks.Read",
        _ => unreachable!(),
    }
}
fn allowed(upload: bool, method: &str) -> bool {
    method == "GET" || upload && matches!(method, "POST" | "PATCH")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Grant {
    root: PathBuf,
    module: String,
    client: String,
    account: String,
    upload: bool,
    refresh: String,
}
impl Drop for Grant {
    fn drop(&mut self) {
        self.refresh.zeroize()
    }
}
impl Grant {
    fn new(
        root: &Path,
        module: &str,
        client: &str,
        account: &str,
        upload: bool,
        refresh: String,
    ) -> Result<Self> {
        Ok(Self {
            root: root.canonicalize()?,
            module: module.into(),
            client: client.into(),
            account: account.into(),
            upload,
            refresh,
        })
    }
    fn load(root: &Path, module: &str, key: &SealKey) -> Result<Self> {
        let file = root.join(FILE);
        let meta = file.symlink_metadata()?;
        ensure!(meta.is_file() && meta.len() < 256 * 1024, "invalid grant");
        let plain = robotou_vault::ente::open_with_key(&std::fs::read_to_string(file)?, key)?;
        let grant: Self = serde_json::from_str(&plain)?;
        ensure!(
            grant.root == root.canonicalize()?
                && grant.module == module
                && !grant.refresh.is_empty()
                && !grant.account.is_empty(),
            "wrong sync binding"
        );
        validated_id(&grant.client)?;
        Ok(grant)
    }
    fn save(&self, root: &Path, key: &SealKey) -> Result<()> {
        use robotou_core::session::{atomic_write, AtomicWrite};
        let plain = Zeroizing::new(serde_json::to_vec(self)?);
        atomic_write(
            &root.join(FILE),
            key.seal(&plain).as_bytes(),
            AtomicWrite::Replace,
        )?;
        Ok(())
    }
    fn rotate(
        &mut self,
        root: &Path,
        key: &SealKey,
        refresh: Option<Zeroizing<String>>,
    ) -> Result<()> {
        if let Some(mut token) = refresh {
            std::mem::swap(&mut self.refresh, &mut token);
            self.save(root, key)?;
        }
        Ok(())
    }
}

fn identify(
    module: &str,
    transport: &mut impl FnMut(Request) -> Result<Reply>,
) -> Result<(String, String, tasks::Directory)> {
    if module == "todo" {
        tasks::discover(transport)
    } else {
        let (id, label) = primary_calendar(transport)?;
        Ok((id, label, tasks::Directory::new()))
    }
}

fn open_bound(root: &Path, module: &str, id: &str, enroll: bool) -> Result<Connection> {
    ensure!(
        enroll || root.join("local.sqlite3").is_file(),
        "binding unavailable"
    );
    let db = crate::personal::open(
        root,
        if module == "todo" {
            crate::todo::Tasks::SCHEMA
        } else {
            Calendar::SCHEMA
        },
    )?;
    if module == "todo" {
        tasks::bind_list(&db, id, enroll)?;
    } else if enroll {
        bind(&db, id, "primary")?;
    } else {
        state(&db, (id, "primary"))?;
    }
    Ok(db)
}

pub(super) fn interactive(
    root: &Path,
    module: &str,
    client: &str,
    action: Action,
    ui: &dyn Dialog,
) -> Result<()> {
    if action == Action::Once && module == "calendar" {
        return execute(root, client, None, ui);
    }
    let _lease = lock(root)?;
    if action == Action::Forget {
        if ui.ask(tr("Remove this module’s encrypted login? Local data and account binding stay. Revoke access separately at Microsoft.").into())? && ui.active(){
            match std::fs::remove_file(root.join(FILE)){
                Ok(())=>(),
                Err(e) if e.kind()==io::ErrorKind::NotFound=>(),
                Err(e)=>return Err(e.into()),
            }
            return ui.finish(tr("Saved authorization removed.").into())
        }
        return ui.finish(tr("Cancelled").into());
    }
    let offline = action == Action::Enroll;
    let ring = Keyring::shared();
    let generation = ring.generation();
    if offline && !ring.is_generation_unlocked(generation) {
        return ui.finish(tr("Unlock Mail or 2FA first").into());
    }
    let upload=!offline || ui.ask(tr("Automatic direction: Y = download and upload new or edited items without review, including pending changes. N = download only. Deletions require manual review. Esc cancels.").into())?;
    let scope = scope(module, upload);
    if offline && !ui.ask(format!("{}\n{scope} + offline_access\n{}",tr("Allow automatic access with this Microsoft app?"),tr("Save the app ID and renewable login encrypted in this profile. Sync runs only while unlocked.")))?{
        return ui.finish(tr("Cancelled").into())
    }
    let active = || ui.active() && (!offline || ring.is_generation_unlocked(generation));
    ensure!(active(), "cancelled");
    let agent = agent();
    let mut login = authorize(&agent, client, scope, offline, ui)?;
    let writes = CloudWrites::default();
    let mut transport = |r: Request| {
        ensure!(active() && (!offline || r.method == "GET"), tasks::NotSent);
        let method = r.method;
        let reply = microsoft(&agent, &login.access, r)?;
        writes.record(method, reply.0);
        ensure!(active(), "cancelled");
        Ok(reply)
    };
    let (id, label, lists) = identify(module, &mut transport)?;
    let description = if module == "todo" {
        tr("Link this default task list? Existing private tasks stay local. New ungrouped tasks can sync.")
    } else {
        tr("Link this primary calendar? Existing events stay local until individually approved.")
    };
    let direction = if !offline {
        tr("Review uploads individually")
    } else if upload {
        tr("Automatic uploads enabled · no automatic cloud deletes")
    } else {
        tr("Download only")
    };
    if !ui.ask(format!("{}\n{description}\n{direction}", label))? {
        return ui.finish(tr("Cancelled").into());
    }
    ensure!(active(), "cancelled");
    let db = open_bound(root, module, &id, true)?;
    if module == "todo" {
        tasks::choose(&db, &lists, ui)?;
        ensure!(active(), "cancelled");
    }
    if offline {
        let mut refresh = login.refresh.take().context("missing offline grant")?;
        let grant = Grant::new(
            root,
            module,
            client,
            &id,
            upload,
            std::mem::take(&mut *refresh),
        )?;
        let (key, current) = ring.get();
        ensure!(generation == current && active(), "locked");
        grant.save(root, &key.context("locked")?.key)?;
        return after_enrollment(ui, direction, || {
            run_bound(&db, &grant, &lists, active, |r| {
                microsoft(&agent, &login.access, r)
            })
        });
    }
    let mut pending = tasks::sync_bound(&db, &id, &lists, &mut transport, true, Some(ui))?;
    pending |= tasks::offer_tasks(&db, &id, &mut transport, ui)?;
    let local = tasks::local_tasks(&db)?;
    ui.finish(
        Outcome::Planner(PlannerReport {
            writes: writes.count(),
            pending,
            local,
            ..Default::default()
        })
        .label(),
    )
}

fn after_enrollment(
    ui: &dyn Dialog,
    direction: &str,
    run: impl FnOnce() -> Result<Outcome>,
) -> Result<()> {
    let message = if ui.ask(format!(
        "{}\n{direction}\n{}",
        tr("Authorization saved."),
        tr("Sync now using these settings?")
    ))? {
        ensure!(ui.active(), "cancelled");
        run().unwrap_or(Outcome::Failed).label()
    } else {
        tr("No sync run. Press F5 to sync this module.").to_owned()
    };
    ui.enrolled(format!(
        "{}\n{message}\n{}",
        tr("Authorization saved."),
        tr("For periodic sync, select this module and enable the timer in Automatic sync.")
    ))
}

pub(crate) fn scheduled(module: &str, stop: &AtomicBool) -> Outcome {
    background(module, stop).unwrap_or(Outcome::Failed)
}

fn background(module: &str, stop: &AtomicBool) -> Result<Outcome> {
    let root = crate::addons::registry()
        .lock()
        .map_err(|_| anyhow::anyhow!("registry"))?
        .allocated_data_roots()
        .into_iter()
        .find(|r| r.addon.as_str() == module)
        .context("missing module")?
        .path;
    background_at(root, module, stop)
}

pub(super) fn background_at(root: PathBuf, module: &str, stop: &AtomicBool) -> Result<Outcome> {
    if !root.join(FILE).is_file() {
        return Ok(Outcome::Authorize);
    }
    let Ok(_lease) = lock(&root) else {
        return Ok(Outcome::Busy);
    };
    let ring = Keyring::shared();
    let (unlocked, generation) = ring.get();
    let Some(unlocked) = unlocked else {
        let paths = robotou_vault::registered_vaults(None);
        if paths.iter().any(|p| p.is_file()) {
            ring.recall(paths);
        }
        return Ok(Outcome::Locked);
    };
    let key = unlocked.key;
    drop(unlocked.passphrase);
    let active = || {
        !stop.load(Ordering::Acquire)
            && ring.is_generation_unlocked(generation)
            && crate::addons::is_enabled(module)
    };
    let Ok(mut grant) = Grant::load(&root, module, &key) else {
        return Ok(Outcome::Authorize);
    };
    let agent = agent();
    let renew = |grant: &Grant, permission: &str| {
        response(
            agent.post(TOKEN).send_form([
                ("grant_type", "refresh_token"),
                ("client_id", grant.client.as_str()),
                ("refresh_token", grant.refresh.as_str()),
                ("scope", permission),
            ]),
            65536,
        )
    };
    cycle(&root, &key, &mut grant, active, renew, |token, request| {
        microsoft(&agent, token, request)
    })
}

fn cycle(
    root: &Path,
    key: &SealKey,
    grant: &mut Grant,
    active: impl Fn() -> bool,
    renew: impl FnOnce(&Grant, &str) -> Result<Reply>,
    mut exchange: impl FnMut(&str, Request) -> Result<Reply>,
) -> Result<Outcome> {
    let module = grant.module.clone();
    let module = module.as_str();
    let db = open_bound(root, module, &grant.account, false)?;
    let upload = grant.upload;
    let permission = scope(module, upload);
    ensure!(active(), "cancelled");
    let (status, reply) = renew(grant, permission)?;
    if matches!(status, 400 | 401 | 403) {
        return Ok(Outcome::Authorize);
    }
    ensure!(status == 200 && active(), "authorization failed");
    let Ok(login) = tokens(permission, reply) else {
        return Ok(Outcome::Authorize);
    };
    let mut transport = |r: Request| {
        ensure!(active() && r.method == "GET", tasks::NotSent);
        let result = exchange(&login.access, r)?;
        ensure!(active(), "cancelled");
        Ok(result)
    };
    let (account, _, lists) = identify(module, &mut transport)?;
    ensure!(grant.account == account, "account changed");
    grant.rotate(root, key, login.refresh)?;
    run_bound(&db, grant, &lists, active, |r| exchange(&login.access, r))
}

fn run_bound(
    db: &Connection,
    grant: &Grant,
    lists: &tasks::Directory,
    active: impl Fn() -> bool,
    mut exchange: impl FnMut(Request) -> Result<Reply>,
) -> Result<Outcome> {
    let upload = grant.upload;
    let writes = CloudWrites::default();
    let mut transport = |r: Request| {
        ensure!(active() && allowed(upload, r.method), tasks::NotSent);
        let method = r.method;
        let result = exchange(r)?;
        writes.record(method, result.0);
        ensure!(active(), "cancelled");
        Ok(result)
    };
    if grant.module == "todo" {
        let pending = tasks::sync_bound(db, &grant.account, lists, &mut transport, upload, None)?;
        return Ok(Outcome::Planner(PlannerReport {
            download_only: !upload,
            writes: writes.count(),
            pending,
            local: tasks::local_tasks(db)?,
            skipped: false,
        }));
    }
    let today = Utc::now().date_naive();
    let mut peer = Graph {
        account: grant.account.clone(),
        start: today - Days::new(90),
        end: today + Days::new(366),
        transport,
    };
    reviewed_run(db, &mut peer, |write, _, _| {
        Ok(grant.upload && active() && !matches!(write, Write::Delete { .. }))
    })?;
    let (pending, skipped) = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sync_conflicts) OR EXISTS(SELECT 1 FROM sync_link LEFT JOIN events ON id=local_id WHERE remote_id IS NULL OR spec IS NOT base), EXISTS(SELECT 1 FROM sync_unsupported)",
        [],|r|Ok((r.get(0)?,r.get(1)?)))?;
    Ok(Outcome::Planner(PlannerReport {
        download_only: !upload,
        writes: writes.count(),
        pending,
        local: local_events(db)?,
        skipped,
    }))
}

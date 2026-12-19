//! Authenticated local operations do not wait for the network worker.
//! Keep offline and confirmed one-click requests can perform network I/O.
use super::*;
use robotou_mail::offline::{
    Action, Cursor, Edit, Identity, Local, Query, Revision, Scope, CACHE_BYTES, MAX_RAW, PAGE_SIZE,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Command {
    StopAutomation,
    CategoryReport {
        revision: u64,
        proposal: Option<robotou_mail::rules::Proposal>,
    },
    Categories {
        message: Identity,
        change: Option<robotou_mail::rules::Change>,
    },
    Accounts,
    JunkFolder,
    SetJunkFolder {
        name: String,
    },
    CalendarReply {
        message: Identity,
        selection: robotou_mail::calendar::Selection,
    },
    OneClick {
        message: Identity,
        confirmation: String,
    },
    UnsubscribeHistory {
        message: Identity,
        confirm: Option<u32>,
    },
    Templates,
    TemplateSave {
        name: String,
        subject: String,
        body: String,
        revision: Option<Revision>,
    },
    TemplateDelete {
        revision: Revision,
    },
    TemplatePreview {
        revision: Revision,
        to: String,
    },
    Outbox,
    OutboxVersion,
    ReviewAccount,
    ResolveTime {
        local: String,
        zone: String,
    },
    ChangeSchedule {
        id: String,
        revision: u64,
        due: robotou_mail::scheduler::Due,
    },
    CancelSchedule {
        id: String,
        revision: u64,
    },
    SendScheduled {
        id: String,
        revision: u64,
    },
    ExportOrphan {
        id: String,
        revision: u64,
    },
    UndoSeconds {
        seconds: u8,
    },
    Undo {
        id: String,
    },
    SendStatus {
        id: String,
    },
    OutboxEdit {
        id: String,
    },
    OutboxForget {
        id: String,
    },
    List {
        #[serde(default)]
        filter: SearchFilter,
        folder: Option<String>,
        #[serde(default)]
        all_accounts: bool,
        cursor: Option<Cursor>,
    },
    Enable,
    Disable,
    Keep {
        message: Identity,
    },
    Raw {
        message: Identity,
        index: Option<usize>,
    },
    Drafts,
    Read {
        revision: Revision,
    },
    Save {
        revision: Option<Revision>,
        edit: Edit,
    },
    Discard {
        revision: Revision,
    },
}

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    account: String,
    #[serde(flatten)]
    command: Command,
}

pub(super) fn handle(req: &HttpRequest, ctx: &ServerContext) -> HttpResponse {
    let current = || !ctx.locked.load(Ordering::SeqCst) && outbound_generation_valid(ctx);
    if !current() {
        return HttpResponse::error(423, "mail session locked");
    }
    let request: Request = match parse_json_body(req) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let response = run(ctx, request)
        .unwrap_or_else(|| HttpResponse::error(409, "local data unavailable or changed"));
    if !current() {
        return HttpResponse::error(423, "mail session locked");
    }
    response
}

fn run(ctx: &ServerContext, request: Request) -> Option<HttpResponse> {
    let json = |value: Value| Some(HttpResponse::json(200, &value));
    let mut accounts = ctx.locals.iter().filter_map(std::sync::Weak::upgrade);
    if matches!(request.command, Command::Accounts) {
        return json(
            json!({"accounts":accounts.map(|l|l.address().to_owned()).collect::<Vec<_>>()}),
        );
    }
    if matches!(request.command, Command::ReviewAccount) {
        let locals: Vec<_> = accounts.collect();
        return json(json!({"account":locals.first()?.review_account(&locals)}));
    }
    let local = accounts.find(|l| l.address() == request.account)?;
    let cache = |action| {
        local
            .client
            .request(&local.owner, action)
            .recv()
            .ok()
            .flatten()
    };
    match request.command {
        Command::Accounts | Command::ReviewAccount => unreachable!(),
        Command::OutboxVersion => json(json!({"version":local.outbox_version().to_string()})),
        Command::JunkFolder => json(json!({"folder":local.junk_folder()?})),
        Command::SetJunkFolder { name } => {
            local.set_junk_folder(&name)?;
            json(json!({"ok":true}))
        }
        Command::StopAutomation => {
            local.stop_automation();
            json(json!({"ok":true}))
        }
        Command::CategoryReport { revision, proposal } => {
            json(json!(local.preview_report(revision, proposal)?))
        }
        Command::Categories { message, change } => {
            let raw = {
                let state = ctx.state.lock().ok()?;
                require_unlocked(&state).ok()?;
                let backend = state.backend.lock().ok()?;
                backend.category_message(local.address(), &message)?
            };
            if !outbound_generation_valid(ctx) || ctx.locked.load(Ordering::SeqCst) {
                return None;
            }
            json(json!(local.categories_for(&message, &raw, change)?))
        }
        Command::CalendarReply { message, selection } => {
            let state = ctx.state.lock().ok()?;
            require_unlocked(&state).ok()?;
            let mut backend = state.backend.lock().ok()?;
            if !outbound_generation_valid(ctx) || message.uid == 0 || message.epoch == 0 {
                return None;
            }
            check_uid_validity(
                &mut *backend,
                local.address(),
                &message.folder,
                Some(message.epoch),
            )
            .ok()?;
            let raw = backend
                .read_raw_message(local.address(), &message.folder, message.uid)
                .ok()??;
            let response = local.invitation(&raw)?.response(selection)?;
            if !outbound_generation_valid(ctx) {
                return None;
            }
            json(json!({"status":backend.reply_invitation(response)?}))
        }
        Command::OneClick {
            message,
            confirmation,
        } => {
            let ticket = {
                let mut pending = ctx.one_click.lock().ok()?;
                let Some(at) = pending
                    .iter()
                    .position(|t| t.matches(&local, &message, &confirmation))
                else {
                    return json(json!({"status":"denied"}));
                };
                pending.swap_remove(at)
            };
            {
                let state = ctx.state.lock().ok()?;
                let mut backend = state.backend.lock().ok()?;
                if require_unlocked(&state).is_err()
                    || !outbound_generation_valid(ctx)
                    || check_uid_validity(
                        &mut *backend,
                        local.address(),
                        &message.folder,
                        Some(message.epoch),
                    )
                    .is_err()
                {
                    return json(json!({"status":"denied"}));
                }
            }
            let status = ticket.confirm(|| {
                !ctx.shutdown.load(Ordering::SeqCst)
                    && !ctx.locked.load(Ordering::SeqCst)
                    && outbound_generation_valid(ctx)
            });
            json(json!({"status":status}))
        }
        Command::UnsubscribeHistory { message, confirm } => {
            json(json!({"count":local.unsubscribe_history(&message,confirm)?}))
        }
        Command::Templates => json(json!({"items":local.templates()?})),
        Command::TemplateSave {
            name,
            subject,
            body,
            revision,
        } => json(json!({"revision":local.save_template(revision.as_ref(),&name,&subject,&body)?})),
        Command::TemplateDelete { revision } => {
            local.remove_template(&revision)?;
            json(json!({"ok":true}))
        }
        Command::TemplatePreview { revision, to } => {
            json(json!({"preview":local.preview_template(&revision,&to)?}))
        }
        Command::ResolveTime { local, zone } => json(
            json!({"choices":robotou_mail::scheduler::resolve(&local,&zone),"now":chrono::Utc::now().timestamp()}),
        ),
        Command::ChangeSchedule { id, revision, due } => {
            local.change_schedule(&id, revision, Some(due))?;
            json(json!({"ok":true}))
        }
        Command::CancelSchedule { id, revision } => {
            local.change_schedule(&id, revision, None)?;
            json(json!({"ok":true}))
        }
        Command::SendScheduled { id, revision } => {
            let state = ctx.state.lock().ok()?;
            require_unlocked(&state).ok()?;
            if !outbound_generation_valid(ctx) {
                return None;
            }
            state
                .backend
                .lock()
                .ok()?
                .send_scheduled_web(local.address(), &id, revision)?;
            json(json!({"ok":true}))
        }
        Command::ExportOrphan { id, revision } => Some(HttpResponse::bytes(
            200,
            "application/octet-stream",
            vec![(
                "Content-Disposition".into(),
                "attachment; filename=message.eml".into(),
            )],
            local.export_orphan(&id, revision)?.to_vec(),
        )),
        Command::Outbox => json(
            json!({"version":local.outbox_version().to_string(),"seconds":local.undo_seconds()?,"items":local.outbox()?}),
        ),
        Command::UndoSeconds { seconds } => {
            local.set_undo_seconds(seconds)?;
            json(json!({"ok":true}))
        }
        Command::Undo { id } => {
            local.undo(&id)?;
            json(json!({"ok":true}))
        }
        Command::SendStatus { id } => json(json!({"status":local.send_status(&id)?})),
        Command::OutboxEdit { id } => json(json!({"edit":local.outbox_edit(&id)?})),
        Command::OutboxForget { id } => {
            local.forget_send(&id)?;
            json(json!({"ok":true}))
        }
        Command::Drafts => json(json!({"drafts":local.drafts()?})),
        Command::Read { revision } => json(json!({"edit":local.read(&revision)?})),
        Command::Save { revision, edit } => {
            json(json!({"revision":local.save(revision.as_ref(),edit)?}))
        }
        Command::Discard { revision } => {
            local.discard(&revision)?;
            json(json!({"ok":true}))
        }
        Command::List {
            filter,
            folder,
            all_accounts,
            cursor,
        } => {
            let scope = match (folder, all_accounts) {
                (Some(_), true) => return None,
                (Some(name), false) => Scope::Folder(name),
                (None, false) => Scope::Account,
                (None, true) => Scope::Accounts(
                    ctx.locals
                        .iter()
                        .filter_map(std::sync::Weak::upgrade)
                        .map(|l| l.owner.clone())
                        .collect(),
                ),
            };
            let data = cache(Action::Page(Query {
                filter,
                scope,
                cursor,
            }))?;
            let folders: Vec<_> = data
                .folders
                .iter()
                .map(|f| {
                    json!({
                        "name": f, "label": robotou_mail::imap::utf7_decode(f)
                    })
                })
                .collect();
            json(
                json!({"enabled":data.enabled,"headers":data.headers,"bodies":data.bodies,"known":data.known,
                "bytes":data.bytes,"quota":CACHE_BYTES,"hits":data.hits,"folders":folders,
                "matches":data.matches,"page":data.page,"pages":data.matches.div_ceil(PAGE_SIZE).max(1),
                "previous":data.previous,"next":data.next,"stale":data.stale}),
            )
        }
        Command::Enable | Command::Disable => {
            let action = if matches!(request.command, Command::Enable) {
                Action::Enable
            } else {
                Action::Disable
            };
            json(json!({"enabled":cache(action)?.enabled}))
        }
        Command::Keep { message } => keep(ctx, &local, message),
        Command::Raw { message, index } => {
            let raw = cache(Action::Raw(message))?.raw?;
            let parsed = robotou_mail::message::parse(&raw);
            if let Some(index) = index {
                let bytes = robotou_mail::message::attachment(&raw, index)?;
                let name = sanitize_filename(&parsed.attachments.get(index)?.name);
                return Some(HttpResponse::bytes(
                    200,
                    "application/octet-stream",
                    vec![(
                        "Content-Disposition".into(),
                        format!("attachment; filename=\"{name}\""),
                    )],
                    bytes,
                ));
            }
            json(json!({"text":parsed.text}))
        }
    }
}

fn keep(ctx: &ServerContext, local: &Local, message: Identity) -> Option<HttpResponse> {
    if message.epoch == 0 || message.uid == 0 {
        return None;
    }
    let data = local
        .client
        .request(&local.owner, Action::Search(SearchFilter::default()))
        .recv()
        .ok()??;
    if !data.enabled
        || !data.hits.iter().any(|h| {
            h.folder == message.folder
                && h.epoch == message.epoch
                && h.summary.uid == message.uid
                && h.summary.size as usize <= MAX_RAW
        })
    {
        return None;
    }
    let raw = {
        let state = ctx.state.lock().ok()?;
        let mut backend = state.backend.lock().ok()?;
        if state.is_locked() || !outbound_generation_valid(ctx) {
            return None;
        }
        check_uid_validity(
            &mut *backend,
            local.address(),
            &message.folder,
            Some(message.epoch),
        )
        .ok()?;
        backend
            .read_raw_message(local.address(), &message.folder, message.uid)
            .ok()??
    };
    if raw.len() > MAX_RAW {
        return None;
    }
    local
        .client
        .request(&local.owner, Action::Keep(message, raw))
        .recv()
        .ok()??;
    Some(HttpResponse::json(200, &json!({"ok":true})))
}

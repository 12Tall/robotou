use super::*;
use crate::agent::WorkerMailBackend;
use robotou_mail::net::{Security, Server};
use robotou_mail::testing::{more_than_200_messages, stateful_imap_server};
use robotou_mail::{Account, Auth};

pub(super) fn backend(
    path: &std::path::Path,
    imap: Server,
    ring: &Arc<Keyring>,
    generation: u64,
) -> Arc<Mutex<dyn MailBackend>> {
    let accounts = ["first@example.test", "second@example.test"].map(|addr| Account {
        address: addr.into(),
        display_name: addr.into(),
        login: addr.into(),
        imap: imap.clone(),
        smtp: Server::new("127.0.0.1", 9, Security::Plain),
        auth: Auth::Password {
            password: Zeroizing::new("fixture".into()),
        },
    });
    Arc::new(Mutex::new(WorkerMailBackend::bound(
        accounts.into(),
        None,
        path,
        ring,
        generation,
    )))
}

#[test]
fn web_history_uses_exclusive_cursors_and_does_not_announce_old_mail() {
    let dir = tempfile::tempdir().unwrap();
    let imap = stateful_imap_server(more_than_200_messages());
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("fixture", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("fixture".into()),
    });
    let live = backend(&dir.path().join("vault"), imap.server(), &ring, generation);
    let web = MailWebServer::start_shared(live, None, ring.clone(), generation).unwrap();
    let get = |cursor: &str| {
        raw_request(
            web.addr(),
            "GET",
            &format!("/api/messages?account=first@example.test&folder=INBOX&threaded=1{cursor}"),
            &[("X-Robotou-Token", web.token())],
            None,
        )
    };
    for invalid in [
        "&before=1",
        "&uid_validity=1",
        "&before=0&uid_validity=1",
        "&before=a&uid_validity=2",
    ] {
        assert_eq!(get(invalid).status, 400);
    }
    let keyed = |cursor: &str| {
        raw_request(
            web.addr(),
            "GET",
            &format!("/api/messages?account=first@example.test&folder=INBOX&threaded=keys{cursor}"),
            &[("X-Robotou-Token", web.token())],
            None,
        )
        .json()
    };
    let keys = keyed("");
    assert_eq!(keys["thread_subjects"][0], "Fixture message 251");
    assert!(keys["threads"].is_null());
    let mut page = get("").json();
    let validity = page["uid_validity"].as_u64().unwrap();
    let tail = keyed(&format!("&uid_validity={validity}&before=2"));
    assert_eq!(tail["thread_subjects"], json!(["Fixture message 1"]));
    assert!(tail["threads"].is_null());
    let mut ids = Vec::new();
    for n in 0..6 {
        assert_eq!(page["uid_validity"], validity);
        assert!(page["threads"].is_array());
        let messages = page["messages"].as_array().unwrap();
        assert_eq!(messages.len(), if n == 5 { 1 } else { 50 });
        ids.extend(messages.iter().map(|m| m["uid"].as_u64().unwrap()));
        assert_eq!(page["more"], n < 5);
        if n == 5 {
            break;
        }
        let before = ids.last().unwrap();
        let next = get(&format!("&uid_validity={validity}&before={before}"));
        assert_eq!(next.status, 200);
        page = next.json();
        assert!(page.get("new_unread").is_none());
    }
    assert!(ids.into_iter().eq((1..=251).rev()));
    assert_eq!(get("").json()["new_unread"], json!([]));
    let shared = imap.state();
    shared
        .lock()
        .unwrap()
        .folder_mut("INBOX")
        .unwrap()
        .uid_validity += 1;
    assert_eq!(
        get(&format!("&before=150&uid_validity={validity}")).status,
        409
    );
    assert_eq!(get("").json()["new_unread"], json!([]));
    ring.lock();
    assert_eq!(get("").status, 423);
}

#[test]
fn signatures_are_sealed_per_account_and_bound_to_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("accounts");
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("fixture", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("fixture".into()),
    });
    let setup = || {
        backend(
            &path,
            Server::new("127.0.0.1", 9, Security::Plain),
            &ring,
            generation,
        )
    };
    let web = MailWebServer::start_shared(setup(), None, ring.clone(), generation).unwrap();
    let headers = [("X-Robotou-Token", web.token())];
    let get = |name: &str| {
        raw_request(
            web.addr(),
            "GET",
            &format!("/api/signature?account={name}@example.test"),
            &headers,
            None,
        )
    };
    let save = |value: &str| {
        raw_request(
            web.addr(),
            "POST",
            "/api/signature",
            &headers,
            Some(
                &serde_json::to_vec(&json!({"account":"first@example.test","signature":value}))
                    .unwrap(),
            ),
        )
    };
    assert_eq!(get("first").json()["signature"], "");
    let value = "Fixture signature\n测试";
    assert_eq!(save(value).status, 200);
    assert_eq!(get("second").json()["signature"], "");
    assert_eq!(
        setup()
            .lock()
            .unwrap()
            .signature("first@example.test", None)
            .unwrap(),
        value
    );
    let file = path.with_extension("signatures");
    let disk = std::fs::read_to_string(&file).unwrap();
    assert!(!disk.contains("Fixture signature") && !disk.contains("first@example.test"));
    assert_eq!(save(&"a".repeat(2049)).status, 400);
    assert_eq!(get("first").json()["signature"], value);
    assert_eq!(save("").status, 200);
    assert_eq!(get("first").json()["signature"], "");
    std::fs::write(&file, "damaged").unwrap();
    assert_eq!(save(value).status, 500);
    assert_eq!(std::fs::read_to_string(file).unwrap(), "damaged");
    ring.lock();
    assert_eq!(get("first").status, 423);
    assert_eq!(save(value).status, 423);
}

#[test]
fn web_history_polling_contact_scope_and_signature_edits() {
    let mut script = String::from("'use strict';\n");
    for name in [
        "hasActiveSearch",
        "loadMessages",
        "folderPage",
        "regroupFolder",
        "groupLoadedMessages",
        "messageIdentity",
        "messageKey",
        "loadContacts",
        "recipientParts",
        "editSignature",
    ] {
        script.push_str(javascript_function(name));
        script.push('\n');
    }
    script.push_str(r#"
const assert = require('node:assert/strict');
const state = {
  activeAccount:'a', activeFolder:'INBOX', listSeq:0, filters:{query:''},
  contacts:new Map(), selectedMessageKeys:new Set(), pageAnchors:[], sessionEpoch:1
};
const noop = () => {};
const renderMessages = noop, renderCenterTop = noop, t = key => key;
const toasts = [], showToast = text => toasts.push(text);
const editor = {
  value:'Hello', selectionStart:5, focus:noop, querySelector:()=>null,
  setRangeText(text, start, end) { this.value = this.value.slice(0,start) + text + this.value.slice(end); }
};
const $ = () => editor;
let saved = '', input = '', edits = 0, generation = 77, hold;
const markDraftDirty = () => edits++;
const confirmAction = async () => ({value:input});
async function api(method, path, body) {
  if (path.startsWith('/api/contacts')) {
    if (hold) await hold;
    return {contacts:[{name:'Jane',address:'jane@example.test'}]};
  }
  if (path.startsWith('/api/signature')) {
    if (body) saved = body.signature;
    return {signature:saved};
  }
  const q = new URL(path, 'http://localhost').searchParams;
  if (hold) await hold;
  const first = !q.has('before');
  if (!first) assert.equal(+q.get('uid_validity'),generation);
  return {uid_validity:generation,total:3,messages:[{uid:first?500:17}],more:first};
}
(async () => {
  await loadMessages();
  assert.equal(state.nextAnchor,500);
  await loadMessages(false,[500]);
  state.selectedMessageKeys.add('chosen');
  await loadMessages(true);
  assert.equal(state.messages[0].uid,17);
  assert(state.selectedMessageKeys.has('chosen'));
  generation++;
  await loadMessages(true);
  assert.equal(state.messages[0].uid,500);
  assert(!state.pageAnchors.length && !state.selectedMessageKeys.size);
  let release;
  hold = new Promise(r=>release=r);
  const stale = loadMessages(false,[500]);
  hold = null;
  state.activeFolder='Sent';
  await loadMessages();
  release();
  await stale;
  assert.equal(state.listFolder,'Sent');
  assert.equal(state.messages[0].uid,500);
  const writer=state.compose={account:'a'};
  await loadContacts(writer);
  assert.equal(state.contacts.get('a').contacts[0].search,'jane jane@example.test');
  hold = new Promise(r=>release=r);
  const lateContacts=loadContacts(writer);
  writer.account='b';
  release();
  await lateContacts;
  assert.equal(state.contacts.size,0);
  const locked=loadContacts(writer);
  state.sessionEpoch++;
  await locked;
  assert.equal(state.contacts.size,0);
  hold=null;
  const parts=recipientParts('"Doe, Jane" <jane@example.test>; bob, later@example.test');
  assert.equal(parts.length,3);
  assert.equal(parts[1].text,' bob');
  const draft = state.compose = {account:'a',body:'Hello'};
  input='One\nTwo';
  await editSignature(draft);
  await editSignature(draft);
  assert.equal(edits,1);
  assert.equal(draft.body,'Hello\n\n-- \nOne\nTwo');
  input='Updated';
  await editSignature(draft);
  assert.equal(draft.body,'Hello\n\n-- \nUpdated');
  const late = editSignature(draft);
  draft.account='b';
  await late;
  assert.equal(edits,2);
  assert.equal(saved,'Updated');
})().catch(e=>{console.error(e);process.exit(1);});
"#);
    run_spa_script(script);
}

#[test]
fn continuous_history_rejects_late_duplicate_and_nonprogressing_pages() {
    let mut script = String::from("'use strict';\n");
    let limit = SPA_HTML
        .lines()
        .find(|l| l.contains("const HISTORY_LIMIT ="))
        .unwrap();
    script.push_str(limit);
    for name in [
        "hasActiveSearch",
        "messageIdentity",
        "messageKey",
        "folderPage",
        "regroupFolder",
        "groupLoadedMessages",
        "loadMessages",
        "loadOlder",
        "afterMessageChange",
    ] {
        script.push_str(javascript_function(name));
        script.push('\n');
    }
    script.push_str(
        r#"
const assert = require('node:assert/strict');
const state = {
  activeAccount:'a',activeFolder:'INBOX',listSeq:0,filters:{query:'',threaded:true},
  pageAnchors:[],selectedMessageKeys:new Set(),sessionEpoch:1,
  compose:{body:'preserve'},draftDirty:true,
};
const noop=()=>{}, renderHistoryControls=noop, renderMessages=noop, renderCenterTop=noop;
const t=key=>key, showToast=noop;
const $=()=>({scrollTop:0,querySelector:()=>null,focus:noop});
let calls=0, newest=251, epoch=7, mode='', pending;
async function api(method,path) {
  const q=new URL(path,'http://localhost').searchParams;
  if(path==='/api/search') return {uid_validity:epoch, messages:[{uid:123}],total:1};
  let before=newest+1;
  const folder=q.get('folder');
  const uid_validity=epoch;
  if(q.has('before')) {
    calls++;
    before=Number(q.get('before'));
    if(pending) await pending;
    if(mode==='error') throw Error('connection');
    if(mode==='reset') { mode=''; epoch++; throw Object.assign(Error('reset'),{status:409}); }
    if(mode==='repeat') before++;
  }
  const messages=Array.from({length:Math.min(50,before-1)},(_,i)=>{
    const uid=before-i-1;
    return {uid,date:uid,subject:'Message '+uid,message_id:'<id'+uid+'>',
            references:uid===251?['<ID17>']:[]};
  });
  return {account:'a',folder,uid_validity,messages,more:before>51,total:newest};
}
(async()=>{
  await loadMessages();
  const mark=messageKey({account:'a',folder:'INBOX',uidValidity:7,uid:230});
  state.selectedMessageKeys.add(mark);
  let release;
  pending=new Promise(r=>release=r);
  const first=loadOlder();
  await loadOlder();
  await loadMessages(true);
  assert.equal(calls,1);
  release();await first;pending=null;
  assert.equal(state.messages.length,100);
  mode='error';await loadOlder();await loadOlder();
  assert.equal(calls,2);
  assert(state.olderFailed);
  mode='repeat';await loadOlder(true);
  assert.equal(state.messages.length,100);
  assert(state.olderFailed && state.nextAnchor===152);
  mode='';await loadOlder(true);
  assert.equal(state.messages.length,150);
  newest+=3;await loadMessages(true);
  assert.equal(state.messages.length,153);
  assert(state.selectedMessageKeys.has(mark));
  for(let i=0;i<3;i++) await loadOlder();
  assert(!state.nextAnchor);
  assert.deepEqual(state.messages.map(m=>m.uid),Array.from({length:254},(_,i)=>254-i));
  assert.equal(state.threads.length,253);
  assert.deepEqual(state.threads.find(t=>t.messages.length===2).messages.map(m=>m.uid),[17,251]);
  await afterMessageChange('a','INBOX',7,[17],{starred:true});
  assert(state.threads.find(t=>t.messages.length===2).starred);
  await afterMessageChange('a','INBOX',7,[17]);
  assert(!state.messages.some(m=>m.uid===17));
  assert(state.selectedMessageKeys.has(mark));
  assert(state.draftDirty && state.compose.body==='preserve');
  mode='reset';await loadMessages();await loadOlder();
  assert.equal(state.listUidValidity,8);
  assert.equal(state.messages.length,50);
  pending=new Promise(r=>release=r);
  const late=loadOlder();
  state.filters.query='match';await loadMessages();
  release();await late;pending=null;
  assert.deepEqual(state.messages,[{uid:123}]);
  const oldCalls=calls;
  await loadOlder(true);
  assert.equal(calls,oldCalls);
  state.filters.query='';
  newest=HISTORY_LIMIT+7;
  await loadMessages();
  for(let i=0;i<14;i++) await loadOlder();
  assert.equal(state.messages.length,HISTORY_LIMIT);
  assert.equal(state.nextAnchor,8);
  await loadOlder(true);
  assert.equal(state.messages.length,7);
  assert.equal(state.messages.at(-1).uid,1);
  assert(!state.nextAnchor);
  await loadMessages(false,state.pageAnchors.slice(0,-1));
  assert.equal(state.messages[0].uid,57);
  assert.equal(state.messages.at(-1).uid,8);
  const linked=groupLoadedMessages([
    {uid:1,date:1,threadSubject:'same',references:['one']},
    {uid:2,date:2,threadSubject:'same',references:['two']},
    {uid:3,date:3,threadSubject:'Same'},
  ]);
  assert.equal(linked.length,2);
  assert.deepEqual(linked[0].messages.map(m=>m.uid),[1,3]);
})().catch(e=>{console.error(e);process.exit(1);});
"#,
    );
    run_spa_script(script);
}

#[test]
fn contacts_api_reads_synced_headers_and_edits_only_the_selected_owner() {
    let dir = tempfile::tempdir().unwrap();
    let imap = stateful_imap_server(more_than_200_messages());
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("fixture", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("fixture".into()),
    });
    let live = backend(&dir.path().join("vault"), imap.server(), &ring, generation);
    let web = MailWebServer::start_shared(live.clone(), None, ring.clone(), generation).unwrap();
    let headers = [("X-Robotou-Token", web.token())];
    let get = |path: &str| raw_request(web.addr(), "GET", path, &headers, None);
    let first = "/api/contacts?account=first@example.test";
    let post = |change: Value| {
        raw_request(
            web.addr(),
            "POST",
            "/api/contacts",
            &headers,
            Some(
                &serde_json::to_vec(&json!({"account":"first@example.test","change":change}))
                    .unwrap(),
            ),
        )
    };
    assert_eq!(
        get("/api/messages?account=first@example.test&folder=INBOX").status,
        200
    );
    assert!(get(first).json()["contacts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["address"] == "sender251@example.test"));
    assert_eq!(
        get("/api/contacts?account=second@example.test").json()["contacts"],
        json!([])
    );
    assert_eq!(get("/api/contacts?account=missing").status, 400);
    assert_eq!(
        post(json!({"action":"save","address":"bad\nheader@example.test","name":"Test"})).status,
        400
    );
    let data = post(json!({"action":"save","address":"local@example.test","name":"好友"})).json();
    assert_eq!(data["contacts"][0]["name"], "好友");
    let book = live.lock().unwrap().contacts("first@example.test").unwrap();
    assert_eq!(book.snapshot().unwrap().matches("好友").count(), 1);
    assert_eq!(
        post(json!({"action":"block","address":"local@example.test","blocked":true})).status,
        200
    );
    assert_eq!(book.snapshot().unwrap().matches("好友").count(), 0);
    assert!(!get("/api/state")
        .json()
        .to_string()
        .contains("local@example.test"));
    ring.lock();
    assert_eq!(get(first).status, 423);
    assert_eq!(post(json!({"action":"clear"})).status, 423);
}

#[test]
fn web_local_mail_and_recovery_work_after_imap_goes_away() {
    use robotou_mail::testing::{message_with_attachments, MockImapState};
    let mut initial = MockImapState::default();
    initial
        .folder_mut("INBOX")
        .unwrap()
        .push(&[], message_with_attachments());
    let imap = stateful_imap_server(initial);
    let endpoint = imap.server();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("accounts");
    let vault = robotou_mail::Vault::create(&path, "fixture", Cost::MIN).unwrap();
    let start = |key| {
        let ring = Keyring::new();
        let generation = ring.unlock(Unlocked {
            key,
            passphrase: Zeroizing::new("fixture".into()),
        });
        let live = backend(&path, endpoint.clone(), &ring, generation);
        let web = MailWebServer::start_shared(live, None, ring.clone(), generation).unwrap();
        (ring, web)
    };
    let (ring, web) = start(vault.key().clone());
    let post = |web: &MailWebServer, mut command: Value| {
        if command.get("account").is_none() {
            command["account"] = json!("first@example.test");
        }
        raw_request(
            web.addr(),
            "POST",
            "/api/local",
            &[("X-Robotou-Token", web.token())],
            Some(&serde_json::to_vec(&command).unwrap()),
        )
    };
    let headers = [("X-Robotou-Token", web.token())];
    assert_eq!(post(&web, json!({"action":"enable"})).status, 200);
    assert_eq!(
        raw_request(
            web.addr(),
            "GET",
            "/api/messages?account=first@example.test&folder=INBOX",
            &headers,
            None
        )
        .status,
        200
    );
    let identity = json!({"folder":"INBOX","epoch":1,"uid":1});
    let cached = post(&web, json!({"action":"list"})).json();
    assert_eq!(cached["headers"], 1);
    assert_eq!(
        post(&web, json!({"action":"keep","message":identity})).status,
        200
    );
    let saved=post(&web,json!({"action":"save","edit":{"subject":"Draft fixture","body":"secret text","bcc":"blind@example.test"}})).json();
    let revision = &saved["revision"];
    assert!(revision.is_object());
    assert_eq!(
        post(
            &web,
            json!({"action":"read","account":"second@example.test","revision":revision})
        )
        .status,
        409
    );
    ring.lock();
    assert_eq!(post(&web, json!({"action":"list"})).status, 423);
    drop(web);
    drop(imap);
    let reopened = robotou_mail::Vault::open(&path, "fixture").unwrap();
    let (_ring, web) = start(reopened.key().clone());
    let cached = post(&web, json!({"action":"list"})).json();
    assert_eq!(cached["hits"][0]["summary"]["seen"], false);
    assert_eq!(cached["hits"][0]["attachments"][1], "report.bin");
    let file = post(&web, json!({"action":"raw","message":identity,"index":1}));
    assert_eq!(file.status, 200);
    assert_eq!(file.body, [0, 1, 2, 3, 4]);
    assert_eq!(post(&web, json!({"action":"disable"})).status, 200);
    assert_eq!(
        post(&web, json!({"action":"raw","message":identity,"index":1})).status,
        409
    );
    assert_eq!(
        post(&web, json!({"action":"read","revision":revision})).json()["edit"]["body"],
        "secret text"
    );
    assert_eq!(
        post(&web, json!({"action":"discard","revision":revision})).status,
        200
    );
    assert_eq!(
        post(&web, json!({"action":"drafts"})).json()["drafts"],
        json!([])
    );
}

#[test]
fn web_recovery_serializes_edits_and_ignores_late_acknowledgements() {
    let mut script = String::new();
    for name in ["localStatus", "saveLocal", "removeLocal"] {
        script.push_str(javascript_function(name));
        script.push('\n');
    }
    script.push_str(r#"
const assert=require('node:assert/strict');
const c={account:'a',body:'one',editVersion:1};
const state={compose:c,sessionEpoch:1};
const $=()=>null, t=x=>x, showToast=()=>{}, awaitStableAttachments=async()=>{}, attachmentProblem=()=>null;
const sent=[];
let unblock, blocked;
const hold=()=>blocked=new Promise(resolve=>unblock=resolve);
async function localRequest(account,action,data){
  sent.push({account,action,...data});
  if(blocked) await blocked;
  return {revision:{id:'d',version:sent.length}};
}
(async()=>{
 hold();
 const first=saveLocal(c);
 await new Promise(setImmediate);
 c.body='two'; c.editVersion++;
 const second=saveLocal(c);
 assert.equal(sent.length,1);
 unblock();await first;await second;
 assert.equal(sent[1].revision.version,1);
 assert.equal(sent[1].edit.body,'two');
 assert.equal(await removeLocal(c,1),false);
 assert.equal(sent.length,2);
 assert.equal(await removeLocal(c,2),true);
 assert.equal(sent[2].action,'discard');
 assert.equal(sent[2].revision.version,2);
 assert.equal(c.recovery,null);
 hold();
 c.editVersion++;
 const late=saveLocal(c);
 await new Promise(setImmediate);
 state.sessionEpoch++;state.locked=true;state.compose=null;
 unblock();await late;
 assert.equal(c.recovery.revision,undefined);
})().catch(e=>{console.error(e);process.exit(1);});
"#);
    run_spa_script(script);
}

#[test]
fn web_cached_search_pages_two_accounts_without_imap() {
    let dir = tempfile::tempdir().unwrap();
    let imap = stateful_imap_server(more_than_200_messages());
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("fixture", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("fixture".into()),
    });
    let live = backend(&dir.path().join("vault"), imap.server(), &ring, generation);
    let web = MailWebServer::start_shared(live, None, ring.clone(), generation).unwrap();
    let headers = [("X-Robotou-Token", web.token())];
    let post = |mut command: Value| {
        if command.get("account").is_none() {
            command["account"] = json!("first@example.test");
        }
        raw_request(
            web.addr(),
            "POST",
            "/api/local",
            &headers,
            Some(&serde_json::to_vec(&command).unwrap()),
        )
    };
    for account in ["first@example.test", "second@example.test"] {
        assert_eq!(
            post(json!({"account":account,"action":"enable"})).status,
            200
        );
        assert_eq!(
            raw_request(
                web.addr(),
                "GET",
                &format!("/api/messages?account={account}&folder=INBOX"),
                &headers,
                None
            )
            .status,
            200
        );
    }
    drop(imap);
    let mut q = json!({"action":"list","all_accounts":true,"filter":{"query":"fIXTURE message"}});
    let first = post(q.clone()).json();
    assert_eq!(first["matches"], 100);
    assert_eq!(first["pages"], 2);
    assert_eq!(first["hits"].as_array().unwrap().len(), 50);
    q["cursor"] = first["next"].clone();
    let second = post(q.clone()).json();
    assert_eq!(second["page"], 2);
    assert!(second["next"].is_null());
    let mut seen = std::collections::HashSet::new();
    for page in [&first, &second] {
        for h in page["hits"].as_array().unwrap() {
            assert!(seen.insert((
                h["account"].as_str().unwrap(),
                h["summary"]["uid"].as_u64().unwrap()
            )));
        }
    }
    assert_eq!(seen.len(), 100);
    q["filter"]["unread_only"] = json!(true);
    assert_eq!(post(q.clone()).json()["stale"], true);
    q["cursor"] = Value::Null;
    q["folder"] = json!("INBOX");
    assert_eq!(post(q.clone()).status, 409);
    q["all_accounts"] = json!(false);
    let filtered = post(q.clone()).json();
    assert_eq!(filtered["headers"], 50);
    assert!(filtered["hits"]
        .as_array()
        .unwrap()
        .iter()
        .all(|h| h["account"] == "first@example.test" && h["summary"]["seen"] == false));
    ring.lock();
    assert_eq!(post(q).status, 423);
}

#[test]
fn web_sync_reports_only_inboxes_and_never_substitutes_page_counts() {
    let dir = tempfile::tempdir().unwrap();
    let imap = stateful_imap_server(more_than_200_messages());
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("fixture", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("fixture".into()),
    });
    let live = backend(&dir.path().join("vault"), imap.server(), &ring, generation);
    let web = MailWebServer::start_shared(live, None, ring.clone(), generation).unwrap();
    let get = |url: &str| {
        raw_request(
            web.addr(),
            "GET",
            url,
            &[("X-Robotou-Token", web.token())],
            None,
        )
    };
    let page = get("/api/messages?account=first@example.test&folder=INBOX").json();
    assert_eq!(page["messages"].as_array().unwrap().len(), 50);
    assert_eq!(page["unread_count"], 168);
    let state = get("/api/state").json();
    assert_eq!(state["accounts"][0]["unread"], 168);
    assert!(state["accounts"][1]["unread"].is_null());
    assert!(state["unread_total"].is_null());
    let page = get("/api/messages?account=second@example.test&folder=INBOX").json();
    assert_eq!(page["unread_count"], 168);
    let state = get("/api/state").json();
    assert_eq!(state["unread_total"], 336);
    let stream = get("/api/agent/events?once=1").text();
    let events: Vec<Value> = stream
        .split("event: mail-sync\ndata: ")
        .skip(1)
        .map(|part| serde_json::from_str(part.lines().next().unwrap()).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    for event in events {
        assert_eq!(event["initial"], true);
        assert_eq!(event["snapshot"]["folders"]["INBOX"]["unread"], 168);
        assert_eq!(event["snapshot"]["arrivals"], 0);
        assert!(!event.to_string().contains("Fixture message"));
    }
    ring.lock();
    assert!(!get("/api/agent/events?once=1")
        .text()
        .contains("event: mail-sync"));
}

#[test]
fn web_outbox_and_templates_are_account_scoped_and_undo_is_local() {
    let dir = tempfile::tempdir().unwrap();
    let imap = stateful_imap_server(more_than_200_messages());
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("fixture", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("fixture".into()),
    });
    let live = backend(&dir.path().join("vault"), imap.server(), &ring, generation);
    let web = MailWebServer::start_shared(live, None, ring.clone(), generation).unwrap();
    let post = |path: &str, mut command: Value| {
        if command.get("account").is_none() {
            command["account"] = json!("first@example.test");
        }
        raw_request(
            web.addr(),
            "POST",
            path,
            &[("X-Robotou-Token", web.token())],
            Some(&serde_json::to_vec(&command).unwrap()),
        )
    };
    let local = |c| post("/api/local", c);
    let revision =
        local(json!({"action":"template_save","subject":"Hi","name":"hello","body":"Hi {{name}}"}))
            .json()["revision"]
            .clone();
    assert!(revision["id"].is_string());
    assert_eq!(
        local(json!({"action":"template_preview","revision":revision,"to":"Ada <a@b.test>"}))
            .json()["preview"]["body"],
        "Hi Ada"
    );
    assert_eq!(
        local(json!({"action":"templates","account":"second@example.test"})).json()["items"],
        json!([])
    );
    assert_eq!(
        local(json!({"action":"undo_seconds","seconds":31})).status,
        409
    );
    let queued=post("/api/send",json!({"to":"a@example.test","subject":"Sealed","body":"Text","bcc":"hidden@example.test","attachments":[{"name":"hi.txt","data_base64":"aGk="}]})).json();
    assert_eq!(queued["queued"]["phase"], "undo_wait", "{queued}");
    assert!(queued.get("message").is_none());
    let id = &queued["queued"]["id"];
    assert_eq!(
        local(json!({"action":"undo","id":id,"account":"second@example.test"})).status,
        409
    );
    assert_eq!(local(json!({"action":"undo","id":id})).status, 200);
    assert_eq!(
        local(json!({"action":"send_status","id":id})).json()["status"]["phase"],
        "canceled"
    );
    let edit = local(json!({"action":"outbox_edit","id":id})).json();
    assert_eq!(edit["edit"]["attachments"][0]["data_base64"], "aGk=");
    assert_eq!(edit["edit"]["bcc"], "hidden@example.test");
    ring.lock();
    assert_eq!(local(json!({"action":"outbox"})).status, 423);
}

#[test]
fn closing_web_keeps_one_timer_and_the_frozen_attachment() {
    let dir = tempfile::tempdir().unwrap();
    let imap = stateful_imap_server(more_than_200_messages());
    let smtp = robotou_mail::testing::fake_smtp_server("PLAIN", true);
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("fixture", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("fixture".into()),
    });
    let owner = Account {
        address: "sender@example.test".into(),
        login: "sender@example.test".into(),
        display_name: "Sender".into(),
        imap: imap.server(),
        smtp: smtp.server(),
        auth: Auth::Password {
            password: Zeroizing::new("fixture".into()),
        },
    };
    let backend = WorkerMailBackend::bound(
        vec![owner],
        None,
        &dir.path().join("vault"),
        &ring,
        generation,
    );
    let local = backend.local_handles()[0].upgrade().unwrap();
    local.set_undo_seconds(1).unwrap();
    let web = MailWebServer::start_shared(
        Arc::new(Mutex::new(backend)),
        None,
        ring.clone(),
        generation,
    )
    .unwrap();
    let start = std::time::Instant::now();
    let result=raw_request(web.addr(),"POST","/api/send",&[("X-Robotou-Token",web.token())],Some(&serde_json::to_vec(&json!({
        "account":"sender@example.test","to":"recipient@example.test","subject":"One message",
        "attachments":[{"name":"frozen.txt","data_base64":"aGk="}]
    })).unwrap())).json();
    let id = result["queued"]["id"].as_str().unwrap();
    assert_eq!(result["queued"]["phase"], "undo_wait");
    drop(web);
    while start.elapsed() < Duration::from_millis(950) {
        assert!(smtp.log().lock().unwrap().is_empty());
        thread::sleep(Duration::from_millis(10));
    }
    while start.elapsed() < Duration::from_secs(6) {
        if local.send_status(id).unwrap().phase == robotou_mail::outbox::Phase::Succeeded {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        local.send_status(id).unwrap().phase,
        robotou_mail::outbox::Phase::Succeeded
    );
    let log = smtp.log();
    let sent = log.lock().unwrap();
    assert_eq!(sent.iter().filter(|s| *s == "DATA").count(), 1);
    assert!(sent.iter().any(|s| s.contains("frozen.txt")));
}

#[test]
fn web_schedule_only_confirms_a_valid_future_instant_and_requires_the_current_revision() {
    let dir = tempfile::tempdir().unwrap();
    let imap = stateful_imap_server(more_than_200_messages());
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("fixture", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("fixture".into()),
    });
    let live = backend(&dir.path().join("vault"), imap.server(), &ring, generation);
    let web = MailWebServer::start_shared(live, None, ring.clone(), generation).unwrap();
    let post = |path: &str, mut cmd: Value| {
        cmd["account"] = json!("first@example.test");
        raw_request(
            web.addr(),
            "POST",
            path,
            &[("X-Robotou-Token", web.token())],
            Some(&serde_json::to_vec(&cmd).unwrap()),
        )
    };
    let local = |cmd| post("/api/local", cmd);
    let times = local(
        json!({"action":"resolve_time","local":"2090-11-05T01:30","zone":"America/New_York"}),
    )
    .json();
    let choices = times["choices"].as_array().unwrap();
    assert_eq!(choices.len(), 2);
    let mut draft = json!({"to":"a@example.test","subject":"Later","due":choices[1]});
    draft["due"]["offset"] = json!("+02:00");
    assert_eq!(post("/api/send", draft.clone()).status, 409);
    draft["due"] = choices[1].clone();
    let res = post("/api/send", draft).json();
    let id = res["scheduled"].as_str().unwrap();
    assert!(res.get("queued").is_none());
    let entry = local(json!({"action":"outbox"})).json()["items"][0].clone();
    assert_eq!(entry["phase"], "scheduled");
    assert_eq!(entry["due"], choices[1]);
    assert_eq!(
        local(json!({"action":"cancel_schedule","id":id,"revision":2})).status,
        409
    );
    assert_eq!(
        local(json!({"action":"cancel_schedule","id":id,"revision":1})).status,
        200
    );
    assert_eq!(
        local(json!({"action":"send_scheduled","id":id,"revision":1})).status,
        409
    );
    ring.lock();
    assert_eq!(local(json!({"action":"outbox"})).status, 423);
}

#[test]
fn web_junk_mapping_and_unsubscribe_preview_are_distinct_and_generation_bound() {
    use robotou_mail::testing::{MockFolder, MockImapState};
    let dir = tempfile::tempdir().unwrap();
    let mut state = MockImapState::default();
    state.folders.push(MockFolder::new("Spam", &[], 5));
    state.folder_mut("INBOX").unwrap().push(&[],concat!(
        "Subject: List\r\nAuthentication-Results: mx.example.test; dkim=pass\r\n",
        "List-Unsubscribe: <https://example.test/list>, <mailto:off@example.test?subject=Leave>\r\n",
        "List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\nhello"
    ).as_bytes().to_vec());
    let imap = stateful_imap_server(state);
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("test", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("test".into()),
    });
    let live = backend(&dir.path().join("vault"), imap.server(), &ring, generation);
    let web = MailWebServer::start_shared(live, None, ring.clone(), generation).unwrap();
    let headers = [("X-Robotou-Token", web.token())];
    let get = |path: &str| raw_request(web.addr(), "GET", path, &headers, None);
    let post = |path: &str, mut body: Value| {
        body["account"] = json!("first@example.test");
        raw_request(
            web.addr(),
            "POST",
            path,
            &headers,
            Some(&serde_json::to_vec(&body).unwrap()),
        )
    };
    assert_eq!(
        get("/api/messages?account=first@example.test&folder=INBOX").status,
        200
    );
    let detail =
        get("/api/message?account=first@example.test&folder=INBOX&uid=1&uid_validity=1").json();
    assert_eq!(
        detail["unsubscribe"],
        json!([{"to":"off@example.test","subject":"Leave","body":""}])
    );
    assert_eq!(detail["one_click"], json!({"status":"manual"}));
    let forged = json!({"action":"one_click","message":{"folder":"INBOX","epoch":1,"uid":1},
        "confirmation":"forged","url":"https://example.test/ignored"});
    assert_eq!(post("/api/local", forged).json()["status"], "denied");
    let subject =
        json!({"action":"unsubscribe_history","message":{"folder":"INBOX","epoch":1,"uid":1}});
    assert_eq!(post("/api/local", subject.clone()).json()["count"], 0);
    let cmd =
        json!({"spam":true,"from_folder":"INBOX","to_folder":"Spam","uid_validity":1,"uids":[1]});
    assert_ne!(post("/api/message/move", cmd.clone()).status, 200);
    assert_eq!(
        post(
            "/api/local",
            json!({"action":"set_junk_folder","name":"Spam"})
        )
        .status,
        200
    );
    assert_eq!(post("/api/message/move", cmd).status, 200);
    assert_eq!(
        imap.state()
            .lock()
            .unwrap()
            .folder("Spam")
            .unwrap()
            .messages
            .len(),
        1
    );
    assert_eq!(post("/api/local", subject.clone()).json()["count"], 0);
    assert_eq!(post("/api/message/move",json!({"spam":false,"from_folder":"Spam","to_folder":"INBOX","uid_validity":5,"uids":[1]})).status,200);
    assert_eq!(
        imap.state()
            .lock()
            .unwrap()
            .folder("INBOX")
            .unwrap()
            .messages
            .len(),
        1
    );
    ring.lock();
    assert_eq!(post("/api/local", subject).status, 423);
}

#[test]
fn web_calendar_binds_revision_identity_and_only_queues_once() {
    use robotou_mail::testing::MockImapState;
    let mut state = MockImapState::default();
    state.folder_mut("INBOX").unwrap().push(&[],concat!(
 "From: host@example.test\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\nBEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\n",
 "BEGIN:VEVENT\r\nUID:web\r\nDTSTAMP:20261201T010203Z\r\nSUMMARY:WebReview\r\nDTSTART:20270101T000000Z\r\n",
 "ORGANIZER:mailto:host@example.test\r\nATTENDEE:mailto:second@example.test\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").as_bytes().to_vec());
    let dir = tempfile::tempdir().unwrap();
    let imap = stateful_imap_server(state);
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("test", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("test".into()),
    });
    let live = backend(&dir.path().join("vault"), imap.server(), &ring, generation);
    let web = MailWebServer::start_shared(live, None, ring.clone(), generation).unwrap();
    let headers = [("X-Robotou-Token", web.token())];
    let get = |url| raw_request(web.addr(), "GET", url, &headers, None).json();
    let post = |body: &Value| {
        raw_request(
            web.addr(),
            "POST",
            "/api/local",
            &headers,
            Some(&serde_json::to_vec(body).unwrap()),
        )
    };
    get("/api/messages?account=first@example.test&folder=INBOX");
    let detail = get("/api/message?account=first@example.test&folder=INBOX&uid=1&uid_validity=1");
    let card = &detail["invitation"];
    assert_eq!(card["state"], "available");
    assert_eq!(card["event"]["title"], "WebReview");
    let mut request = json!({"account":"first@example.test","action":"calendar_reply","message":{"folder":"INBOX","uid":1,"epoch":1},"selection":{"digest":card["digest"],"sender":"first@example.test","attendee":"second@example.test","scope":"event","choice":"decline","alias":false}});
    assert_eq!(post(&request).status, 409);
    request["selection"]["sender"] = json!("second@example.test");
    request["message"]["epoch"] = json!(2);
    assert_eq!(post(&request).status, 409);
    request["message"]["epoch"] = json!(1);
    let result = post(&request);
    assert_eq!(result.status, 200);
    let job = result.json()["status"]["id"].clone();
    assert!(job.is_string());
    assert_eq!(post(&request).status, 409);
    assert_eq!(
        post(&json!({"account":"second@example.test","action":"undo","id":job})).status,
        200
    );
    ring.lock();
    assert_eq!(post(&request).status, 423);
}

#[test]
fn web_category_edits_are_cache_only_bound_to_the_message_and_version() {
    use robotou_mail::testing::MockImapState;
    let mut state = MockImapState::default();
    for subject in ["Flight booking", "Invoice payment", "Flight tickets"] {
        state.folder_mut("INBOX").unwrap().push(
            &[],
            format!("From: hello@example.org\r\nSubject: {subject}\r\n\r\n{subject}").into_bytes(),
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let imap = stateful_imap_server(state);
    let ring = Keyring::new();
    let generation = ring.unlock(Unlocked {
        key: SealKey::new("test", Cost::MIN).unwrap(),
        passphrase: Zeroizing::new("test".into()),
    });
    let live = backend(&dir.path().join("vault"), imap.server(), &ring, generation);
    let web = MailWebServer::start_shared(live, None, ring.clone(), generation).unwrap();
    let headers = [("X-Robotou-Token", web.token())];
    let get = |url: &str| raw_request(web.addr(), "GET", url, &headers, None).json();
    let post = |body: &Value| {
        raw_request(
            web.addr(),
            "POST",
            "/api/local",
            &headers,
            Some(&serde_json::to_vec(body).unwrap()),
        )
    };
    get("/api/messages?account=first@example.test&folder=INBOX");
    let panel = |uid| {
        get(&format!(
            "/api/message?account=first@example.test&folder=INBOX&uid={uid}&uid_validity=1"
        ))["categories"]
            .clone()
    };
    let request = |uid, p: &Value, edit: Value| json!({"action":"categories","account":"first@example.test","message":{"folder":"INBOX","epoch":1,"uid":uid},"change":{"key":p["key"],"revision":p["revision"],"edit":edit}});
    let a = panel(1);
    assert_eq!(a["revision"], 0);
    let label = request(1, &a, json!({"op":"label","name":"Travel"}));
    let before = imap.log().lock().unwrap().len();
    assert_eq!(post(&label).json()["label"], "Travel");
    assert_eq!(post(&label).status, 409);
    let mut wrong = label.clone();
    wrong["message"]["epoch"] = json!(42);
    assert_eq!(post(&wrong).status, 409);
    wrong["account"] = json!("second@example.test");
    wrong["message"]["epoch"] = json!(1);
    assert_eq!(post(&wrong).status, 409);
    assert_eq!(imap.log().lock().unwrap().len(), before);
    let b = panel(2);
    assert_eq!(
        post(&request(2, &b, json!({"op":"label","name":"Finance"}))).status,
        200
    );
    let c = panel(3);
    assert_eq!(c["suggestion"]["name"], "Travel");
    let test = request(
        3,
        &c,
        json!({"op":"preview","rule":{"field":"category","value":"Travel","effect":"move","destination":"Trips","stop":true}}),
    );
    assert_eq!(post(&test).json()["trial"]["verdict"], "match");
    assert_eq!(panel(3)["revision"], 2);
    let before = imap.log().lock().unwrap().len();
    let select = request(3, &c, json!({"op":"select","selected":true}));
    assert_eq!(post(&select).json()["batch"]["count"], 1);
    let mut save = test.clone();
    save["change"]["edit"]["op"] = json!("save");
    assert_eq!(post(&save).json()["revision"], 3);
    assert_eq!(post(&select).status, 409);
    let mut report =
        json!({"action":"category_report","account":"first@example.test","revision":2});
    assert_eq!(post(&report).status, 409);
    report["revision"] = json!(3);
    let data = post(&report).json();
    assert_eq!(data["total"]["skipped"], 2);
    assert_eq!(data["matches"], json!([1]));
    assert_eq!(data["trials"][0]["category"], "Travel");
    let mut replace = request(
        3,
        &c,
        json!({"op":"test_replacement","index":0,"rule":{
            "field":"category","value":"Travel","effect":"star","additional":[
                {"field":"no_attachment","value":""},{"field":"unstarred","value":""},{"field":"larger_than","value":"2"}]
        }}),
    );
    replace["change"]["revision"] = json!(3);
    let tested = post(&replace).json();
    assert_eq!(tested["trial_index"], 0);
    assert_eq!(tested["trial"]["verdict"], "match", "{tested}");
    assert_eq!(tested["rules"][0]["rule"]["effect"], "move");
    let mut comparison = report.clone();
    comparison["proposal"] =
        json!({"index":0,"rule":{"field":"subject","value":"absent","effect":"read"}});
    let diff = post(&comparison).json();
    assert_eq!(diff["previous_matches"], json!([1]));
    assert_eq!(diff["matches"], json!([0]));
    assert_eq!(post(&report).json()["matches"], json!([1]));
    replace["change"]["edit"]["op"] = json!("replace");
    let replaced = post(&replace).json();
    assert_eq!(replaced["rules"][0]["rule"]["effect"], "star");
    assert_eq!(replaced["revision"], 4);
    assert_eq!(post(&replace).status, 409);
    let enable = request(
        3,
        &replaced,
        json!({"op":"automatic","index":0,"enabled":true}),
    );
    let active = post(&enable).json();
    assert_eq!(active["automation"]["enabled"], json!([0]));
    assert_eq!(active["automation"]["waiting"], true);
    assert_eq!(active["revision"], 4);
    assert_eq!(
        post(&json!({"action":"stop_automation","account":"first@example.test"})).status,
        200
    );
    let pause = request(3, &replaced, json!({"op":"pause","index":0,"paused":true}));
    let paused = post(&pause).json();
    assert_eq!(paused["automation"]["enabled"], json!([]));
    assert_eq!(post(&enable).status, 409);
    assert_eq!(
        post(&request(
            3,
            &paused,
            json!({"op":"automatic","index":0,"enabled":true})
        ))
        .status,
        409
    );
    assert_eq!(paused["rules"][0]["verdict"], "paused");
    report["revision"] = json!(5);
    assert_eq!(post(&report).json()["matches"], json!([0]));
    assert_eq!(imap.log().lock().unwrap().len(), before);
    assert!(!imap
        .log()
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.contains("UID MOVE") || s.contains("UID STORE")));
    ring.lock();
    assert_eq!(post(&report).status, 423);
    assert_eq!(post(&test).status, 423);
}

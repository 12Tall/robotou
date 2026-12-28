//! Plugins in the app, with this test binary as the plugin (see [`fake_plugin`]).

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::app::App;
use crate::plugins::Plugins;

/// Marks a run of this test binary as the fake plugin (a filter that names no test).
const MARKER: &str = "robotou-app-fake-plugin-marker";

/// The fake plugin `greet`, when the binary is run with [`MARKER`]; otherwise nothing.
/// `hello` greets whom its settings name and the arguments; `show` shows a page; `crash`
/// exits with 3.
#[test]
fn fake_plugin() {
    if !std::env::args().any(|a| a == MARKER) {
        return;
    }
    let mut out = std::io::stdout();
    // The test harness has printed `test … ` without ending the line.
    let _ = writeln!(out);
    let mut say = |value: Value| {
        let _ = writeln!(out, "{value}");
        let _ = out.flush();
    };
    let mut who = String::new();
    let mut asked = 100;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        let params = &message["params"];
        match message.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                who = params["settings"]["who"]
                    .as_str()
                    .unwrap_or("?")
                    .to_string();
                say(json!({"jsonrpc": "2.0", "id": id, "result": {}}));
            }
            Some("command/run") => {
                match params["id"].as_str() {
                    Some("hello") => {
                        let args: Vec<&str> = params["args"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .collect();
                        say(json!({"jsonrpc": "2.0", "method": "ui/notify",
                                   "params": {"text": format!("hello {who} {}", args.join(" "))}}));
                    }
                    Some("show") => say(json!({"jsonrpc": "2.0", "id": 7, "method": "ui/show",
                        "params": {"title": "greeting", "text": "# Hi\n\nshown-by-plugin-9c2\n",
                                   "markdown": true}})),
                    Some("files") => say(json!({"jsonrpc": "2.0", "id": 8,
                        "method": "files/read", "params": {"path": "x"}})),
                    // `ask <method> <params as JSON>`: asks robotou; the answer is told back.
                    Some("ask") => {
                        let method = params["args"][0].as_str().unwrap_or("");
                        let ask_params: Value = params["args"][1]
                            .as_str()
                            .and_then(|p| serde_json::from_str(p).ok())
                            .unwrap_or(json!({}));
                        asked += 1;
                        say(json!({"jsonrpc": "2.0", "id": asked, "method": method,
                                   "params": ask_params}));
                    }
                    Some("crash") => std::process::exit(3),
                    _ => {}
                }
                say(json!({"jsonrpc": "2.0", "id": id, "result": {}}));
            }
            // As an MCP server.
            Some("notifications/initialized") => {}
            // In two pages.
            Some("tools/list") if params["cursor"] == "page-2" => {
                say(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                    {"name": "fail", "description": "Fails"}]}}))
            }
            Some("tools/list") => say(json!({"jsonrpc": "2.0", "id": id, "result": {
                "nextCursor": "page-2", "tools": [
                {"name": "add", "description": "Adds two numbers",
                 "inputSchema": {"type": "object", "properties": {
                     "a": {"type": "number"}, "b": {"type": "number"}}, "required": ["a", "b"]}}
            ]}})),
            Some("tools/call") => {
                let args = &params["arguments"];
                let result = match params["name"].as_str() {
                    Some("add") => {
                        let sum =
                            args["a"].as_f64().unwrap_or(0.0) + args["b"].as_f64().unwrap_or(0.0);
                        json!({"content": [{"type": "text", "text": format!("sum {sum}")}]})
                    }
                    Some("echo") => json!({"content": [
                        {"type": "text", "text": format!("echo {}", args)},
                        {"type": "image", "data": "", "mimeType": "image/png"}]}),
                    _ => {
                        json!({"content": [{"type": "text", "text": "it failed"}], "isError": true})
                    }
                };
                say(json!({"jsonrpc": "2.0", "id": id, "result": result}));
            }
            Some("shutdown") => std::process::exit(0),
            Some(event) if event.starts_with("event/") => say(json!({"jsonrpc": "2.0",
                "method": "ui/notify", "params": {"text": format!("heard {event} {params}")}})),
            Some(_) => {}
            // An answer of robotou's: told back.
            None => {
                let what = match &message["error"] {
                    Value::Null => format!("ok {} {}", message["id"], message["result"]),
                    error => format!("refused: {}", error["message"].as_str().unwrap_or("")),
                };
                say(json!({"jsonrpc": "2.0", "method": "ui/notify", "params": {"text": what}}));
            }
        }
    }
    std::process::exit(0);
}

fn status(app: &App) -> String {
    app.status
        .as_ref()
        .map(|(m, _)| m.clone())
        .unwrap_or_default()
}

/// Ticks until the status line holds `text`.
pub(crate) fn wait_status(app: &mut App, text: &str) {
    let until = Instant::now() + Duration::from_secs(20);
    while !status(app).contains(text) {
        app.tick();
        assert!(
            Instant::now() < until,
            "waited for {text:?}; status: {}",
            status(app)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// An app with the plugin `greet` in a config folder of its own.
fn app_with_greet() -> (App, tempfile::TempDir) {
    app_with("greet", "")
}

/// The fake plugin's command, as TOML.
fn fake_command() -> String {
    let exe = std::env::current_exe().unwrap();
    let command = [
        exe.to_string_lossy().as_ref(),
        "--exact",
        "plugin_tests::fake_plugin",
        MARKER,
        "--nocapture",
        "--test-threads=1",
    ]
    .map(|a| toml::Value::String(a.to_string()));
    toml::Value::Array(command.to_vec()).to_string()
}

/// An app with the fake plugin as `name` (and a tool `echo`), and `more_config` in config.toml.
fn app_with(name: &str, more_config: &str) -> (App, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let mut app = App::new_with_root(home.path());
    app.load_plugins(fake_plugins(home.path(), name, more_config));
    (app, home)
}

/// The fake plugin as `name` under `home` (`config/plugins/<name>`, data in `data`), asking
/// for read-files, with `more_config` in config.toml.
pub(crate) fn fake_plugins(home: &std::path::Path, name: &str, more_config: &str) -> Plugins {
    let config = home.join("config");
    let data = home.join("data");
    let folder = config.join("plugins").join(name);
    std::fs::create_dir_all(&folder).unwrap();
    let command = fake_command();
    std::fs::write(
        folder.join("plugin.toml"),
        format!(
            "name = \"{name}\"\nversion = \"1.0\"\ncommand = {command}\npermissions = [\"read-files\"]\n\n\
             [[commands]]\nid = \"hello\"\ntitle = \"Say hello\"\nargs = \"[words]\"\n\n\
             [[commands]]\nid = \"show\"\ntitle = \"Show a page\"\n\n\
             [[commands]]\nid = \"files\"\ntitle = \"Read a file\"\n\n\
             [[commands]]\nid = \"ask\"\ntitle = \"Ask robotou\"\n\n\
             [[commands]]\nid = \"crash\"\ntitle = \"End\"\n\n\
             [[tools]]\nname = \"echo\"\ndescription = \"Says what it got\"\n\
             input_schema = {{ type = \"object\", properties = {{ x = {{ type = \"string\" }} }} }}\n"
        ),
    )
    .unwrap();
    Plugins::at(
        &config,
        &data,
        &format!("[plugins.{name}]\nwho = \"Ada\"\n{more_config}"),
    )
}

#[test]
fn quark_is_managed_as_a_bundled_plugin() {
    let mut app = App::new_default();
    for enabled in [false, true, false] {
        crate::addons::set_runtime_enabled("quark", enabled).unwrap();
        app.execute("plugins.builtin", Vec::new()).unwrap();
        let crate::modes::Mode::Context(menu) = &app.mode else {
            panic!("expected a built-in plugin picker");
        };
        let item = menu
            .items
            .iter()
            .find(|item| item.command.as_str() == "settings.show addons.quark.enabled")
            .unwrap();
        assert!(item
            .label
            .contains(if enabled { "enabled" } else { "disabled" }));
        assert_eq!(app.command_visible("drive.quark"), enabled);
    }
}

#[test]
fn builtin_plugin_menu_keeps_otp_separate_from_external_grants() {
    let mut app = App::new_default();
    for enabled in [false, true] {
        crate::addons::set_runtime_enabled("otp", enabled).unwrap();
        app.execute("plugins.builtin", Vec::new()).unwrap();
        let crate::modes::Mode::Context(menu) = &app.mode else {
            panic!("expected a built-in plugin picker");
        };
        let otp = menu
            .items
            .iter()
            .find(|item| item.command.as_str() == "settings.show addons.otp.enabled")
            .unwrap();
        assert!(otp.label.contains("OTP"));
        assert!(otp
            .label
            .contains(if enabled { "enabled" } else { "disabled" }));
        assert!(menu
            .items
            .iter()
            .all(|item| item.command.as_str().starts_with("settings.show addons.")));
        assert_eq!(crate::addons::is_enabled("otp"), enabled);
        assert!(app.plugins_running().is_empty());
    }
}

#[test]
fn a_plugin_is_enabled_once_the_user_agrees_and_its_commands_run() {
    let (mut app, home) = app_with_greet();
    assert!(
        app.registry.get("plugin.greet.hello").is_none(),
        "not enabled yet"
    );
    let err = app
        .execute("plugin.greet.hello", Vec::new())
        .unwrap_err()
        .to_string();
    assert!(err.contains("not enabled"), "{err}");

    app.execute("plugins.enable", vec!["greet".into()]).unwrap();
    let asked = crate::confirm::asked(&app);
    assert!(
        asked.contains("Enable plugin greet?")
            && asked.contains("not sandboxed")
            && asked.contains("read-files"),
        "{asked}"
    );
    assert!(app.registry.get("plugin.greet.hello").is_none());
    app.answer_confirm(true);
    assert!(
        status(&app).contains("plugin greet enabled: 5 command(s)"),
        "{}",
        status(&app)
    );
    let spec = app.registry.get("plugin.greet.hello").expect("registered");
    assert_eq!(spec.slash.as_deref(), Some("greet hello"));
    assert_eq!(spec.title, "greet: Say hello");

    // Started on its first command, with its settings.
    app.execute("plugin.greet.hello", vec!["and".into(), "Bob".into()])
        .unwrap();
    wait_status(&mut app, "greet: hello Ada and Bob");

    // Its page opens in the editor; what is not available yet is refused, and said.
    app.execute("plugin.greet.show", Vec::new()).unwrap();
    wait_status(&mut app, "greet: ok 7");
    let shown = crate::tests::screen(&mut app);
    assert!(shown.contains("shown-by-plugin-9c2"), "{shown}");
    app.execute("plugin.greet.files", Vec::new()).unwrap();
    wait_status(&mut app, "refused: cannot read x: no such file");

    // It ends: said with its log, and not started again at once.
    app.execute("plugin.greet.crash", Vec::new()).unwrap();
    wait_status(&mut app, "plugin greet ended (exit code 3)");
    let err = app
        .execute("plugin.greet.hello", Vec::new())
        .unwrap_err()
        .to_string();
    assert!(err.contains("can start again"), "{err}");
    // Reloaded, it starts again.
    app.execute("plugins.reload", vec!["greet".into()]).unwrap();
    app.execute("plugin.greet.hello", Vec::new()).unwrap();
    wait_status(&mut app, "greet: hello Ada");

    // The list says what it is.
    app.execute("plugins.list", Vec::new()).unwrap();
    let listed = crate::tests::screen(&mut app);
    assert!(listed.contains("enabled, running"), "{listed}");

    // Disabled: stopped, and its commands are gone.
    app.execute("plugins.disable", vec!["greet".into()])
        .unwrap();
    assert!(app.registry.get("plugin.greet.hello").is_none());
    assert!(app.plugins_running().is_empty());
    let log = std::fs::read_to_string(home.path().join("data/logs/plugins/greet.log")).unwrap();
    assert!(log.contains("--- ended: 3"), "{log}");
}

#[test]
fn a_plugin_asking_for_other_permissions_must_be_enabled_again() {
    let (mut app, home) = app_with("greet2", "");
    app.execute("plugins.enable", vec!["greet2".into()])
        .unwrap();
    app.answer_confirm(true);
    assert!(app.registry.get("plugin.greet2.hello").is_some());
    let manifest = home.path().join("config/plugins/greet2/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        text.replace("[\"read-files\"]", "[\"read-files\", \"run\"]"),
    )
    .unwrap();
    app.execute("plugins.reload", Vec::new()).unwrap();
    assert!(app.registry.get("plugin.greet2.hello").is_none());
    app.execute("plugins.list", Vec::new()).unwrap();
    let listed = crate::tests::screen(&mut app);
    assert!(
        listed.contains("asks for other permissions now"),
        "{listed}"
    );
    let err = app
        .execute("plugin.greet2.hello", Vec::new())
        .unwrap_err()
        .to_string();
    assert!(err.contains("not enabled"), "{err}");
}

#[test]
fn run_of_one_program_is_shown_with_what_it_does_not_hold_back() {
    let (mut app, home) = app_with_greet();
    let manifest = home.path().join("config/plugins/greet/plugin.toml");
    let text = std::fs::read_to_string(&manifest)
        .unwrap()
        .replace("[\"read-files\"]", "[\"read-files\", \"run:git\"]");
    std::fs::write(&manifest, text).unwrap();
    app.execute("plugins.enable", vec!["greet".into()]).unwrap();
    let asked = crate::confirm::asked(&app);
    assert!(
        asked.contains("read-files, run:git (git may start other programs)"),
        "{asked}"
    );
}

/// Records what the agent is answered.
struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<(bool, String)>>>);

impl robotou_core::Pane for Recorder {
    fn kind(&self) -> robotou_core::PaneKind {
        robotou_core::PaneKind::Agent
    }
    fn title(&self) -> String {
        "recorder".into()
    }
    fn render(
        &mut self,
        _: ratatui::layout::Rect,
        _: &mut ratatui::buffer::Buffer,
        _: bool,
        _: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
    }
    fn handle_event(&mut self, ev: &robotou_core::PaneEvent, _: &mut robotou_core::Ctx) {
        if let robotou_core::PaneEvent::AgentToolResult { ok, content, .. } = ev {
            self.0.lock().unwrap().push((*ok, content.clone()));
        }
    }
}

/// Calls the agent's tool `name` and waits for its answer.
fn tool_call(app: &mut App, name: &str, input: Value) -> (bool, String) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let id = app.ws.alloc_pane_id();
    app.panes.insert(id, Box::new(Recorder(seen.clone())));
    app.run_agent_tool(1, "c1".into(), name.into(), input);
    let until = Instant::now() + Duration::from_secs(20);
    while seen.lock().unwrap().is_empty() {
        app.tick();
        assert!(Instant::now() < until, "no answer to {name}");
        std::thread::sleep(Duration::from_millis(5));
    }
    app.panes.remove(&id);
    let answer = seen.lock().unwrap()[0].clone();
    answer
}

fn tool_names() -> Vec<String> {
    robotou_agent::tools::all()
        .into_iter()
        .map(|d| d.name)
        .collect()
}

#[test]
fn the_agent_uses_the_tools_of_an_mcp_server_over_http() {
    let (url, seen) = robotou_plugin::http::testing::serve(|r| {
        let result = match r.body["method"].as_str() {
            Some("initialize") => json!({"protocolVersion": "2025-06-18"}),
            Some("tools/list") => json!({"tools": [{"name": "greet"}]}),
            Some("tools/call") => json!({"content": [{"type": "text", "text":
                format!("hello {}", r.body["params"]["arguments"]["who"])}]}),
            _ => return (202, String::new(), String::new()),
        };
        let answer = json!({"jsonrpc": "2.0", "id": r.body["id"], "result": result});
        let kind = "Content-Type: application/json\r\n".to_string();
        (200, kind, answer.to_string())
    });
    let keys = tempfile::tempdir().unwrap();
    let file = keys.path().join("key");
    std::fs::write(&file, "k-77\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let file = toml::Value::String(file.to_string_lossy().into_owned());
    let config = format!("\n[mcp.webby]\nurl = \"{url}?q=hidden\"\napi_key_file = {file}\n");
    let (mut app, _home) = app_with("greet-http", &config);
    let until = Instant::now() + Duration::from_secs(20);
    while !tool_names().contains(&"mcp__webby__greet".to_string()) {
        app.tick();
        assert!(Instant::now() < until, "no tools; status: {}", status(&app));
        std::thread::sleep(Duration::from_millis(5));
    }
    let (ok, text) = tool_call(&mut app, "mcp__webby__greet", json!({"who": "Ada"}));
    assert!(ok && text == "hello \"Ada\"", "{text}");
    let seen = seen.lock().unwrap();
    assert!(seen
        .iter()
        .all(|r| r.head.contains("authorization: bearer k-77")));
    drop(seen);
    app.plugins.stop_all();
}

#[test]
fn the_agent_gets_the_tools_of_enabled_plugins_and_mcp_servers() {
    let mcp = format!(
        "\n[mcp.calc]\ncommand = {}\nenv = {{ CALC_MODE = \"exact\" }}\n",
        fake_command()
    );
    let (mut app, _home) = app_with("tooly", &mcp);

    // The MCP server starts with robotou, and its tools are listed once it answers.
    let until = Instant::now() + Duration::from_secs(20);
    while !tool_names().contains(&"mcp__calc__add".to_string()) {
        app.tick();
        assert!(Instant::now() < until, "the MCP server's tools never came");
        std::thread::sleep(Duration::from_millis(5));
    }
    let add = robotou_agent::tools::all()
        .into_iter()
        .find(|d| d.name == "mcp__calc__add")
        .unwrap();
    assert_eq!(add.risk, robotou_agent::types::Risk::Exec, "always asked");
    assert_eq!(add.schema["required"], json!(["a", "b"]));
    assert!(
        tool_names().contains(&"mcp__calc__fail".to_string()),
        "the second page's tool is listed too"
    );
    let (ok, text) = tool_call(&mut app, "mcp__calc__add", json!({"a": 2, "b": 3.5}));
    assert!(ok && text == "sum 5.5", "{text}");
    let (ok, text) = tool_call(&mut app, "mcp__calc__fail", json!({}));
    assert!(!ok && text == "it failed", "{text}");
    assert!(app
        .agent_preview("mcp__calc__add", &json!({"a": 1, "b": 2}))
        .0[0]
        .contains("add of MCP server calc"),);

    // A plugin's tools only once it is enabled; it is started for them.
    assert!(!tool_names().contains(&"plugin__tooly__echo".to_string()));
    app.execute("plugins.enable", vec!["tooly".into()]).unwrap();
    app.answer_confirm(true);
    assert!(tool_names().contains(&"plugin__tooly__echo".to_string()));
    let (ok, text) = tool_call(&mut app, "plugin__tooly__echo", json!({"x": "hi"}));
    assert!(ok, "{text}");
    assert_eq!(text, "echo {\"x\":\"hi\"}\n[image content not shown]");
    app.execute("plugins.disable", vec!["tooly".into()])
        .unwrap();
    assert!(!tool_names().contains(&"plugin__tooly__echo".to_string()));
    let (ok, text) = tool_call(&mut app, "plugin__tooly__echo", json!({}));
    assert!(!ok && text.contains("not enabled"), "{text}");
    assert!(app.plugins_running().contains(&"mcp:calc".to_string()));
    // `plugin reload calc` stops the MCP server; its next tool call starts it again.
    app.execute("plugins.reload", vec!["calc".into()]).unwrap();
    assert!(!app.plugins_running().contains(&"mcp:calc".to_string()));
    let (ok, text) = tool_call(&mut app, "mcp__calc__add", json!({"a": 1, "b": 1}));
    assert!(ok && text == "sum 2", "{text}");
    app.plugins.stop_all();
    robotou_agent::tools::set_extra("mcp:calc", Vec::new());
}

/// Asks robotou `method` through the plugin's `ask` command.
pub(crate) fn ask(app: &mut App, plugin: &str, method: &str, params: Value) {
    app.execute(
        &format!("plugin.{plugin}.ask"),
        vec![method.into(), params.to_string()],
    )
    .unwrap();
}

#[test]
fn a_plugin_reads_writes_and_runs_as_its_permissions_allow() {
    let (mut app, home) = app_with("works", "");
    let root = home.path().to_path_buf();
    let (_run, link) = crate::agent_remote::server_for_tests();
    app.local_link = Some(link);
    std::fs::write(root.join("notes.txt"), "line one\nline two\n").unwrap();
    app.execute("plugins.enable", vec!["works".into()]).unwrap();
    app.answer_confirm(true);

    // read-files: it searches, reads and lists the workspace's files.
    ask(&mut app, "works", "files/search", json!({"pattern": "two"}));
    wait_status(&mut app, "notes.txt");
    ask(
        &mut app,
        "works",
        "files/read",
        json!({"path": "notes.txt"}),
    );
    wait_status(
        &mut app,
        &json!({"text": "line one\nline two\n"}).to_string(),
    );
    ask(&mut app, "works", "files/list", json!({}));
    wait_status(
        &mut app,
        &json!({"entries": ["config/", "data/", "notes.txt"]}).to_string(),
    );
    ask(
        &mut app,
        "works",
        "files/read",
        json!({"path": "../outside"}),
    );
    wait_status(&mut app, "refused: ");
    // Not without the permission.
    ask(
        &mut app,
        "works",
        "files/write",
        json!({"path": "a", "text": "b"}),
    );
    wait_status(
        &mut app,
        "refused: files/write needs the permission write-files",
    );
    ask(
        &mut app,
        "works",
        "process/run",
        json!({"command": "git --version"}),
    );
    wait_status(
        &mut app,
        "refused: process/run of \"git --version\" needs the permission run",
    );
    assert!(!root.join("a").exists());

    // The editor: open a file at a line; the active one is that file.
    ask(
        &mut app,
        "works",
        "editor/open",
        json!({"path": "notes.txt", "line": 2}),
    );
    wait_status(&mut app, "ok 107 {}");
    ask(&mut app, "works", "editor/active", json!({}));
    wait_status(
        &mut app,
        &json!({"line": 2, "path": "notes.txt", "selection": null}).to_string(),
    );

    // Asking for more: enabled again, then it writes, edits and runs git, and hears events.
    let manifest = root.join("config/plugins/works/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap().replace(
        "permissions = [\"read-files\"]",
        "permissions = [\"read-files\", \"write-files\", \"run:git\"]\nevents = [\"saved\", \"changed\"]",
    );
    std::fs::write(&manifest, text).unwrap();
    app.execute("plugins.reload", vec!["works".into()]).unwrap();
    app.execute("plugins.enable", vec!["works".into()]).unwrap();
    app.answer_confirm(true);
    ask(
        &mut app,
        "works",
        "files/write",
        json!({"path": "made.txt", "text": "made here\n"}),
    );
    wait_status(&mut app, "ok 101 {}");
    assert_eq!(
        std::fs::read_to_string(root.join("made.txt")).unwrap(),
        "made here\n"
    );
    ask(
        &mut app,
        "works",
        "editor/edit",
        json!({"path": "made.txt", "old": "made", "new": "written"}),
    );
    wait_status(&mut app, "ok 102 {}");
    app.execute("editor.save_all", Vec::new()).ok();
    let until = Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(root.join("made.txt")).unwrap() != "written here\n" {
        app.tick();
        assert!(Instant::now() < until, "the edit was not saved");
        std::thread::sleep(Duration::from_millis(5));
    }
    ask(
        &mut app,
        "works",
        "process/run",
        json!({"command": "git --version"}),
    );
    wait_status(&mut app, "git version");
    ask(
        &mut app,
        "works",
        "process/run",
        json!({"command": "git --version && whoami"}),
    );
    wait_status(&mut app, "refused: process/run of");

    // Events: the files' watch, and a save in the editor.
    let notes = root.join("notes.txt").to_string_lossy().into_owned();
    app.execute("files.changed", vec![notes.clone()]).unwrap();
    wait_status(
        &mut app,
        &format!("heard event/changed {}", json!({"paths": ["notes.txt"]})),
    );
    app.process_requests(vec![robotou_core::Request::FileSaved(notes.into())]);
    wait_status(
        &mut app,
        &format!("heard event/saved {}", json!({"path": "notes.txt"})),
    );
    app.plugins.stop_all();
}

/// A Python 3 to run the sample plugin with, if this machine has one.
fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|p| {
        std::process::Command::new(p)
            .args(["-c", "import sys; assert sys.version_info >= (3, 8)"])
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

#[test]
fn the_sample_plugin_lists_todos_and_answers_the_agent() {
    let Some(python) = python() else {
        eprintln!("no Python 3: the sample plugin is not tried");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let folder = root.join("config/plugins/todos");
    std::fs::create_dir_all(&folder).unwrap();
    let sample =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/todos");
    std::fs::copy(sample.join("todos.py"), folder.join("todos.py")).unwrap();
    let manifest = std::fs::read_to_string(sample.join("plugin.toml"))
        .unwrap()
        .replace(
            "command = [\"python3\", \"todos.py\"]",
            &format!("command = [\"{python}\", \"todos.py\"]"),
        );
    std::fs::write(folder.join("plugin.toml"), manifest).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "fn a() {}\n// TODO: sample-todo-41\n",
    )
    .unwrap();
    let mut app = App::new_with_root(root);
    let (_run, link) = crate::agent_remote::server_for_tests();
    app.local_link = Some(link);
    app.load_plugins(Plugins::at(&root.join("config"), &root.join("data"), ""));
    app.execute("plugins.enable", vec!["todos".into()]).unwrap();
    app.answer_confirm(true);
    assert!(tool_names().contains(&"plugin__todos__find_todos".to_string()));

    // Its command shows a page of them.
    app.execute("plugin.todos.list", Vec::new()).unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        app.tick();
        let shown = crate::tests::screen(&mut app);
        if shown.contains("src/lib.rs:2: // TODO: sample-todo-41") {
            break;
        }
        assert!(
            Instant::now() < until,
            "no page of TODOs: {shown}\n{}",
            status(&app)
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Its tool answers the agent.
    let (ok, text) = tool_call(&mut app, "plugin__todos__find_todos", json!({"dir": "src"}));
    assert!(
        ok && text.contains("src/lib.rs:2: // TODO: sample-todo-41"),
        "{text}"
    );

    // It hears a save.
    let lib = root.join("src/lib.rs");
    app.process_requests(vec![robotou_core::Request::FileSaved(lib)]);
    wait_status(&mut app, "todos: src/lib.rs: 1 TODO(s) left");
    app.plugins.stop_all();
}

#[test]
fn a_plugin_asks_the_user_to_pick_in_the_palette() {
    let (mut app, _home) = app_with("picky", "");
    app.execute("plugins.enable", vec!["picky".into()]).unwrap();
    app.answer_confirm(true);
    let items = json!({"title": "Which branch?", "items": ["main", "feature x"]});
    ask(&mut app, "picky", "ui/pick", items.clone());
    let until = Instant::now() + Duration::from_secs(20);
    while !matches!(app.mode, crate::modes::Mode::Palette(_)) {
        app.tick();
        assert!(Instant::now() < until, "the palette never opened");
        std::thread::sleep(Duration::from_millis(5));
    }
    let crate::modes::Mode::Palette(st) = &app.mode else {
        unreachable!()
    };
    let labels: Vec<&str> = st.rows.iter().map(|r| r.label.as_str()).collect();
    assert_eq!(labels, ["main", "feature x"]);
    assert_eq!(st.signature.as_deref(), Some("Which branch?"));
    // Chosen (as Enter on its row runs it): the plugin hears which.
    app.mode = crate::modes::Mode::Normal;
    app.execute("plugins.picked", vec!["feature x".into()])
        .unwrap();
    wait_status(
        &mut app,
        &format!("ok 101 {}", json!({"choice": "feature x", "index": 1})),
    );
    // Closed without a choice: null.
    ask(&mut app, "picky", "ui/pick", items);
    let until = Instant::now() + Duration::from_secs(20);
    while app.plugins.picking.is_none() {
        app.tick();
        assert!(Instant::now() < until, "never asked");
        std::thread::sleep(Duration::from_millis(5));
    }
    app.mode = crate::modes::Mode::Normal;
    wait_status(&mut app, &format!("ok 102 {}", json!({"choice": null})));
    let err = app
        .execute("plugins.picked", vec!["main".into()])
        .unwrap_err()
        .to_string();
    assert!(err.contains("no plugin is asking"), "{err}");
    // The plugin ends while it asks: the question goes with it.
    ask(
        &mut app,
        "picky",
        "ui/pick",
        json!({"title": "Still there?", "items": ["yes"]}),
    );
    let until = Instant::now() + Duration::from_secs(20);
    while app.plugins.picking.is_none() {
        app.tick();
        assert!(Instant::now() < until, "never asked");
        std::thread::sleep(Duration::from_millis(5));
    }
    app.execute("plugin.picky.crash", Vec::new()).unwrap();
    wait_status(&mut app, "plugin picky ended");
    assert!(app.plugins.picking.is_none());
    assert!(matches!(app.mode, crate::modes::Mode::Normal));
    app.plugins.stop_all();
}

#[test]
fn mcp_test_tries_a_server_as_config_toml_has_it_now() {
    let (mut app, home) = app_with("greet", "");
    let missing = home.path().join("no-such-program");
    let missing = toml::Value::String(missing.to_string_lossy().into_owned());
    // Added after robotou started; one that is off is tested too.
    std::fs::write(
        home.path().join("config/config.toml"),
        format!(
            "[mcp.later]\ncommand = {}\nenabled = false\n[mcp.gone]\ncommand = [{missing}]\n",
            fake_command()
        ),
    )
    .unwrap();
    app.execute("plugins.test_mcp", vec!["later".into()])
        .unwrap();
    let err = app
        .execute("plugins.test_mcp", vec!["gone".into()])
        .unwrap_err();
    assert!(err.to_string().contains("later is being tested"), "{err}");
    // Both pages of its tools.
    wait_status(&mut app, "MCP server later works; tools: 2 (add, fail)");
    assert!(app.plugins_running().is_empty(), "only tried");
    assert!(!tool_names().iter().any(|n| n.starts_with("mcp__later__")));

    app.execute("plugins.test_mcp", vec!["gone".into()])
        .unwrap();
    wait_status(&mut app, "MCP server gone does not work: cannot start");
    let err = app
        .execute("plugins.test_mcp", vec!["other".into()])
        .unwrap_err();
    assert!(err.to_string().contains("no MCP server named other"));
}

#[test]
fn quark_paths_need_explicit_permissions_even_with_workspace_file_access() {
    let (mut app, _home) = app_with("works", "");
    app.execute("plugins.enable", vec!["works".into()]).unwrap();
    app.answer_confirm(true);
    ask(&mut app, "works", "files/list", json!({"dir":"quark:/"}));
    wait_status(&mut app, "quark-read");
    ask(
        &mut app,
        "works",
        "files/write",
        json!({"path":"quark:/test","text":"x"}),
    );
    wait_status(&mut app, "quark-write");
}

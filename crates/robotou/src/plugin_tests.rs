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
                    Some("crash") => std::process::exit(3),
                    _ => {}
                }
                say(json!({"jsonrpc": "2.0", "id": id, "result": {}}));
            }
            // As an MCP server.
            Some("notifications/initialized") => {}
            Some("tools/list") => say(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                {"name": "add", "description": "Adds two numbers",
                 "inputSchema": {"type": "object", "properties": {
                     "a": {"type": "number"}, "b": {"type": "number"}}, "required": ["a", "b"]}},
                {"name": "fail", "description": "Fails"}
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
            Some(_) => {}
            // An answer of robotou's: told back.
            None => {
                let what = match &message["error"] {
                    Value::Null => format!("ok {}", message["id"]),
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
fn wait_status(app: &mut App, text: &str) {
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
    let config = home.path().join("config");
    let data = home.path().join("data");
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
             [[commands]]\nid = \"crash\"\ntitle = \"End\"\n\n\
             [[tools]]\nname = \"echo\"\ndescription = \"Says what it got\"\n\
             input_schema = {{ type = \"object\", properties = {{ x = {{ type = \"string\" }} }} }}\n"
        ),
    )
    .unwrap();
    let mut app = App::new_with_root(home.path());
    app.load_plugins(Plugins::at(
        &config,
        &data,
        &format!("[plugins.{name}]\nwho = \"Ada\"\n{more_config}"),
    ));
    (app, home)
}

#[test]
fn a_plugin_is_enabled_on_the_second_ask_and_its_commands_run() {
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
    let asked = status(&app);
    assert!(
        asked.contains("not sandboxed")
            && asked.contains("read-files")
            && asked.contains("run it again"),
        "{asked}"
    );
    assert!(app.registry.get("plugin.greet.hello").is_none());
    app.execute("plugins.enable", vec!["greet".into()]).unwrap();
    assert!(
        status(&app).contains("plugin greet enabled: 4 command(s)"),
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
    wait_status(&mut app, "refused: files/read is not available yet");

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
    app.execute("plugins.enable", vec!["greet2".into()])
        .unwrap();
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

/// Records what the agent is answered.
struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<(bool, String)>>>);

impl robotou_core::Pane for Recorder {
    fn kind(&self) -> robotou_core::PaneKind {
        robotou_core::PaneKind::Agent
    }
    fn title(&self) -> String {
        "recorder".into()
    }
    fn render(&mut self, _: ratatui::layout::Rect, _: &mut ratatui::buffer::Buffer, _: bool) {}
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
    let (ok, text) = tool_call(&mut app, "mcp__calc__add", json!({"a": 2, "b": 3.5}));
    assert!(ok && text == "sum 5.5", "{text}");
    let (ok, text) = tool_call(&mut app, "mcp__calc__fail", json!({}));
    assert!(!ok && text == "it failed", "{text}");
    assert!(
        app.agent_preview("mcp__calc__add", &json!({"a": 1, "b": 2}))[0]
            .contains("add of MCP server calc"),
    );

    // A plugin's tools only once it is enabled; it is started for them.
    assert!(!tool_names().contains(&"plugin__tooly__echo".to_string()));
    app.execute("plugins.enable", vec!["tooly".into()]).unwrap();
    app.execute("plugins.enable", vec!["tooly".into()]).unwrap();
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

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
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join("config");
    let data = home.path().join("data");
    let folder = config.join("plugins").join("greet");
    std::fs::create_dir_all(&folder).unwrap();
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
    let command = toml::Value::Array(command.to_vec()).to_string();
    std::fs::write(
        folder.join("plugin.toml"),
        format!(
            "name = \"greet\"\nversion = \"1.0\"\ncommand = {command}\npermissions = [\"read-files\"]\n\n\
             [[commands]]\nid = \"hello\"\ntitle = \"Say hello\"\nargs = \"[words]\"\n\n\
             [[commands]]\nid = \"show\"\ntitle = \"Show a page\"\n\n\
             [[commands]]\nid = \"files\"\ntitle = \"Read a file\"\n\n\
             [[commands]]\nid = \"crash\"\ntitle = \"End\"\n"
        ),
    )
    .unwrap();
    let mut app = App::new_with_root(home.path());
    app.load_plugins(Plugins::at(
        &config,
        &data,
        "[plugins.greet]\nwho = \"Ada\"\n",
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
    let (mut app, home) = app_with_greet();
    app.execute("plugins.enable", vec!["greet".into()]).unwrap();
    app.execute("plugins.enable", vec!["greet".into()]).unwrap();
    assert!(app.registry.get("plugin.greet.hello").is_some());
    let manifest = home.path().join("config/plugins/greet/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        text.replace("[\"read-files\"]", "[\"read-files\", \"run\"]"),
    )
    .unwrap();
    app.execute("plugins.reload", Vec::new()).unwrap();
    assert!(app.registry.get("plugin.greet.hello").is_none());
    app.execute("plugins.list", Vec::new()).unwrap();
    let listed = crate::tests::screen(&mut app);
    assert!(
        listed.contains("asks for other permissions now"),
        "{listed}"
    );
    let err = app
        .execute("plugin.greet.hello", Vec::new())
        .unwrap_err()
        .to_string();
    assert!(err.contains("not enabled"), "{err}");
}

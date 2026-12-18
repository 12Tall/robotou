//! Public-API regression for a daemon whose PATH predates fnm shell initialization.
//! Linux fixture only: /bin/sh and /usr/bin/python3 impersonate Node/npm, without downloads.
//! The fake package implements initialize/shutdown, not real Bash-LSP functionality.
//! Run this unchanged on HEAD for the red comparison. No newly introduced API is used.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use robotou_lsp::install::{self, Platform};
use robotou_lsp::process::{Process, Started};
use robotou_remote::lsp_install::{install_on_host, resolve_on_host};
use robotou_remote::server_files::Link;
use robotou_remote::{server_process, HostLink};
use robotou_server::{Client, Place};
use serde_json::{json, Value};

const CHILD: &str = "npm_environment_fixture_child";
const HOME: &str = "home ' with \" spaces";
const DATA: &str = "data ' with \" spaces";
const FNM: &str = "fnm ' with \" $spaces";
const TARGET: &str = "node_modules/bash-language-server/out/cli ' \" $.js";
const PRESERVED: &str = "unchanged ' \" $HOME; not shell code";
const ARGS: &[&str] = &[
    "start",
    "two words",
    "single'and\"double",
    "",
    "$(printf injected);$HOME",
    "line\nbreak",
];

const NODE: &str = r#"#!/bin/sh
if [ "$1" = --version ]; then printf 'v22.14.0\n'; exit 0; fi
LSP_FIXTURE_NODE=$0
export LSP_FIXTURE_NODE
exec /usr/bin/python3 -I -B "$@"
"#;

// Model the reported Bash login shell without reading /etc/profile or real dotfiles,
// or replacing the deliberately minimal PATH. Bash returns 1 for a missing command -v;
// dash returns 127, which the existing remote resolver treats as an uncertain lookup.
const SHELL: &str = r#"#!/bin/sh
[ "$#" = 2 ] && [ "$1" = -lc ] || exit 90
[ "$PATH" = "$LSP_FIXTURE_ROOT/minimal" ] || exit 91
exec /bin/bash --noprofile --norc -c "$2"
"#;

const NPM: &str = r#"#!/usr/bin/env node
import json, os, pathlib, signal, sys
signal.alarm(10)
fixture = pathlib.Path(os.environ['LSP_FIXTURE_ROOT'])
assert pathlib.Path(os.environ['LSP_FIXTURE_NODE']) == pathlib.Path(__file__).resolve().parents[4] / 'bin/node'
if sys.argv[1:] == ['--version']:
    print('10.9.2')
    sys.exit(0)
args = sys.argv[1:]
assert len(args) == 6, args
assert args[:4] == ['install', '--no-audit', '--no-fund', '--prefix'], args
assert args[5] == 'bash-language-server@5.4.3', args
stage = pathlib.Path(args[4])
base = fixture / 'custom tools' if (fixture / 'config/robotou/config.toml').exists() else pathlib.Path(os.environ['XDG_DATA_HOME']) / 'robotou/lsp'
final = base / 'bash-language-server/5.4.3'
assert stage.is_absolute() and stage.parent == final.parent and stage != final
assert not final.exists(), 'installation must be staged, not written into the final root'
target = stage / os.environ['LSP_FIXTURE_TARGET']
target.parent.mkdir(parents=True)
target.write_bytes((fixture / 'package-source').read_bytes())
target.chmod(0o755)
bins = stage / 'node_modules/.bin'
bins.mkdir()
(bins / 'bash-language-server').symlink_to(os.path.relpath(target, bins))
receipt = dict(args=args, node=os.environ['LSP_FIXTURE_NODE'], path=os.environ['PATH'],
               home=os.environ['HOME'], preserved=os.environ['LSP_FIXTURE_PRESERVED'])
(stage / 'install-receipt.json').write_text(json.dumps(receipt))
with (fixture / 'npm-installs').open('a') as log:
    log.write('bash-language-server@5.4.3\n')
"#;

const PACKAGE: &str = r#"#!/usr/bin/env node
import json, os, pathlib, signal, sys
signal.alarm(10)
def receive():
    size = None
    while True:
        line = sys.stdin.buffer.readline()
        assert line, 'unexpected EOF'
        if line == b'\r\n':
            break
        name, value = line.decode('ascii').split(':', 1)
        if name.lower() == 'content-length':
            size = int(value.strip())
    assert size is not None and 0 < size < 65536
    body = sys.stdin.buffer.read(size)
    assert len(body) == size
    return json.loads(body)
def reply(identifier, result):
    body = json.dumps(dict(jsonrpc='2.0', id=identifier, result=result)).encode('utf-8')
    sys.stdout.buffer.write(('Content-Length: %d\r\n\r\n' % len(body)).encode('ascii') + body)
    sys.stdout.buffer.flush()
request = receive()
assert request['jsonrpc'] == '2.0' and request['method'] == 'initialize'
assert request['params']['capabilities'] == {}
evidence = dict(args=sys.argv[1:], node=os.environ['LSP_FIXTURE_NODE'],
                script=str(pathlib.Path(__file__).resolve()), cwd=os.getcwd(),
                path=os.environ['PATH'], home=os.environ['HOME'],
                preserved=os.environ['LSP_FIXTURE_PRESERVED'], fnm=os.environ.get('FNM_DIR'))
reply(request['id'], dict(capabilities={}, serverInfo=dict(name='hermetic-bash-fixture'),
                          fixture=evidence))
assert receive()['method'] == 'initialized'
request = receive()
assert request['method'] == 'shutdown'
reply(request['id'], None)
assert receive()['method'] == 'exit'
"#;

fn executable(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

// Include names, modes, and symlink destinations; never follow links out of the fixture.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (u32, Vec<u8>)> {
    fn visit(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, (u32, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let bytes = if meta.file_type().is_symlink() {
                fs::read_link(&path)
                    .unwrap()
                    .as_os_str()
                    .as_encoded_bytes()
                    .to_vec()
            } else if meta.is_file() {
                fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            files.insert(
                path.strip_prefix(root).unwrap().to_path_buf(),
                (meta.permissions().mode(), bytes),
            );
            if meta.is_dir() {
                visit(root, &path, files);
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

#[test]
fn fnm_default_installs_and_reopens_over_the_server_with_no_path_node() {
    exercise(false, false);
}

#[test]
fn custom_lsp_root_is_used_for_install_reopen_launch_and_uninstall() {
    exercise(true, false);
}

#[test]
fn linked_default_root_preserves_legacy_discovery() {
    exercise(false, true);
}

fn exercise(custom: bool, linked: bool) {
    assert!(
        Path::new("/usr/bin/python3").is_file(),
        "fixture needs system Python"
    );
    // Only non-secret environment names are inspected in the parent, never real dotfiles.
    let keys = [
        "HOME",
        "PATH",
        "FNM_DIR",
        "XDG_DATA_HOME",
        "ROBOTOU_HOME",
        "SHELL",
    ];
    let environment: Vec<_> = keys.iter().map(std::env::var_os).collect();
    // Keep the Unix socket path short even when the caller has a long TMPDIR.
    let temp = tempfile::Builder::new()
        .prefix("lsp-env-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = temp.path();
    for dir in [HOME, DATA, "minimal", "tmp", "config", "cache", "workspace"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for name in [".profile", ".bashrc", ".bash_profile", ".zshrc"] {
        fs::write(
            root.join(HOME).join(name),
            "printf sourced > \"$HOME/dotfile-was-sourced\"\n",
        )
        .unwrap();
    }
    fs::write(
        root.join(HOME).join(".npmrc"),
        "# fixture only; no credentials\n",
    )
    .unwrap();
    symlink("/bin/sh", root.join("minimal/sh")).unwrap();
    executable(&root.join("fixture-shell"), SHELL);
    fs::write(root.join("package-source"), PACKAGE).unwrap();
    let installation = root.join(FNM).join("node-versions/v22.14.0/installation");
    executable(&installation.join("bin/node"), NODE);
    executable(
        &installation.join("lib/node_modules/npm/bin/npm-cli.js"),
        NPM,
    );
    symlink(
        "../lib/node_modules/npm/bin/npm-cli.js",
        installation.join("bin/npm"),
    )
    .unwrap();
    let aliases = root.join(FNM).join("aliases");
    fs::create_dir_all(&aliases).unwrap();
    // The observed fnm layout, NOT aliases/default/installation/bin.
    symlink(
        "../node-versions/v22.14.0/installation",
        aliases.join("default"),
    )
    .unwrap();
    assert!(aliases.join("default/bin/node").is_file());
    assert!(!aliases.join("default/installation").exists());
    let home_before = snapshot(&root.join(HOME));
    let runtime_before = snapshot(&installation);

    if custom {
        fs::create_dir_all(root.join("config/robotou")).unwrap();
        fs::write(
            root.join("config/robotou/config.toml"),
            format!(
                "[lsp]\ninstall_root = '{}'\n",
                root.join("custom tools").display()
            ),
        )
        .unwrap();
        fs::write(
            root.join("workspace/config.toml"),
            "[lsp]\ninstall_root = '/workspace-override'",
        )
        .unwrap();
    }
    if linked {
        fs::create_dir_all(root.join(DATA).join("robotou")).unwrap();
        let external = root.join("other disk");
        fs::create_dir(&external).unwrap();
        symlink(external, root.join(DATA).join("robotou/lsp")).unwrap();
    }
    run_child(root, "install");
    if linked {
        let dir = install::install_dir(&root.join("other disk"), install::spec("bash").unwrap());
        fs::remove_file(dir.join(".robotou-installed-v1")).unwrap();
    }
    let installed_before = snapshot(&root.join(DATA));
    assert_eq!(snapshot(&root.join(HOME)), home_before);
    assert_eq!(snapshot(&installation), runtime_before);
    assert_eq!(
        fs::read_link(aliases.join("default")).unwrap(),
        Path::new("../node-versions/v22.14.0/installation")
    );
    // A separate process and daemon must reopen the published install without even FNM_DIR
    // or its default alias. Only the canonical existing runtime remains.
    fs::remove_file(aliases.join("default")).unwrap();
    run_child(root, "reopen");
    assert_eq!(snapshot(&root.join(DATA)), installed_before);
    assert_eq!(snapshot(&root.join(HOME)), home_before);
    assert_eq!(snapshot(&installation), runtime_before);
    assert_eq!(
        fs::read_to_string(root.join("npm-installs")).unwrap(),
        "bash-language-server@5.4.3\n"
    );
    assert!(!root.join("run/server.sock").exists());
    assert!(!root.join("run/server.token").exists());
    assert_eq!(
        keys.iter().map(std::env::var_os).collect::<Vec<_>>(),
        environment
    );
}

fn run_child(root: &Path, phase: &str) {
    let log_path = root.join(format!("{phase}.log"));
    let log = fs::File::create(&log_path).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--ignored",
            "--exact",
            CHILD,
            "--nocapture",
            "--test-threads=1",
        ])
        .current_dir(root)
        .env_clear()
        .env("HOME", root.join(HOME))
        .env("XDG_DATA_HOME", root.join(DATA))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("TMPDIR", root.join("tmp"))
        .env("PATH", root.join("minimal"))
        .env("SHELL", root.join("fixture-shell"))
        .env("LANG", "C.UTF-8")
        .env("LSP_FIXTURE_ROOT", root)
        .env("LSP_FIXTURE_PHASE", phase)
        .env("LSP_FIXTURE_TARGET", TARGET)
        .env("LSP_FIXTURE_PRESERVED", PRESERVED)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log));
    if phase == "install" {
        command.env("FNM_DIR", root.join(FNM));
    }
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            // Fake npm/server have their own ten-second alarms and never fork descendants.
            panic!(
                "{phase} helper timed out:\n{}",
                fs::read_to_string(log_path).unwrap()
            );
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "{phase} helper failed:\n{}",
        fs::read_to_string(log_path).unwrap()
    );
}

struct TestServer {
    place: Place,
    done: Receiver<Result<(), String>>,
    thread: Option<JoinHandle<()>>,
}

impl TestServer {
    fn start(root: &Path) -> Self {
        let place = Place::at(root.join("run"));
        let serve_at = place.clone();
        let (ready, started) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let thread = thread::spawn(move || {
            let result = robotou_server::daemon::serve(&serve_at, Duration::from_secs(30), || {
                let _ = ready.send(());
            })
            .map_err(|error| error.to_string());
            let _ = finished.send(result);
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        Self {
            place,
            done,
            thread: Some(thread),
        }
    }

    fn stop(&mut self) -> Result<(), String> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        // Stop ONLY this disposable Place; bound even a broken stop RPC.
        let place = self.place.clone();
        thread::spawn(move || {
            if let Ok(client) = Client::connect(&place) {
                let _ = client.stop();
            }
        });
        self.done
            .recv_timeout(Duration::from_secs(5))
            .map_err(|e| e.to_string())??;
        thread
            .join()
            .map_err(|_| "fixture daemon panicked".to_string())
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[test]
#[ignore = "subprocess helper; invoked only by the environment regression"]
fn npm_environment_fixture_child() {
    let root = PathBuf::from(std::env::var_os("LSP_FIXTURE_ROOT").expect("fixture child only"));
    assert_eq!(std::env::current_dir().unwrap(), root);
    let phase = std::env::var("LSP_FIXTURE_PHASE").unwrap();
    assert!(matches!(phase.as_str(), "install" | "reopen"));
    let before: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    let mut server = TestServer::start(&root);
    let place = server.place.clone();
    let link = HostLink::new(move || Client::connect(&place).map(Link::client));
    let (client, _) = link.client().unwrap();
    assert!(client.can(robotou_server::proto::CAN_LSP_INSTALL));
    let data = root.join(DATA).join("robotou");
    let info = client.info().unwrap();
    assert_eq!(Path::new(&info.data_dir), data);
    assert_eq!(Path::new(&info.home), root.join(HOME));
    if phase == "install"
        && !root.join("config/robotou/config.toml").exists()
        && !data.join("lsp").is_symlink()
    {
        use robotou_server::proto::Op;
        let downloads = data.join("lsp/.downloads");
        fs::create_dir_all(&downloads).unwrap();
        let asset =
            install::release_asset(install::spec("rust").unwrap(), &Platform::current()).unwrap();
        let name = asset.url.rsplit('/').next().unwrap();
        let token = "a".repeat(32);
        let source = downloads.join(format!("{name}-{token}.part"));
        fs::write(&source, b"truncated").unwrap();
        let submit = |token: String| {
            client.request(Op::LspInstall {
                language: "rust".into(),
                token,
                source: Some(source.to_string_lossy().into_owned()),
            })
        };
        assert!(submit("b".repeat(32)).is_err());
        assert!(source.exists(), "unrelated file must be retained");
        assert!(submit(token).is_err());
        assert!(!source.exists(), "failed owned upload must be discarded");
    }
    let workspace = root.join("workspace");
    let workspace = workspace.to_str().unwrap();
    // Observe the daemon's actual environment, not just the installer's discovery helper.
    let missing = client
        .run(
            &[
                "/bin/sh".into(),
                "-c".into(),
                "command -v node || command -v npm".into(),
            ],
            workspace,
            &BTreeMap::new(),
            &[],
            Duration::from_secs(2),
        )
        .unwrap();
    assert!(matches!(missing.code, Some(1 | 127)));
    assert!(missing.stdout.is_empty());
    let spec = install::spec("bash").unwrap();
    assert_eq!(spec.version, "5.4.3");
    let custom = root.join("config/robotou/config.toml").exists();
    let base = if custom {
        root.join("custom tools")
    } else {
        data.join("lsp")
    };
    assert_eq!(info.lsp_root.as_deref(), base.to_str());
    let final_dir = install::install_dir(&base, spec);
    let executable = final_dir.join(install::executable_relative(spec, &Platform::current()));
    if phase == "install" {
        assert!(!final_dir.exists());
        let stale = final_dir.with_extension(format!("part-{}-1", std::process::id()));
        if custom {
            fs::create_dir_all(&stale).unwrap();
            fs::write(stale.join("keep"), b"existing").unwrap();
        }
        let installed = install_on_host(&link, "bash", &AtomicBool::new(false))
            .expect("server-backed Bash installation must discover the existing fnm default");
        assert_eq!(Path::new(&installed), final_dir);
        if custom {
            assert_eq!(fs::read(stale.join("keep")).unwrap(), b"existing");
            // Move only the fixture out of the way before checking for
            // any new staging debris left by the installer.
            fs::rename(&stale, root.join("preserved-stale-directory")).unwrap();
        }
    } else {
        assert!(std::env::var_os("FNM_DIR").is_none());
        assert!(!root.join(FNM).join("aliases/default").exists());
    }
    let receipt: Value =
        serde_json::from_slice(&fs::read(final_dir.join("install-receipt.json")).unwrap()).unwrap();
    let stage = Path::new(receipt["args"][4].as_str().unwrap());
    assert_ne!(stage, final_dir);
    assert_eq!(stage.parent(), final_dir.parent());
    assert!(!stage.exists(), "staging must have been renamed away");
    assert_eq!(
        receipt["args"],
        json!([
            "install",
            "--no-audit",
            "--no-fund",
            "--prefix",
            stage,
            "bash-language-server@5.4.3"
        ])
    );
    let node = root
        .join(FNM)
        .join("node-versions/v22.14.0/installation/bin/node");
    assert_eq!(receipt["node"], json!(node));
    assert_eq!(receipt["home"], json!(root.join(HOME)));
    assert_eq!(receipt["preserved"], PRESERVED);
    assert!(receipt["path"]
        .as_str()
        .unwrap()
        .ends_with(root.join("minimal").to_str().unwrap()));
    let siblings: Vec<_> = fs::read_dir(final_dir.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(siblings.as_slice(), std::slice::from_ref(&final_dir));
    assert_eq!(
        fs::read_to_string(final_dir.join(TARGET)).unwrap(),
        PACKAGE,
        "the npm .bin symlink target must not be overwritten"
    );
    assert_ne!(
        fs::metadata(&executable).unwrap().permissions().mode() & 0o111,
        0
    );
    let stage_bytes = stage.as_os_str().as_encoded_bytes();
    for (path, (_, bytes)) in snapshot(&final_dir) {
        if path != Path::new("install-receipt.json") {
            assert!(
                !bytes.windows(stage_bytes.len()).any(|s| s == stage_bytes),
                "persisted staging reference in {}",
                path.display()
            );
        }
    }
    let resolved = resolve_on_host(&link, workspace, "bash", "bash-language-server", true)
        .unwrap()
        .expect("published executable must be rediscovered");
    assert_eq!(Path::new(&resolved), executable);
    let mut argv = vec![resolved];
    argv.extend(ARGS.iter().map(|arg| (*arg).to_string()));
    let evidence =
        handshake(server_process::start_on_host(&link, &argv, workspace, false).unwrap());
    assert_eq!(evidence["args"], json!(ARGS));
    assert_eq!(evidence["node"], json!(node));
    assert_eq!(
        evidence["script"],
        json!(final_dir.join(TARGET).canonicalize().unwrap())
    );
    assert_eq!(evidence["home"], json!(root.join(HOME)));
    assert_eq!(evidence["cwd"], workspace);
    assert_eq!(evidence["preserved"], PRESERVED);
    assert!(evidence["path"]
        .as_str()
        .unwrap()
        .ends_with(root.join("minimal").to_str().unwrap()));
    if phase == "reopen" {
        assert!(evidence["fnm"].is_null());
        if base.is_symlink() {
            assert!(robotou_remote::lsp_install::uninstall_on_host(&link, "bash").is_err());
            assert!(executable.is_file());
        }
        if custom {
            assert!(base.join(".locks/bash-language-server").exists());
            assert!(!data.join("lsp").exists());
            robotou_remote::lsp_install::uninstall_on_host(&link, "bash").unwrap();
            assert!(!final_dir.exists());
            assert!(
                resolve_on_host(&link, workspace, "bash", "bash-language-server", true)
                    .unwrap()
                    .is_none()
            );
            fs::create_dir_all(&final_dir).unwrap();
            fs::write(final_dir.join("mine"), "keep").unwrap();
            assert!(robotou_remote::lsp_install::uninstall_on_host(&link, "bash").is_err());
            assert!(final_dir.join("mine").exists());
        }
    }
    assert_eq!(
        std::env::vars_os().collect::<BTreeMap<_, _>>(),
        before,
        "daemon environment must not change"
    );
    drop(client);
    drop(link);
    server.stop().unwrap();
}

fn send(output: &mut dyn Write, message: Value) {
    let body = serde_json::to_vec(&message).unwrap();
    write!(output, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
    output.write_all(&body).unwrap();
    output.flush().unwrap();
}

fn receive(input: &mut impl BufRead) -> Value {
    let mut length = None;
    for _ in 0..16 {
        let mut line = String::new();
        assert_ne!(
            input.read_line(&mut line).unwrap(),
            0,
            "LSP EOF before response"
        );
        if line == "\r\n" {
            let length: usize = length.expect("Content-Length");
            assert!(length < 65536);
            let mut body = vec![0; length];
            input.read_exact(&mut body).unwrap();
            return serde_json::from_slice(&body).unwrap();
        }
        if let Some(value) = line.strip_prefix("Content-Length:") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    panic!("too many LSP headers");
}

struct KillOnDrop(Box<dyn Process>);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        self.0.kill();
    }
}

fn handshake(started: Started) -> Value {
    let Started {
        stdout,
        mut stdin,
        stderr,
        process,
    } = started;
    let mut process = KillOnDrop(process);
    let (sent, received) = mpsc::channel();
    let io = thread::spawn(move || {
        let mut stdout = BufReader::new(stdout);
        send(
            &mut *stdin,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"processId": null, "rootUri": null, "capabilities": {}}
            }),
        );
        let initialized = receive(&mut stdout);
        assert_eq!(initialized["jsonrpc"], "2.0");
        assert_eq!(initialized["id"], 1);
        assert_eq!(initialized["result"]["capabilities"], json!({}));
        assert_eq!(
            initialized["result"]["serverInfo"]["name"],
            "hermetic-bash-fixture"
        );
        send(
            &mut *stdin,
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        );
        send(
            &mut *stdin,
            json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown"}),
        );
        assert_eq!(
            receive(&mut stdout),
            json!({"jsonrpc": "2.0", "id": 2, "result": null})
        );
        send(&mut *stdin, json!({"jsonrpc": "2.0", "method": "exit"}));
        let mut tail = Vec::new();
        stdout.read_to_end(&mut tail).unwrap();
        assert!(tail.is_empty());
        if let Some(mut stderr) = stderr {
            stderr.read_to_end(&mut tail).unwrap();
            assert!(
                tail.is_empty(),
                "fixture stderr: {}",
                String::from_utf8_lossy(&tail)
            );
        }
        sent.send(initialized["result"]["fixture"].clone()).unwrap();
    });
    let evidence = received
        .recv_timeout(Duration::from_secs(15))
        .expect("bounded fake LSP handshake");
    io.join().unwrap();
    assert!(process
        .0
        .exit()
        .unwrap()
        .expect("exit status after EOF")
        .success());
    evidence
}

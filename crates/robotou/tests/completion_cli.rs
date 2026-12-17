use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn robotou() -> &'static str {
    env!("CARGO_BIN_EXE_robotou")
}

fn isolated(command: &mut Command, root: &Path) {
    let home = root.join("home");
    let config = root.join("config");
    let data = root.join("data");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    command
        .env("ROBOTOU_HOME", root)
        .env("ROBOTOU_COMPLETION_SSH_HOME", &home)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_DATA_HOME", &data)
        .env("XDG_CACHE_HOME", root.join("cache"));
}

fn complete(root: &Path, cwd: &Path, position: usize, words: &[&str]) -> String {
    complete_with(root, cwd, position, words, &[])
}

fn complete_with(
    root: &Path,
    cwd: &Path,
    position: usize,
    words: &[&str],
    env: &[(&str, &str)],
) -> String {
    let mut command = Command::new(robotou());
    command
        .arg("__complete")
        .arg("--groups")
        .arg(position.to_string())
        .arg("--")
        .args(words)
        .current_dir(cwd);
    isolated(&mut command, root);
    command
        .envs(env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("completion helper exceeded its wall-clock deadline");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn hidden_completion_offers_remote_profiles_and_preserves_a_typed_user() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        config,
        "[[remote.hosts]]\nid='dev'\ndestination='deb@box'\nroot='/srv/app'\n",
    )
    .unwrap();

    let root = complete(temp.path(), temp.path(), 0, &[""]);
    assert!(
        root.lines().any(|line| line.starts_with("dev:\t")),
        "{root}"
    );
    assert!(
        root.lines().any(|line| line.starts_with("deb@box:\t")),
        "{root}"
    );
    let user = complete(temp.path(), temp.path(), 0, &["alice@"]);
    assert!(
        user.lines().any(|line| line.starts_with("alice@box:\t")),
        "{user}"
    );
}

#[test]
fn system_locale_is_the_fallback_and_a_timely_config_overrides_it() {
    let temp = tempfile::tempdir().unwrap();
    let fallback = complete_with(
        temp.path(),
        temp.path(),
        1,
        &["server", ""],
        &[("LC_ALL", "ja_JP.UTF-8"), ("LANG", "ja_JP.UTF-8")],
    );
    assert!(fallback.contains("run the server"), "{fallback}");

    let config = temp.path().join("config/config.toml");
    std::fs::write(&config, "[ui]\nlanguage='zh-CN'\n").unwrap();
    let chinese = complete_with(
        temp.path(),
        temp.path(),
        1,
        &["server", ""],
        &[("LC_ALL", "ja_JP.UTF-8"), ("LANG", "ja_JP.UTF-8")],
    );
    assert!(chinese.contains("运行服务器"), "{chinese}");

    std::fs::write(&config, "[ui]\nlanguage='ja'\n").unwrap();
    let legacy = complete_with(
        temp.path(),
        temp.path(),
        1,
        &["server", ""],
        &[("LC_ALL", "zh_CN.UTF-8")],
    );
    assert!(legacy.contains("run the server"), "{legacy}");
}

#[test]
fn missing_directory_and_oversized_configs_fall_back_without_losing_static_candidates() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::create_dir(&config).unwrap();
    let missing = complete_with(
        temp.path(),
        temp.path(),
        0,
        &["-"],
        &[("LC_ALL", "ja_JP.UTF-8")],
    );
    assert!(missing.contains("--help\tshow help"), "{missing}");

    std::fs::remove_dir(&config).unwrap();
    std::fs::write(&config, vec![b'x'; 64 * 1024 + 1]).unwrap();
    let oversized = complete_with(
        temp.path(),
        temp.path(),
        0,
        &["-"],
        &[("LC_ALL", "ja_JP.UTF-8")],
    );
    assert!(oversized.contains("--help\tshow help"), "{oversized}");
}

#[test]
fn file_values_and_words_after_the_cursor_use_the_real_context() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("release archive.zip"), b"zip").unwrap();
    std::fs::create_dir(temp.path().join("releases")).unwrap();

    let archive = complete(temp.path(), temp.path(), 2, &["update", "--from", "rel"]);
    assert!(archive.contains("release archive.zip\t"), "{archive}");
    assert!(archive.contains("releases/\t"), "{archive}");

    let middle = complete(temp.path(), temp.path(), 1, &["update", "-", "--check"]);
    assert!(!middle.lines().any(|line| line.starts_with("--check\t")));
    assert!(middle.lines().any(|line| line.starts_with("--from\t")));
}

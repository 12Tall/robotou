//! Gated OpenSSH differential checks. Every invocation uses only generated files below a TempDir.

use robotou_core::ssh_config::{
    draft_for_entry, load_inventory_with_clock, prepare_change, quote_ssh_token, EntryDraft,
    InventoryLimits, Mutation,
};
use std::collections::HashMap;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[derive(Debug)]
struct Effective {
    hostname: String,
    user: String,
    port: String,
    identity_files: Vec<String>,
    proxy_jump: String,
}

fn inventory(home: &std::path::Path) -> robotou_core::ssh_config::Inventory {
    load_inventory_with_clock(home, &|_| None, InventoryLimits::default(), &|| {
        Duration::ZERO
    })
    .unwrap()
}

fn assert_fixture_includes_are_contained(root: &std::path::Path, bytes: &[u8]) {
    let canonical_root = root.canonicalize().unwrap();
    for line in String::from_utf8_lossy(bytes).lines() {
        let trimmed = line.trim_start();
        if trimmed.len() < "include".len()
            || !trimmed[.."include".len()].eq_ignore_ascii_case("include")
        {
            continue;
        }
        let tail = &trimmed["include".len()..];
        assert!(
            tail.starts_with(char::is_whitespace),
            "differential Include accepts only whitespace form"
        );
        let argument = tail.trim();
        assert!(
            argument.starts_with('"') && argument.ends_with('"'),
            "differential Include must have one quoted argument: {argument:?}"
        );
        let inner = &argument[1..argument.len() - 1];
        assert!(
            !inner.contains('"'),
            "differential Include must have one quoted argument: {argument:?}"
        );
        let included = std::path::Path::new(inner);
        assert!(
            included.is_absolute(),
            "relative Include rejected: {included:?}"
        );
        assert!(
            !included
                .components()
                .any(|part| part == std::path::Component::ParentDir),
            "Include with parent components rejected: {included:?}"
        );
        let canonical_included = included.canonicalize().unwrap_or_else(|error| {
            panic!("differential Include target must already exist: {included:?}: {error}")
        });
        assert!(
            canonical_included.starts_with(&canonical_root),
            "Include escapes differential TempDir: {canonical_included:?}"
        );
    }
}

fn write_test_owned_file(root: &std::path::Path, path: &std::path::Path, bytes: &[u8]) {
    assert!(path.starts_with(root));
    assert_fixture_includes_are_contained(root, bytes);
    std::fs::write(path, bytes).unwrap();
}

fn write_fixture(home: &std::path::Path, bytes: &[u8]) {
    let ssh = home.join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    write_test_owned_file(home, &ssh.join("config"), bytes);
    #[cfg(unix)]
    std::fs::set_permissions(ssh.join("config"), std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn apply(home: &std::path::Path, mutation: Mutation) {
    let inv = inventory(home);
    let prepared = prepare_change(&inv.main, &inv, mutation).unwrap();
    std::fs::write(inv.main.path, prepared.bytes).unwrap();
}

fn ssh_g(home: &std::path::Path, alias: &str) -> Effective {
    let config = home.join(".ssh/config");
    let mut child = Command::new("ssh")
        .args(["-G", "-F"])
        .arg(&config)
        .arg(alias)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("OpenSSH `ssh` is required for this ignored test: {error}"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ssh -G timed out after 10 seconds");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(status.success(), "ssh -G failed: {stderr}");

    let mut scalars = HashMap::new();
    let mut identity_files = Vec::new();
    for line in stdout.lines() {
        let Some((key, value)) = line.split_once(' ') else {
            continue;
        };
        if key.eq_ignore_ascii_case("identityfile") {
            identity_files.push(value.to_string());
        } else {
            scalars
                .entry(key.to_ascii_lowercase())
                .or_insert_with(|| value.to_string());
        }
    }
    Effective {
        hostname: scalars.remove("hostname").unwrap(),
        user: scalars.remove("user").unwrap(),
        port: scalars.remove("port").unwrap(),
        identity_files,
        proxy_jump: scalars.remove("proxyjump").unwrap_or_else(|| "none".into()),
    }
}

fn assert_effective(actual: Effective, expected: Effective) {
    assert_eq!(actual.hostname, expected.hostname);
    assert_eq!(actual.user, expected.user);
    assert_eq!(actual.port, expected.port);
    assert_eq!(actual.proxy_jump, expected.proxy_jump);
    assert_eq!(actual.identity_files, expected.identity_files);
}

#[test]
fn fixture_builder_rejects_ambiguous_or_escaping_includes() {
    let home = TempDir::new().unwrap();
    let absolute = home.path().join("owned.conf");
    std::fs::write(&absolute, b"").unwrap();
    let fixtures = [
        "Include relative.conf\n".to_string(),
        "Include \"relative.conf\"\n".to_string(),
        "Include=relative\n".to_string(),
        format!("Include \"{}\" relative.conf\n", absolute.display()),
        format!("Include \"{}/../outside.conf\"\n", home.path().display()),
    ];
    for fixture in fixtures {
        assert!(
            std::panic::catch_unwind(|| write_fixture(home.path(), fixture.as_bytes())).is_err()
        );
    }
}

#[test]
#[ignore = "runs the installed OpenSSH client against a generated config"]
fn add_matches_openssh_first_value_semantics() {
    let home = TempDir::new().unwrap();
    let fallback = home.path().join("fallback-key");
    let added = home.path().join("added-key");
    write_fixture(
        home.path(),
        format!(
            "Host *\n    HostName fallback.invalid\n    User fallback\n    Port 2200\n    IdentityFile {}\n    ProxyJump fallback-jump\n",
            quote_ssh_token(&fallback.display().to_string())
        )
        .as_bytes(),
    );
    let inv = inventory(home.path());
    let mut draft = EntryDraft::new("dev");
    draft.host_name = Some("added.invalid".into());
    draft.user = Some("alice".into());
    draft.port = Some("2222".into());
    draft.identity_file = Some(added.display().to_string());
    draft.proxy_jump = Some("jump-added".into());
    let prepared = prepare_change(&inv.main, &inv, Mutation::Add(draft)).unwrap();
    std::fs::write(&inv.main.path, prepared.bytes).unwrap();
    assert_effective(
        ssh_g(home.path(), "dev"),
        Effective {
            hostname: "added.invalid".into(),
            user: "alice".into(),
            port: "2222".into(),
            identity_files: vec![added.display().to_string(), fallback.display().to_string()],
            proxy_jump: "jump-added".into(),
        },
    );
}

#[test]
#[ignore = "runs the installed OpenSSH client against a generated config"]
fn update_matches_openssh_first_value_semantics() {
    let home = TempDir::new().unwrap();
    let key = home.path().join("updated-key");
    write_fixture(home.path(), b"Host dev\n    HostName old.invalid\n    User old\n    Port 22\n    IdentityFile /old-key\n    ProxyJump old-jump\n");
    let inv = inventory(home.path());
    let entry = inv
        .entries
        .iter()
        .find(|entry| entry.aliases == ["dev"])
        .unwrap();
    let mut draft = draft_for_entry(&inv, entry.id).unwrap();
    draft.host_name = Some("updated.invalid".into());
    draft.user = Some("bob".into());
    draft.port = Some("2022".into());
    draft.identity_file = Some(key.display().to_string());
    draft.proxy_jump = Some("jump-updated".into());
    apply(
        home.path(),
        Mutation::Update {
            id: entry.id,
            draft,
        },
    );
    assert_effective(
        ssh_g(home.path(), "dev"),
        Effective {
            hostname: "updated.invalid".into(),
            user: "bob".into(),
            port: "2022".into(),
            identity_files: vec![key.display().to_string()],
            proxy_jump: "jump-updated".into(),
        },
    );
}

#[test]
#[ignore = "runs the installed OpenSSH client against a generated config"]
fn delete_reveals_later_fallback_values() {
    let home = TempDir::new().unwrap();
    let key = home.path().join("fallback-key");
    write_fixture(
        home.path(),
        format!(
            "Host dev\n    HostName deleted.invalid\n    User deleted\n    Port 2222\n    IdentityFile /deleted-key\n    ProxyJump deleted-jump\nHost *\n    HostName fallback.invalid\n    User fallback\n    Port 2200\n    IdentityFile {}\n    ProxyJump fallback-jump\n",
            quote_ssh_token(&key.display().to_string())
        )
        .as_bytes(),
    );
    let inv = inventory(home.path());
    let entry = inv
        .entries
        .iter()
        .find(|entry| entry.aliases == ["dev"])
        .unwrap();
    apply(home.path(), Mutation::Delete { id: entry.id });
    assert_effective(
        ssh_g(home.path(), "dev"),
        Effective {
            hostname: "fallback.invalid".into(),
            user: "fallback".into(),
            port: "2200".into(),
            identity_files: vec![key.display().to_string()],
            proxy_jump: "fallback-jump".into(),
        },
    );
}

#[test]
#[ignore = "runs the installed OpenSSH client against a generated config"]
fn add_preserves_old_destination_and_restores_include_scope() {
    let home = TempDir::new().unwrap();
    let included = home.path().join(".ssh/common.conf");
    let transitive = home.path().join(".ssh/transitive.conf");
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        home.path().join(".ssh"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    write_test_owned_file(
        home.path(),
        &transitive,
        b"Host *\n    Port 2200\n    ProxyJump common-jump\n",
    );
    write_test_owned_file(
        home.path(),
        &included,
        format!("Include \"{}\"\nHost *\n", transitive.display()).as_bytes(),
    );
    write_fixture(
        home.path(),
        format!(
            "Include \"{}\"\nHost old\n    HostName old.invalid\n    User old-user\n",
            included.display()
        )
        .as_bytes(),
    );
    let before = ssh_g(home.path(), "old");
    assert_eq!(before.port, "2200");
    assert_eq!(before.proxy_jump, "common-jump");
    let inv = inventory(home.path());
    let mut draft = EntryDraft::new("dev");
    draft.host_name = Some("dev.invalid".into());
    draft.user = Some("dev-user".into());
    draft.port = Some("2222".into());
    draft.proxy_jump = Some("dev-jump".into());
    let prepared = prepare_change(&inv.main, &inv, Mutation::Add(draft)).unwrap();
    std::fs::write(&inv.main.path, prepared.bytes).unwrap();
    let after = ssh_g(home.path(), "old");
    assert_eq!(after.port, "2200");
    assert_eq!(after.proxy_jump, "common-jump");
    assert_effective(after, before);
    let dev = ssh_g(home.path(), "dev");
    assert_eq!(dev.hostname, "dev.invalid");
    assert_eq!(dev.user, "dev-user");
    assert_eq!(dev.port, "2222");
    assert_eq!(dev.proxy_jump, "dev-jump");
}

#[test]
#[ignore = "runs the installed OpenSSH client against a generated config"]
fn update_respects_earlier_defaults() {
    let home = TempDir::new().unwrap();
    write_fixture(
        home.path(),
        b"Host *\n    User early\n    Port 2200\nHost dev\n    HostName old.invalid\n    User late\n    Port 22\n",
    );
    let inv = inventory(home.path());
    let entry = inv
        .entries
        .iter()
        .find(|entry| entry.aliases == ["dev"])
        .unwrap();
    let mut draft = draft_for_entry(&inv, entry.id).unwrap();
    draft.host_name = Some("updated.invalid".into());
    draft.user = Some("changed-late".into());
    draft.port = Some("2022".into());
    apply(
        home.path(),
        Mutation::Update {
            id: entry.id,
            draft,
        },
    );
    let effective = ssh_g(home.path(), "dev");
    assert_eq!(effective.hostname, "updated.invalid");
    assert_eq!(effective.user, "early");
    assert_eq!(effective.port, "2200");
}

#[test]
#[ignore = "runs the installed OpenSSH client against a generated config"]
fn quoted_hash_and_space_values_match_openssh() {
    let home = TempDir::new().unwrap();
    write_fixture(home.path(), b"");
    let key = home.path().join("key # one");
    let inv = inventory(home.path());
    let mut draft = EntryDraft::new("dev");
    draft.host_name = Some("quoted.invalid".into());
    draft.user = Some("alice".into());
    draft.port = Some("2222".into());
    draft.identity_file = Some(key.display().to_string());
    draft.proxy_jump = Some("jump-host".into());
    let prepared = prepare_change(&inv.main, &inv, Mutation::Add(draft)).unwrap();
    std::fs::write(&inv.main.path, prepared.bytes).unwrap();
    let effective = ssh_g(home.path(), "dev");
    assert_eq!(effective.hostname, "quoted.invalid");
    assert_eq!(effective.identity_files, [key.display().to_string()]);
}

#[cfg(unix)]
#[test]
fn fixture_isolation_checks_each_quoted_argument_and_symlink_target() {
    let home = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let owned = home.path().join("owned.conf");
    let target = outside.path().join("unrelated.conf");
    let link = home.path().join("outside.conf");
    std::fs::write(&owned, b"").unwrap();
    std::fs::write(&target, b"# other fixture").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    for row in [
        format!("Include \"{}\" \"relative.conf\"\n", owned.display()),
        format!("Include \"{}\"\n", link.display()),
    ] {
        assert!(std::panic::catch_unwind(|| {
            assert_fixture_includes_are_contained(home.path(), row.as_bytes());
        })
        .is_err());
    }
}

#[test]
#[ignore = "runs the installed OpenSSH client against a generated config"]
fn add_restores_leading_defaults_for_an_existing_destination() {
    let home = TempDir::new().unwrap();
    write_fixture(
        home.path(),
        b"User first\nPort 2200\nHost old\n    HostName old.invalid\n    User later\n    Port 22\n",
    );
    let mut draft = EntryDraft::new("added");
    draft.host_name = Some("added.invalid".into());
    draft.user = Some("second".into());
    draft.port = Some("2222".into());
    apply(home.path(), Mutation::Add(draft));
    let old = ssh_g(home.path(), "old");
    assert_eq!(old.hostname, "old.invalid");
    assert_eq!(old.user, "first");
    assert_eq!(old.port, "2200");
    let added = ssh_g(home.path(), "added");
    assert_eq!(added.user, "second");
    assert_eq!(added.port, "2222");
}

#[test]
#[ignore = "runs the installed OpenSSH client against a generated config"]
fn identity_file_escaping_roundtrips_through_openssh() {
    for name in [r#"key"quote"#, r"key\backslash", r"C:\Test Folder\id_test"] {
        let home = TempDir::new().unwrap();
        write_fixture(home.path(), b"");
        let mut draft = EntryDraft::new("dev");
        draft.host_name = Some("quoted.invalid".into());
        draft.identity_file = Some(name.into());
        apply(home.path(), Mutation::Add(draft));
        assert_eq!(ssh_g(home.path(), "dev").identity_files, [name]);
    }
}

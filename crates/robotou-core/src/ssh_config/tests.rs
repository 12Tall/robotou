use super::*;
use std::collections::HashMap;
use std::fs;
use std::time::Duration;

fn load_test_inventory(
    home: &std::path::Path,
    env: &dyn Fn(&str) -> Option<String>,
    limits: InventoryLimits,
) -> Result<Inventory, ConfigError> {
    load_inventory_with_clock(home, env, limits, &|| Duration::ZERO)
}

fn inventory_from(config: &[u8]) -> (tempfile::TempDir, Inventory) {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join(".ssh")).unwrap();
    let path = home.path().join(".ssh/config");
    fs::write(&path, config).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let inventory =
        load_test_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
    (home, inventory)
}

fn entry<'a>(inventory: &'a Inventory, alias: &str) -> &'a InventoryEntry {
    inventory
        .entries
        .iter()
        .find(|e| e.aliases == [alias])
        .unwrap()
}

#[test]
fn ssh_parse_emit_is_lossless_for_fixture_classes() {
    let fixtures: Vec<&[u8]> = vec![
        b"",
        b"\xef\xbb\xbf# heading\r\nHost=dev\r\n\tUser root\n",
        b"Host 'quoted' # c\n",
        b"hOsT \"dev box\"\n IdentityFile \"C:\\\\Users\\\\me\\\\id key\"",
        b"Host dev\n  User=root # inline\n\n# next\nHost x",
        b"# unterminated",
        b"Host dev\n\xff\xfe",
        b"\xff\xfeH\0o\0s\0t\0",
        include_bytes!("../../tests/fixtures/ssh_config/mixed.conf"),
        include_bytes!("../../tests/fixtures/ssh_config/windows.conf"),
        include_bytes!("../../tests/fixtures/ssh_config/unterminated.conf"),
        include_bytes!("../../tests/fixtures/ssh_config/invalid-utf8.conf"),
        include_bytes!("../../tests/fixtures/ssh_config/utf16.conf"),
    ];
    for bytes in fixtures {
        assert_eq!(parse_document(bytes).emit(), bytes);
    }
}

#[test]
fn ssh_parse_emit_is_lossless_for_2500_generated_inputs() {
    let alphabet = b"HostMatchIncludeUser =#'\"\\\r\n\tABCxyz09.*!:/[]\xff";
    let mut state = 0x6d5a_56e9_cafe_babeu64;
    for case in 0..2500 {
        let len = (state as usize % 180) + (case % 3);
        let mut bytes = Vec::with_capacity(len);
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            bytes.push(alphabet[state as usize % alphabet.len()]);
        }
        assert_eq!(parse_document(&bytes).emit(), bytes, "case {case}");
    }
}

#[test]
fn quoted_empty_and_unchanged_legacy_named_values_are_preserved() {
    let original = b"Host dev\n    IdentityFile \"\"\n    User \"quoted value\"\n";
    let (_home, inv) = inventory_from(original);
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    assert_eq!(draft.identity_file.as_deref(), Some(""));
    assert_eq!(draft.user.as_deref(), Some("quoted value"));
    let unchanged = prepare_change(
        &inv.main,
        &inv,
        Mutation::Update {
            id: dev.id,
            draft: draft.clone(),
        },
    )
    .unwrap();
    assert!(!unchanged.changed);
    assert_eq!(unchanged.bytes, original);

    draft.host_name = Some("example.test".into());
    let changed = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft }).unwrap();
    assert!(changed.changed);
    let text = String::from_utf8(changed.bytes).unwrap();
    assert!(text.contains("IdentityFile \"\""));
    assert!(text.contains("User \"quoted value\""));
    assert!(text.contains("HostName example.test"));
}

#[test]
fn ssh_update_delete_and_noop_preserve_outside_bytes() {
    let original = b"# top\r\nHost dev\r\n\tUser old # keep\r\n    IdentityFile one\r\n# heading for next\r\nHost next\r\n User n\r\n";
    let (_home, inv) = inventory_from(original);
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    let no_op = prepare_change(
        &inv.main,
        &inv,
        Mutation::Update {
            id: dev.id,
            draft: draft.clone(),
        },
    )
    .unwrap();
    assert!(!no_op.changed);
    assert_eq!(no_op.bytes, original);
    draft.user = Some("new".into());
    let changed = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft }).unwrap();
    assert!(changed.bytes.starts_with(b"# top\r\nHost dev\r\n"));
    assert!(changed
        .bytes
        .ends_with(b"# heading for next\r\nHost next\r\n User n\r\n"));
    assert!(String::from_utf8_lossy(&changed.bytes).contains("\tUser new # keep"));
    let deleted = prepare_change(&inv.main, &inv, Mutation::Delete { id: dev.id }).unwrap();
    assert_eq!(
        deleted.bytes,
        b"# top\r\n# heading for next\r\nHost next\r\n User n\r\n"
    );
}

fn evaluated_values(
    bytes: &[u8],
    host: &str,
    included: Option<&[u8]>,
) -> (HashMap<String, String>, Vec<String>) {
    fn walk(
        bytes: &[u8],
        host: &str,
        included: Option<&[u8]>,
        depth: usize,
        first: &mut HashMap<String, String>,
        identities: &mut Vec<String>,
    ) {
        let doc = parse_document(bytes);
        for block in &doc.blocks {
            let applies = match block.kind {
                BlockKind::Global => true,
                BlockKind::Host => block
                    .header
                    .and_then(|i| doc.directives[i].decoded_arguments.as_ref())
                    .is_some_and(|args| {
                        args.iter()
                            .any(|a| a == "*" || a.eq_ignore_ascii_case(host))
                    }),
                BlockKind::Match => block
                    .header
                    .and_then(|i| doc.directives[i].decoded_arguments.as_ref())
                    .is_some_and(|args| args.len() == 1 && args[0].eq_ignore_ascii_case("all")),
            };
            if !applies {
                continue;
            }
            for &di in block
                .directives
                .iter()
                .skip(usize::from(block.header.is_some()))
            {
                let d = &doc.directives[di];
                let key = String::from_utf8_lossy(doc.keyword(d)).to_ascii_lowercase();
                if key == "include" && depth == 0 {
                    if let Some(included) = included {
                        walk(included, host, None, depth + 1, first, identities);
                    }
                    continue;
                }
                if let Some(value) = d.decoded_arguments.as_ref().and_then(|v| v.first()) {
                    if key == "identityfile" {
                        identities.push(value.clone());
                    } else {
                        first.entry(key).or_insert_with(|| value.clone());
                    }
                }
            }
        }
    }
    let mut first = HashMap::new();
    let mut identities = Vec::new();
    walk(bytes, host, included, 0, &mut first, &mut identities);
    (first, identities)
}

fn first_values(bytes: &[u8], host: &str) -> HashMap<String, String> {
    evaluated_values(bytes, host, None).0
}

#[test]
fn ssh_repeated_named_options_remain_ordered_and_missing_final_newline_stays_missing() {
    let original =
        b"Host \"quoted\"\n User first\n User second\n IdentityFile one\n IdentityFile two";
    let (_home, inv) = inventory_from(original);
    let quoted = entry(&inv, "quoted");
    assert_eq!(quoted.eligibility, Eligibility::Editable);
    let mut draft = draft_for_entry(&inv, quoted.id).unwrap();
    assert_eq!(draft.user.as_deref(), Some("first"));
    assert_eq!(draft.identity_file.as_deref(), Some("one"));
    assert_eq!(
        draft
            .options
            .iter()
            .map(|o| o.keyword.as_str())
            .collect::<Vec<_>>(),
        ["User", "IdentityFile"]
    );
    assert_eq!(
        prepare_change(
            &inv.main,
            &inv,
            Mutation::Update {
                id: quoted.id,
                draft: draft.clone()
            }
        )
        .unwrap()
        .bytes,
        original
    );
    draft.proxy_jump = Some("jump".into());
    let changed = prepare_change(
        &inv.main,
        &inv,
        Mutation::Update {
            id: quoted.id,
            draft,
        },
    )
    .unwrap()
    .bytes;
    assert!(!changed.ends_with(b"\n"));
    assert!(String::from_utf8_lossy(&changed).contains("ProxyJump jump\n User first"));
}

#[test]
fn ssh_insertion_preserves_first_values_and_restores_global_scope() {
    for old in [
        b"Host *\n User inherited\nHost other\n Port 2200\n".as_slice(),
        b"Match all\n User inherited\nHost other\n Port 2200\n",
    ] {
        let (_home, inv) = inventory_from(old);
        let before = first_values(old, "other");
        let mut draft = EntryDraft::new("new");
        draft.user = Some("explicit".into());
        let out = prepare_change(&inv.main, &inv, Mutation::Add(draft))
            .unwrap()
            .bytes;
        assert_eq!(first_values(&out, "new").get("user").unwrap(), "explicit");
        assert_eq!(first_values(&out, "other"), before);
        assert_eq!(
            String::from_utf8_lossy(&out).matches("Host *").count(),
            usize::from(old.starts_with(b"Host *"))
        );
    }
    let old = b"# lead\nUser global\nPort 22\nHost old\n HostName box\n";
    let (_home, inv) = inventory_from(old);
    let before = first_values(old, "old");
    let out = prepare_change(&inv.main, &inv, Mutation::Add(EntryDraft::new("new")))
        .unwrap()
        .bytes;
    assert!(String::from_utf8_lossy(&out).contains("Host new\nHost *\nUser global"));
    assert_eq!(first_values(&out, "old"), before);
    assert_eq!(String::from_utf8_lossy(&out).matches("Host *").count(), 1);
}

#[test]
fn ssh_insertion_restores_leading_include_and_keeps_additive_identity_order() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    let old = b"Include defaults\nHost other\n HostName box\n";
    let defaults = b"User inherited\nIdentityFile global-id\n";
    fs::write(ssh.join("config"), old).unwrap();
    fs::write(ssh.join("defaults"), defaults).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let inv = load_test_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
    let before = evaluated_values(old, "other", Some(defaults));
    let mut draft = EntryDraft::new("new");
    draft.user = Some("explicit".into());
    draft.identity_file = Some("new-id".into());
    let out = prepare_change(&inv.main, &inv, Mutation::Add(draft))
        .unwrap()
        .bytes;
    assert!(String::from_utf8_lossy(&out).contains(
        "Host new\n    User explicit\n    IdentityFile new-id\nHost *\nInclude defaults"
    ));
    let new_values = evaluated_values(&out, "new", Some(defaults));
    assert_eq!(
        new_values.0.get("user").map(String::as_str),
        Some("explicit")
    );
    assert_eq!(new_values.1, ["new-id", "global-id"]);
    assert_eq!(evaluated_values(&out, "other", Some(defaults)), before);
}

#[test]
fn ssh_insertion_handles_bom_comments_eols_missing_newline_and_repeated_adds() {
    for original in [
        b"".as_slice(),
        b"\xef\xbb\xbf# title\r\nHost old\n User x".as_slice(),
        b"# unterminated".as_slice(),
    ] {
        let (_home, inv) = inventory_from(original);
        let out = prepare_change(&inv.main, &inv, Mutation::Add(EntryDraft::new("one")))
            .unwrap()
            .bytes;
        if original.starts_with(b"\xef\xbb\xbf") {
            assert!(out.starts_with(b"\xef\xbb\xbf# title\r\nHost one\r\n"));
        }
        if original == b"# unterminated" {
            assert!(out.ends_with(original));
            assert!(out.starts_with(b"Host one\n"));
        }
        let (_home2, inv2) = inventory_from(&out);
        let out2 = prepare_change(&inv2.main, &inv2, Mutation::Add(EntryDraft::new("two")))
            .unwrap()
            .bytes;
        assert!(out2.windows(8).any(|w| w == b"Host two"));
    }
}

#[test]
fn ssh_add_refuses_canonical_and_final_configs() {
    for config in [
        b"CanonicalizeHostname yes\nHost old\n".as_slice(),
        b"Match final\n User x\nHost old\n",
    ] {
        let (_home, inv) = inventory_from(config);
        assert!(inv.canonical_or_final);
        assert!(matches!(
            prepare_change(&inv.main, &inv, Mutation::Add(EntryDraft::new("new"))),
            Err(ConfigError::CanonicalFinal)
        ));
    }
}

#[test]
fn ssh_eligibility_covers_all_read_only_reasons_and_match_is_not_duplicate() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    fs::write(ssh.join("included"), "Host inc\nHost dup\n").unwrap();
    fs::write(ssh.join("body-file"), "Host body-child\n").unwrap();
    fs::write(ssh.join("config"), "Include included\nHost a b\nHost *.wild\nHost !no\nMatch host good\n User x\nHost good\n User y\nHost body\n Include body-file\nHost dup\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let inv = load_test_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
    assert_eq!(entry(&inv, "good").eligibility, Eligibility::Editable);
    assert_eq!(
        entry(&inv, "body").eligibility,
        Eligibility::ReadOnly(WriteBlock::ContainsInclude)
    );
    assert!(inv
        .entries
        .iter()
        .filter(|e| e.aliases.contains(&"dup".into()))
        .all(|e| e.eligibility == Eligibility::ReadOnly(WriteBlock::DuplicateAlias)));
    assert!(inv
        .entries
        .iter()
        .filter(|e| matches!(e.kind, InventoryKind::Match))
        .all(|e| e.eligibility == Eligibility::ReadOnly(WriteBlock::MatchBlock)));
    assert!(inv
        .entries
        .iter()
        .find(|e| e.aliases == ["a", "b"])
        .is_some_and(
            |e| e.eligibility == Eligibility::ReadOnly(WriteBlock::PatternsOrMultipleNames)
        ));
    assert_eq!(
        entry(&inv, "inc").eligibility,
        Eligibility::ReadOnly(WriteBlock::IncludedFile)
    );
}

#[test]
fn ssh_validation_covers_alias_options_ports_values_and_proxy_jump() {
    for good in ["a", "A-1.x_y", &"x".repeat(255)] {
        validate_alias(good).unwrap();
    }
    for bad in ["", "-x", "a b", "a@b", "a:b", "*.x", &"x".repeat(256)] {
        assert!(validate_alias(bad).is_err(), "{bad}");
    }
    validate_option_name("FutureOption9").unwrap();
    for bad in ["9x", "x-y", "Host", "match", "Include"] {
        assert!(validate_option_name(bad).is_err());
    }
    for good in ["", "1", "65535"] {
        validate_port(good).unwrap();
    }
    for bad in ["0", "65536", "+22", "ssh"] {
        assert!(validate_port(bad).is_err());
    }
    for good in [
        "none",
        "host",
        "user@host:22",
        "ssh://user@host:2222",
        "[2001:db8::1]:22",
        "fe80::1%eth0",
        "a,b:2",
    ] {
        validate_proxy_jump(good).unwrap();
    }
    for bad in [
        "a,",
        "@a",
        "user@",
        "host:0",
        "ssh://h/path",
        "u:p@h",
        "a, b",
    ] {
        assert!(validate_proxy_jump(bad).is_err(), "{bad}");
    }
    assert!(validate_value(Field::User, "x\n").is_err());
    assert!(validate_value(Field::User, "x\u{2028}y").is_err());
    validate_free_option("LocalForward", "8080 localhost:80").unwrap();
    validate_free_option("ProxyCommand", "sh -c 'echo ok'").unwrap();
    assert!(validate_free_option("Port", "0").is_err());
    assert!(validate_free_option("User", "a b").is_err());
    assert!(validate_free_option("HostName", "\"a b\"").is_err());
    validate_free_option("IdentityFile", "\"C:\\\\id key\"").unwrap();
}

#[test]
fn ssh_identity_file_windows_path_is_quoted_and_round_trips() {
    let value = r"C:\Users\me\id key";
    let quoted = quote_ssh_token(value);
    assert_eq!(lex_arguments(quoted.as_bytes()).unwrap(), [value]);
    let (_home, inv) = inventory_from(b"Host dev\n");
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    draft.identity_file = Some(value.into());
    let out = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft })
        .unwrap()
        .bytes;
    assert!(String::from_utf8_lossy(&out).contains(r#"IdentityFile "C:\\Users\\me\\id key""#));
    let parsed = parse_document(&out);
    let identity = parsed
        .directives
        .iter()
        .find(|d| parsed.keyword(d).eq_ignore_ascii_case(b"identityfile"))
        .unwrap();
    assert_eq!(identity.decoded_arguments.as_ref().unwrap(), &[value]);
}

#[test]
fn ssh_free_option_tail_is_not_whole_token_quoted() {
    let (_home, inv) = inventory_from(b"Host dev\n");
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    draft.options.push(FreeOption {
        id: None,
        keyword: "LocalForward".into(),
        value: "8080 localhost:80".into(),
    });
    let out = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft })
        .unwrap()
        .bytes;
    assert!(String::from_utf8_lossy(&out).contains("LocalForward 8080 localhost:80"));
}

#[test]
fn ssh_inventory_reports_provenance_cycles_absence_limits_and_clock() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(ssh.join("parts")).unwrap();
    fs::write(ssh.join("config"), "Include parts/* missing\nHost main\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    fs::write(ssh.join("parts/a"), "Include config\nHost child\n").unwrap();
    let inv = load_test_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
    let child = entry(&inv, "child");
    assert_eq!(child.provenance.include_chain.len(), 1);
    assert_eq!(child.provenance.include_chain[0].parent, ssh.join("config"));
    assert_eq!(child.provenance.include_chain[0].line, 1);
    assert_eq!(child.provenance.include_chain[0].scope, "global");
    assert!(inv
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Cycle));
    assert!(inv
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Missing));
    assert!(!inv.complete);

    let limits = InventoryLimits {
        max_files: 1,
        ..InventoryLimits::default()
    };
    let limited = load_test_inventory(home.path(), &|_| None, limits).unwrap();
    assert!(limited
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::FileLimit));
    let timed =
        load_inventory_with_clock(home.path(), &|_| None, InventoryLimits::default(), &|| {
            Duration::from_secs(1)
        })
        .unwrap();
    assert!(timed
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::Deadline));
}

#[cfg(unix)]
#[test]
fn ssh_inventory_records_unix_mode_eligibility_without_requiring_0600() {
    use std::os::unix::fs::PermissionsExt;
    let (home, inv) = inventory_from(b"Host dev\n");
    assert_eq!(inv.main.eligibility, Eligibility::Editable);
    assert_eq!(inv.main.mode, Some(0o644));
    fs::set_permissions(
        home.path().join(".ssh/config"),
        fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    let blocked = load_test_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
    assert_eq!(
        blocked.main.eligibility,
        Eligibility::ReadOnly(WriteBlock::UnsafeMode)
    );
}

#[test]
fn ssh_error_chrome_is_localized_with_matching_parameters() {
    fn parameters(text: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut rest = text;
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open + 1..].find('}') else {
                break;
            };
            out.push(&rest[open + 1..open + 1 + close]);
            rest = &rest[open + close + 2..];
        }
        out.sort_unstable();
        out
    }
    for &lang in &crate::i18n::Lang::ALL[1..] {
        let catalog = crate::i18n::catalog(lang);
        for key in chrome() {
            let translated = catalog
                .get(key)
                .unwrap_or_else(|| panic!("missing {}: {key}", lang.code()));
            assert_eq!(parameters(key), parameters(translated), "{key}");
        }
    }
}

#[test]
fn ssh_body_boundaries_end_at_match_and_trailing_comments_survive_delete() {
    let original = b"Host dev\n User x\n# for match\nMatch all\n User y\nHost next\n";
    let (_home, inv) = inventory_from(original);
    let dev = entry(&inv, "dev");
    let out = prepare_change(&inv.main, &inv, Mutation::Delete { id: dev.id })
        .unwrap()
        .bytes;
    assert!(out.starts_with(b"# for match\nMatch all"));
    assert!(entry(&inv, "next").provenance.line > dev.provenance.line);
}

#[test]
fn cleanup_report_exposes_detail_without_debug_content() {
    let marker = "secret-cleanup-marker";
    let report = CleanupReport::from(std::io::Error::other(marker));
    assert_eq!(report.detail().unwrap().to_string(), marker);
    let debug = format!("{report:?}");
    assert!(!debug.contains(marker));
    assert!(debug.contains("Other"));
}

#[test]
fn inventory_projects_a_line_for_every_stored_directive() {
    let (_home, inventory) =
        inventory_from(b"User global\nHost dev\n  HostName box\n  Include extra\n");
    for entry in &inventory.entries {
        assert_eq!(entry.directives.len(), entry.directive_lines.len());
    }
    let dev = entry(&inventory, "dev");
    assert_eq!(dev.directive_lines, vec![2, 3, 4]);
}

#[test]
fn inventory_read_accounting_explicitly_excludes_public_mutable_access() {
    let (_home, mut inventory) = inventory_from(b"Host dev\n  HostName box\n");

    Inventory::begin_entry_read_count();
    assert!(inventory.entry_mut(0).is_some());
    inventory.for_each_entry_mut(|_| {});
    assert!(inventory
        .find_entry_mut(|entry| entry.aliases == ["dev"])
        .is_some());
    assert_eq!(Inventory::end_entry_read_count(), 0);

    Inventory::begin_entry_read_count();
    assert!(inventory.entry(0).is_some());
    assert_eq!(Inventory::end_entry_read_count(), 1);
}

include!("boundary_tests.rs");

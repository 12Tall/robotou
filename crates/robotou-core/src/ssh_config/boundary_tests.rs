
#[test]
fn ssh_lexer_matches_openssh_argument_rules() {
    let cases: &[(&[u8], &[&str])] = &[
        (b"dev#tag # comment", &["dev#tag"]),
        (b"\"my host\"", &["my host"]),
        (b"\"dev\"", &["dev"]),
        (b"a\\\"b a\\\\b a\\ b a\\\tb a\\#b", &["a\"b", "a\\b", "a b", "a\\", "b", "a\\#b"]),
        (b"\"a\\\tb\"", &["a\\\tb"]),
        (b"one\ttwo", &["one", "two"]),
        ("one\u{a0}two".as_bytes(), &["one\u{a0}two"]),
    ];
    for (input, expected) in cases {
        assert_eq!(lex_arguments(input).unwrap(), *expected, "{input:?}");
    }
    assert!(lex_arguments(b"\"unterminated").is_none());

    for line in [b"key=value".as_slice(), b"key = value", b"key= value"] {
        let doc = parse_document(line);
        assert_eq!(doc.directives[0].decoded_arguments.as_ref().unwrap(), &["value"]);
    }

    let quoted_space = parse_document(b"Host \"my host\"\n");
    assert_eq!(quoted_space.directives[0].decoded_arguments.as_ref().unwrap(), &["my host"]);
    let quoted_literal = parse_document(b"Host \"dev\"\n");
    assert_eq!(quoted_literal.directives[0].decoded_arguments.as_ref().unwrap(), &["dev"]);
}

#[test]
fn ssh_embedded_hash_is_literal_and_separated_hash_is_comment() {
    let (_home, inv) = inventory_from(b"Host dev#tag # note\n User alice#suffix # note\n");
    assert_eq!(entry(&inv, "dev#tag").aliases, ["dev#tag"]);
    let user = inv
        .document
        .directives
        .iter()
        .find(|d| inv.document.keyword(d).eq_ignore_ascii_case(b"user"))
        .unwrap();
    assert_eq!(user.decoded_arguments.as_ref().unwrap(), &["alice#suffix"]);
    assert_eq!(&inv.document.bytes()[user.comment.clone().unwrap()], b"# note");
}

#[test]
fn ssh_quoted_host_eligibility_is_based_on_decoded_name() {
    let (_home, inv) = inventory_from(b"Host \"my host\"\nHost \"dev\"\n");
    assert_eq!(entry(&inv, "my host").eligibility, Eligibility::ReadOnly(WriteBlock::PatternsOrMultipleNames));
    assert_eq!(entry(&inv, "dev").eligibility, Eligibility::Editable);
}

#[test]
fn ssh_newline_ownership_exact_regressions() {
    type Case = (&'static [u8], fn(&mut EntryDraft), &'static [u8]);
    let cases: &[Case] = &[
        (
            b"Host dev\n# notes",
            |draft| draft.user = Some("alice".into()),
            b"Host dev\n    User alice\n# notes",
        ),
        (
            b"Host dev\n User alice",
            |draft| draft.user = None,
            b"Host dev",
        ),
        (
            b"Host dev\n User alice\n LocalForward 1 x",
            |draft| draft.options.clear(),
            b"Host dev\n User alice",
        ),
        (
            b"Host dev\n User alice",
            |draft| {
                draft.user = None;
                draft.host_name = Some("box".into());
            },
            b"Host dev\n    HostName box",
        ),
    ];
    for (original, mutate, expected) in cases {
        let (_home, inv) = inventory_from(original);
        let dev = entry(&inv, "dev");
        let mut draft = draft_for_entry(&inv, dev.id).unwrap();
        mutate(&mut draft);
        let out = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft })
            .unwrap()
            .bytes;
        assert_eq!(&out, expected, "{}", String::from_utf8_lossy(original));
    }
}

#[test]
fn ssh_untouched_quoted_values_keep_original_bytes() {
    let original = b"Host dev\n User \"alice\"\n Port=\"22\"\n IdentityFile 'id key'\n";
    let (_home, inv) = inventory_from(original);
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    let noop = prepare_change(
        &inv.main,
        &inv,
        Mutation::Update { id: dev.id, draft: draft.clone() },
    )
    .unwrap();
    assert!(!noop.changed);
    assert_eq!(noop.bytes, original);
    draft.proxy_jump = Some("jump".into());
    let changed = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft })
        .unwrap()
        .bytes;
    for raw in [b"User \"alice\"".as_slice(), b"Port=\"22\"", b"IdentityFile 'id key'"] {
        assert!(changed.windows(raw.len()).any(|window| window == raw));
    }
}

#[test]
fn ssh_multi_argument_first_named_occurrence_is_free_and_disabled() {
    let original = b"Host dev\n User alice extra\n User later\n";
    let (_home, inv) = inventory_from(original);
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    assert!(draft.user.is_none());
    assert_eq!(draft.options.len(), 2);
    assert_eq!(draft.disabled_fields[0].0, Field::User);
    assert_eq!(draft.disabled_fields[0].1, FieldBlockReason::MultipleArguments);
    let noop = prepare_change(
        &inv.main,
        &inv,
        Mutation::Update { id: dev.id, draft: draft.clone() },
    )
    .unwrap();
    assert_eq!(noop.bytes, original);
    draft.host_name = Some("box".into());
    let changed = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft })
        .unwrap()
        .bytes;
    assert!(changed.windows(b"User alice extra".len()).any(|w| w == b"User alice extra"));
}

#[test]
fn ssh_blank_named_values_inherit_and_empty_free_rows_are_rejected() {
    let (_home, inv) = inventory_from(b"Host dev\n User alice\n");
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    draft.user = Some(String::new());
    let out = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft })
        .unwrap()
        .bytes;
    assert_eq!(out, b"Host dev\n");

    let mut add = EntryDraft::new("new");
    add.options.push(FreeOption { id: None, keyword: String::new(), value: String::new() });
    assert!(matches!(add.validate(), Err(ConfigError::MissingOptionValue)));
    assert!(matches!(validate_port(&format!("{}22", "0".repeat(4096))), Err(ConfigError::InvalidControl { field: Field::Port })));
}

#[test]
fn ssh_proxy_jump_rejects_malformed_colon_and_bracket_forms() {
    for bad in ["host:22:33", "[host]:22", "[::1", "::1]:22", "[::1]:", "[::1]:0"] {
        assert!(validate_proxy_jump(bad).is_err(), "{bad}");
    }
    for good in ["::1", "fe80::1%eth0", "[fe80::1%eth-0]:22"] {
        validate_proxy_jump(good).unwrap();
    }
}

#[test]
fn ssh_add_collision_ignores_match_criteria() {
    let (_home, inv) = inventory_from(b"Match host new\n User x\nHost old\n");
    prepare_change(&inv.main, &inv, Mutation::Add(EntryDraft::new("new"))).unwrap();
}

#[test]
fn ssh_snapshot_identity_includes_home_and_path() {
    let (_home1, inv1) = inventory_from(b"Host dev\n");
    let (_home2, inv2) = inventory_from(b"Host dev\n");
    assert!(matches!(
        prepare_change(&inv1.main, &inv2, Mutation::Add(EntryDraft::new("new"))),
        Err(ConfigError::SnapshotMismatch)
    ));
}

#[test]
fn ssh_prepare_change_enforces_output_limits() {
    let (_home, inv) = inventory_from(b"Host dev\n");
    let dev = entry(&inv, "dev");
    let mut too_many = draft_for_entry(&inv, dev.id).unwrap();
    for n in 0..256 {
        too_many.options.push(FreeOption { id: None, keyword: "X".into(), value: n.to_string() });
    }
    assert!(matches!(
        prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft: too_many }),
        Err(ConfigError::LimitsExceeded)
    ));

    let indent = " ".repeat(13_000);
    let original = format!("Host dev\n{indent}IdentityFile x\n");
    let (_home, line_inv) = inventory_from(original.as_bytes());
    let line_dev = entry(&line_inv, "dev");
    let mut long = draft_for_entry(&line_inv, line_dev.id).unwrap();
    long.identity_file = Some("x".repeat(4096));
    assert!(matches!(
        prepare_change(
            &line_inv.main,
            &line_inv,
            Mutation::Update {
                id: line_dev.id,
                draft: long
            }
        ),
        Err(ConfigError::LimitsExceeded)
    ));

    let target_prefix = (1 << 20) - b"Host dev\n".len();
    let mut near = b"#\n".repeat(target_prefix / 2);
    if near.len() < target_prefix {
        near.extend_from_slice(b"#\n");
    }
    near.truncate(target_prefix);
    if !near.ends_with(b"\n") {
        *near.last_mut().unwrap() = b'\n';
    }
    near.extend_from_slice(b"Host dev\n");
    let (_home, inv) = inventory_from(&near);
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    draft.user = Some("a".into());
    assert!(matches!(
        prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft }),
        Err(ConfigError::LimitsExceeded)
    ));
}

#[test]
fn ssh_inventory_expansion_is_one_pass_bounded_and_fail_closed() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(ssh.join("%d")).unwrap();
    fs::write(ssh.join("%d/${Y}"), "Host literal\n").unwrap();
    fs::write(ssh.join("config"), "Include ${X}\n").unwrap();
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let inv = load_test_inventory(home.path(), &|name| (name == "X").then(|| "%d/${Y}".into()), InventoryLimits::default()).unwrap();
    assert_eq!(entry(&inv, "literal").aliases, ["literal"]);

    for include in ["~other/config", "%x/config", "${UNDEFINED}"] {
        fs::write(ssh.join("config"), format!("Include {include}\n")).unwrap();
        let inv = load_test_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
        assert!(!inv.complete, "{include}");
        assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::DynamicInclude));
    }
    assert_eq!(
        super::inventory::expand_include_for_test(
            home.path(),
            &|_| Some("x".repeat(4097)),
            "${BIG}"
        ),
        Err(DiagnosticKind::DynamicInclude)
    );
}

#[test]
fn ssh_inventory_preserves_parent_components_for_globs() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    fs::create_dir_all(home.path().join("shared")).unwrap();
    fs::write(ssh.join("config"), "Include ../shared/*.conf\n").unwrap();
    fs::write(home.path().join("shared/child.conf"), "Host child\n").unwrap();
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let inv = load_test_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
    assert_eq!(entry(&inv, "child").aliases, ["child"]);
    assert!(inv.dependencies.iter().any(|p| p.ends_with(".ssh/../shared/child.conf")));
}

#[test]
fn ssh_inventory_enumeration_errors_are_not_missing() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    fs::write(ssh.join("config"), "Include blocked/*\n").unwrap();
    fs::write(ssh.join("blocked"), "not a directory").unwrap();
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let inv = load_test_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
    assert!(!inv.complete);
    assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Unreadable));
    assert!(!inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Missing));
}

#[cfg(unix)]
#[test]
fn ssh_inventory_non_utf8_glob_name_is_incomplete() {
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(ssh.join("parts")).unwrap();
    fs::write(ssh.join("config"), "Include parts/*\n").unwrap();
    fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(ssh.join("parts").join(std::ffi::OsString::from_vec(vec![0xff])), "Host hidden\n").unwrap();
    let inv = load_test_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
    assert!(!inv.complete);
    assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Unreadable));
}

#[test]
fn ssh_inventory_read_budget_boundaries_are_exact() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    let main = b"Include child\n";
    let child = b"#\n";
    fs::write(ssh.join("config"), main).unwrap();
    fs::write(ssh.join("child"), child).unwrap();
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let exact = InventoryLimits { max_source_bytes: main.len() as u64, max_total_bytes: (main.len() + child.len()) as u64, max_files: 2, ..InventoryLimits::default() };
    let inv = load_test_inventory(home.path(), &|_| None, exact).unwrap();
    assert!(inv.complete);

    let one_over_total = InventoryLimits { max_source_bytes: main.len() as u64, max_total_bytes: (main.len() + child.len() - 1) as u64, max_files: 2, ..InventoryLimits::default() };
    let inv = load_test_inventory(home.path(), &|_| None, one_over_total).unwrap();
    assert!(!inv.complete);
    assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::ByteLimit));

    fs::write(ssh.join("child"), vec![b'x'; main.len() + 1]).unwrap();
    let one_over_source = InventoryLimits { max_source_bytes: main.len() as u64, max_total_bytes: u64::MAX, max_files: 2, ..InventoryLimits::default() };
    let inv = load_test_inventory(home.path(), &|_| None, one_over_source).unwrap();
    assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Oversized));

    let one_over_files = InventoryLimits { max_files: 1, ..InventoryLimits::default() };
    let inv = load_test_inventory(home.path(), &|_| None, one_over_files).unwrap();
    assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::FileLimit));
}

#[test]
fn ssh_inventory_deadline_uses_an_advanced_test_clock() {
    use std::cell::Cell;
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join(".ssh")).unwrap();
    fs::write(home.path().join(".ssh/config"), "Host dev\n User x\n").unwrap();
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.path().join(".ssh/config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let ticks = Cell::new(0u64);
    let inv = load_inventory_with_clock(
        home.path(),
        &|_| None,
        InventoryLimits { deadline: Duration::from_millis(3), ..InventoryLimits::default() },
        &|| {
            let next = ticks.get() + 1;
            ticks.set(next);
            Duration::from_millis(next)
        },
    )
    .unwrap();
    assert!(!inv.complete);
    assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Deadline));
}

#[test]
fn ssh_inventory_real_clock_smoke_only() {
    let home = tempfile::tempdir().unwrap();
    let _ = load_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
}

#[test]
fn ssh_parser_work_is_linear_for_many_blocks() {
    let mut bytes = Vec::new();
    for n in 0..20_000 {
        bytes.extend_from_slice(format!("Host h{n}\n User u\n").as_bytes());
    }
    let (doc, steps) = super::parse::parse_document_with_steps(&bytes);
    assert_eq!(doc.blocks.len(), 20_000);
    // The counter records byte advances in line scanning, directive-token scanning, and argument
    // lexing, plus each completed block insertion. It does not measure uncounted parser work.
    assert!(
        steps <= 5 * bytes.len() + doc.blocks.len(),
        "counted scan/lex byte advances and block insertions exceeded the bound: {steps}"
    );
}

#[test]
fn ssh_include_chain_records_line_and_scope_per_occurrence() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    fs::write(ssh.join("config"), "Host one\n Include child\nMatch all\n Include child\n").unwrap();
    fs::write(ssh.join("child"), "Host child\n").unwrap();
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let inv = load_test_inventory(home.path(), &|_| None, InventoryLimits::default()).unwrap();
    let frames: Vec<_> = inv
        .entries
        .iter()
        .filter(|e| e.aliases == ["child"])
        .map(|e| e.provenance.include_chain.last().unwrap().clone())
        .collect();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].line, 2);
    assert_eq!(frames[0].scope, "Host one");
    assert_eq!(frames[1].line, 4);
    assert_eq!(frames[1].scope, "Match all");
}

#[test]
fn ssh_add_rejects_every_id_bearing_row_before_emission() {
    let (_home, inv) = inventory_from(b"Host old\n");
    for (keyword, value) in [("Port", "0"), ("Host", "other"), ("X", "bad\nvalue")] {
        let mut draft = EntryDraft::new("new");
        draft.options.push(FreeOption {
            id: Some(OccurrenceId(1)),
            keyword: keyword.into(),
            value: value.into(),
        });
        assert!(matches!(
            prepare_change(&inv.main, &inv, Mutation::Add(draft)),
            Err(ConfigError::OccurrenceIdNotAllowed)
        ));
    }
}

#[test]
fn ssh_argument_spans_include_escaped_whitespace_and_edits_reparse() {
    let original = b"Host dev\n IdentityFile old\\ \n X old # note\n";
    let (_home, inv) = inventory_from(original);
    let identity = inv
        .document
        .directives
        .iter()
        .find(|directive| inv.document.keyword(directive).eq_ignore_ascii_case(b"identityfile"))
        .unwrap();
    assert_eq!(inv.document.argument_bytes(identity), b"old\\ ");
    assert_eq!(identity.decoded_arguments.as_deref(), Some(["old ".to_string()].as_slice()));

    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    draft.identity_file = Some("tail\\".into());
    let x = draft.options.iter_mut().find(|option| option.keyword == "X").unwrap();
    x.value = "new\\".into();
    let out = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft })
        .unwrap()
        .bytes;
    assert_eq!(
        out,
        b"Host dev\n IdentityFile \"tail\\\\\"\n X new\\\\ # note\n"
    );
    let reparsed = parse_document(&out);
    assert!(reparsed.reliable);
    let values: Vec<_> = reparsed
        .directives
        .iter()
        .skip(1)
        .map(|directive| directive.decoded_arguments.clone().unwrap())
        .collect();
    assert_eq!(
        values,
        [vec![String::from("tail\\")], vec![String::from("new\\")]]
    );
}

#[test]
fn ssh_prepare_change_reparse_catches_a_wrong_span() {
    let (_home, inv) = inventory_from(b"Host dev\n User old # note\n");
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    draft.user = Some("new".into());
    assert!(matches!(
        super::edit::prepare_change_with_wrong_span(
            &inv.main,
            &inv,
            Mutation::Update { id: dev.id, draft }
        ),
        Err(ConfigError::InternalConsistency)
    ));
}

#[test]
fn ssh_update_refuses_an_occurrence_id_from_another_block_without_changing_bytes() {
    let (_home, inv) = inventory_from(b"Host one\n    Foo one-key\nHost two\n    Foo two-key\n");
    let one = entry(&inv, "one");
    let two = entry(&inv, "two");
    let mut one_draft = draft_for_entry(&inv, one.id).unwrap();
    let two_draft = draft_for_entry(&inv, two.id).unwrap();
    one_draft.options.push(two_draft.options[0].clone());
    let before = inv.main.bytes.clone();
    assert!(matches!(
        prepare_change(
            &inv.main,
            &inv,
            Mutation::Update {
                id: one.id,
                draft: one_draft,
            },
        ),
        Err(ConfigError::OccurrenceIdNotAllowed)
    ));
    assert_eq!(inv.main.bytes, before);
}

#[test]
fn ssh_free_validation_rejects_empty_arguments_and_bad_jump_hosts() {
    assert!(matches!(validate_free_option("X", "# only"), Err(ConfigError::MissingOptionValue)));
    assert!(matches!(validate_free_option("Port", "\"\""), Err(ConfigError::InvalidPort)));
    assert!(matches!(
        validate_free_option("ProxyJump", "\"\""),
        Err(ConfigError::InvalidProxyJump)
    ));
    for bad in ["=", "-host", "host."] {
        assert!(validate_proxy_jump(bad).is_err(), "{bad}");
    }
    for good in ["%h", "${JUMP}"] {
        validate_proxy_jump(good).unwrap();
    }
}

#[test]
fn ssh_disabled_named_field_is_enforced_from_the_original_block() {
    let (_home, inv) = inventory_from(b"Host dev\n User alice extra\n");
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    draft.disabled_fields.clear();
    draft.user = Some("bob".into());
    assert!(matches!(
        prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft }),
        Err(ConfigError::FieldDisabled { field: Field::User })
    ));
}

#[test]
fn ssh_inventory_row_budget_is_shared_across_recursive_traversal() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    fs::write(ssh.join("config"), "Include child\nHost main\n").unwrap();
    fs::write(ssh.join("child"), "Host child\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let limited = load_test_inventory(
        home.path(),
        &|_| None,
        InventoryLimits {
            max_entries: 2,
            ..InventoryLimits::default()
        },
    )
    .unwrap();
    assert!(!limited.complete);
    assert_eq!(limited.entries.len(), 2);
    assert!(limited.diagnostics.iter().any(|d| d.kind == DiagnosticKind::EntryLimit));
    let exact = load_test_inventory(
        home.path(),
        &|_| None,
        InventoryLimits {
            max_entries: 3,
            ..InventoryLimits::default()
        },
    )
    .unwrap();
    assert!(exact.complete);
    assert_eq!(exact.entries.len(), 3);
}

#[test]
fn ssh_inventory_inserted_tilde_is_literal_and_percent_scanning_is_one_pass() {
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(ssh.join("~/")).unwrap();
    fs::write(ssh.join("~/child"), "Host literal-tilde\n").unwrap();
    fs::write(ssh.join("config"), "Include ${X}\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let inv = load_test_inventory(
        home.path(),
        &|name| (name == "X").then(|| "~/child".into()),
        InventoryLimits::default(),
    )
    .unwrap();
    assert_eq!(entry(&inv, "literal-tilde").aliases, ["literal-tilde"]);
    assert_eq!(
        super::inventory::expand_include_for_test(home.path(), &|_| None, "%%d"),
        Ok(std::path::PathBuf::from("%d"))
    );
    assert_eq!(
        super::inventory::expand_include_for_test(home.path(), &|_| None, "%d/%x"),
        Err(DiagnosticKind::DynamicInclude)
    );
}

#[cfg(unix)]
#[test]
fn ssh_inventory_expands_a_non_utf8_home_without_loss() {
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let home = root
        .path()
        .join(std::ffi::OsString::from_vec(vec![b'h', 0xff, b'm']));
    let ssh = home.join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    fs::write(ssh.join("config"), "Include %d/.ssh/child\n").unwrap();
    fs::write(ssh.join("child"), "Host child\n").unwrap();
    fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    let inv = load_test_inventory(&home, &|_| None, InventoryLimits::default()).unwrap();
    assert_eq!(entry(&inv, "child").aliases, ["child"]);
}

#[test]
fn ssh_inventory_final_deadline_check_covers_empty_globs() {
    use std::cell::Cell;
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(ssh.join("empty")).unwrap();
    fs::write(ssh.join("config"), "Include empty/*.conf\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let hooks = super::inventory::TestHooks {
        child_open_count: Cell::new(0),
        child_parsed_line_count: Cell::new(0),
        directory_open_count: Cell::new(0),
        fail_read_dir: None,
        final_completion_stage: std::cell::Cell::new(false),
    };
    // The clock passes the deadline only once the walk reaches its final completion check, so
    // only that production check can report it.
    let clock = || {
        if hooks.final_completion_stage.get() {
            Duration::MAX
        } else {
            Duration::ZERO
        }
    };
    let inv = super::inventory::load_inventory_with_test_hooks(
        home.path(),
        &|_| None,
        InventoryLimits::default(),
        &clock,
        &hooks,
    )
    .unwrap();
    assert!(!inv.complete);
    assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Deadline));
}

#[test]
fn ssh_inventory_rejects_before_child_open_and_covers_source_boundaries() {
    use std::cell::Cell;
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    let main = b"Include child\n";
    fs::write(ssh.join("config"), main).unwrap();
    fs::write(ssh.join("child"), vec![b'x'; main.len() + 1]).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let hooks = super::inventory::TestHooks {
        child_open_count: Cell::new(0),
        child_parsed_line_count: Cell::new(0),
        directory_open_count: Cell::new(0),
        fail_read_dir: None,
        final_completion_stage: std::cell::Cell::new(false),
    };
    let inv = super::inventory::load_inventory_with_test_hooks(
        home.path(),
        &|_| None,
        InventoryLimits {
            max_source_bytes: main.len() as u64,
            ..InventoryLimits::default()
        },
        &|| Duration::ZERO,
        &hooks,
    )
    .unwrap();
    assert!(!inv.complete);
    assert_eq!(hooks.child_open_count.get(), 0);

    fs::write(ssh.join("child"), vec![b'#'; main.len()]).unwrap();
    let exact = load_test_inventory(
        home.path(),
        &|_| None,
        InventoryLimits {
            max_source_bytes: main.len() as u64,
            ..InventoryLimits::default()
        },
    )
    .unwrap();
    assert!(exact.complete);
    let unlimited = load_test_inventory(
        home.path(),
        &|_| None,
        InventoryLimits {
            max_source_bytes: u64::MAX,
            max_total_bytes: u64::MAX,
            ..InventoryLimits::default()
        },
    )
    .unwrap();
    assert!(unlimited.complete);
}

#[test]
fn ssh_inventory_injected_directory_iterator_failure_is_incomplete() {
    use std::cell::Cell;
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(ssh.join("parts")).unwrap();
    fs::write(ssh.join("config"), "Include parts/*\n").unwrap();
    fs::write(ssh.join("parts/child"), "Host child\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let hooks = super::inventory::TestHooks {
        child_open_count: Cell::new(0),
        child_parsed_line_count: Cell::new(0),
        directory_open_count: Cell::new(0),
        fail_read_dir: Some(ssh.join("parts")),
        final_completion_stage: std::cell::Cell::new(false),
    };
    let inv = super::inventory::load_inventory_with_test_hooks(
        home.path(),
        &|_| None,
        InventoryLimits::default(),
        &|| Duration::ZERO,
        &hooks,
    )
    .unwrap();
    assert!(!inv.complete);
    assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Unreadable));
    assert!(!inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Missing));
}

#[cfg(unix)]
#[test]
fn ssh_inventory_non_utf8_wildcard_component_fails_closed() {
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let home_name = std::ffi::OsString::from_vec(vec![b'h', 0xff, b'm']);
    let home = root.path().join(&home_name);
    let ssh = home.join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    fs::write(ssh.join("config"), "Include %d-*.conf\nHost child\n").unwrap();
    let mut sibling_name = home_name;
    sibling_name.push("-child.conf");
    fs::write(root.path().join(sibling_name), "Host child\n").unwrap();
    fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();

    let inv = load_test_inventory(&home, &|_| None, InventoryLimits::default()).unwrap();
    assert!(!inv.complete);
    assert!(inv
        .diagnostics
        .iter()
        .any(|d| d.kind == DiagnosticKind::DynamicInclude));
    assert_eq!(inv.entries.iter().filter(|e| e.aliases == ["child"]).count(), 1);
}

#[test]
fn ssh_add_verifier_rejects_wrong_restoration_and_extra_blocks() {
    let (_home, inv) = inventory_from(b"User global\nHost old\n");
    let mutation = Mutation::Add(EntryDraft::new("new"));
    for bad in [
        b"Host new\nHost wrong\nUser global\nHost old\n".as_slice(),
        b"Host new\nHost *\nHost extra\nUser global\nHost old\n",
    ] {
        assert!(matches!(
            super::edit::verify_prepared_change_for_test(&inv, &mutation, bad),
            Err(ConfigError::InternalConsistency)
        ));
    }
}

#[test]
fn ssh_update_verifier_rejects_a_header_that_swallows_the_next_block() {
    let (_home, inv) = inventory_from(b"Host dev\n User alice\nHost next\n User bob\n");
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    draft.user = Some("new".into());
    let mutation = Mutation::Update { id: dev.id, draft };
    let bad = b"Host dev\n User new\nHost other #Host next\n User bob\n";
    assert!(matches!(
        super::edit::verify_prepared_change_for_test(&inv, &mutation, bad),
        Err(ConfigError::InternalConsistency)
    ));
}

#[test]
fn ssh_update_verifier_rejects_a_directive_slipped_into_the_preceding_block() {
    let (_home, inv) =
        inventory_from(b"Host prev\n User bob\nHost dev\n User alice\nHost next\n User carol\n");
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    draft.user = Some("new".into());
    let mutation = Mutation::Update { id: dev.id, draft };
    let bad = b"Host prev\n User bob\n Port 2222\nHost dev\n User new\nHost next\n User carol\n";
    assert!(matches!(
        super::edit::verify_prepared_change_for_test(&inv, &mutation, bad),
        Err(ConfigError::InternalConsistency)
    ));
    // The edit the generator really makes still passes.
    let good = b"Host prev\n User bob\nHost dev\n User new\nHost next\n User carol\n";
    assert!(super::edit::verify_prepared_change_for_test(&inv, &mutation, good).is_ok());
}

#[test]
fn ssh_update_verifier_uses_original_ownership_boundary_for_retained_comments() {
    let cases: &[(&[u8], &[u8])] = &[
        (
            b"Host dev\n User alice # keep\nHost next\n",
            b"Host dev\n # keep\nHost next\n",
        ),
        (
            b"Host dev\r\n User alice # keep\r\nHost next\r\n",
            b"Host dev\r\n # keep\r\nHost next\r\n",
        ),
        (b"Host dev\n User alice # keep", b"Host dev\n # keep"),
        (
            b"Host dev\n # inside\n User alice\nHost next\n",
            b"Host dev\n # inside\nHost next\n",
        ),
        (
            b"Host dev\r\n # inside\r\n User alice\r\nHost next\r\n",
            b"Host dev\r\n # inside\r\nHost next\r\n",
        ),
        (b"Host dev\n # inside\n User alice", b"Host dev\n # inside"),
    ];
    for (original, expected) in cases {
        let (_home, inv) = inventory_from(original);
        let dev = entry(&inv, "dev");
        let mut draft = draft_for_entry(&inv, dev.id).unwrap();
        draft.user = None;
        let out = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft })
            .unwrap()
            .bytes;
        assert_eq!(&out, expected, "{:?}", String::from_utf8_lossy(original));
    }
}

#[test]
fn ssh_free_tail_backslash_is_protected_before_trailing_space() {
    let (_home, inv) = inventory_from(b"Host dev\n X old \n");
    let dev = entry(&inv, "dev");
    let mut draft = draft_for_entry(&inv, dev.id).unwrap();
    draft.options[0].value = "new\\".into();
    let out = prepare_change(&inv.main, &inv, Mutation::Update { id: dev.id, draft })
        .unwrap()
        .bytes;
    assert_eq!(out, b"Host dev\n X new\\\\ \n");
    assert_eq!(parse_document(&out).directives[1].decoded_arguments.as_deref(), Some(["new\\".to_string()].as_slice()));
}

#[test]
fn ssh_inventory_line_limit_counts_content_not_crlf_terminators() {
    use super::parse::{parse_document_for_inventory, ParseStop, MAX_EDITABLE_LINE_BYTES};
    for ending in [b"\n".as_slice(), b"\r\n"] {
        let mut exact = vec![b'#'; MAX_EDITABLE_LINE_BYTES];
        exact.extend_from_slice(ending);
        let (doc, stop) = parse_document_for_inventory(
            &exact,
            1,
            Duration::from_secs(1),
            &|| Duration::ZERO,
        );
        assert_eq!(stop, None, "exact {ending:?}");
        assert_eq!(doc.lines[0].content.len(), MAX_EDITABLE_LINE_BYTES);

        let mut over = vec![b'#'; MAX_EDITABLE_LINE_BYTES + 1];
        over.extend_from_slice(ending);
        let (_, stop) = parse_document_for_inventory(
            &over,
            1,
            Duration::from_secs(1),
            &|| Duration::ZERO,
        );
        assert_eq!(stop, Some(ParseStop::LineLimit), "over {ending:?}");
    }
}

#[test]
fn ssh_global_row_is_admitted_at_its_first_directive() {
    use super::parse::{parse_document_for_inventory, ParseStop, MAX_EDITABLE_LINE_BYTES};
    let mut source = b"User x\n".to_vec();
    source.extend(std::iter::repeat_n(b'x', MAX_EDITABLE_LINE_BYTES + 1));
    source.push(b'\n');
    let (doc, stop) = parse_document_for_inventory(
        &source,
        0,
        Duration::from_secs(1),
        &|| Duration::ZERO,
    );
    assert_eq!(stop, Some(ParseStop::EntryLimit));
    assert_eq!(doc.lines.len(), 1);
    assert!(doc.directives.is_empty());

    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    fs::write(ssh.join("config"), "Include child\n").unwrap();
    fs::write(ssh.join("child"), &source).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let hooks = super::inventory::TestHooks {
        child_open_count: std::cell::Cell::new(0),
        child_parsed_line_count: std::cell::Cell::new(0),
        directory_open_count: std::cell::Cell::new(0),
        fail_read_dir: None,
        final_completion_stage: std::cell::Cell::new(false),
    };
    let inv = super::inventory::load_inventory_with_test_hooks(
        home.path(),
        &|_| None,
        InventoryLimits {
            max_entries: 1,
            ..InventoryLimits::default()
        },
        &|| Duration::ZERO,
        &hooks,
    )
    .unwrap();
    assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::EntryLimit));
    assert_eq!(hooks.child_parsed_line_count.get(), 1);
}

#[test]
fn ssh_inventory_checks_deadline_before_each_base_directory() {
    use std::cell::Cell;
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    fs::create_dir_all(ssh.join("roots/a")).unwrap();
    fs::create_dir_all(ssh.join("roots/b")).unwrap();
    fs::write(ssh.join("config"), "Include roots/*/*.conf\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(ssh.join("config"), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let hooks = super::inventory::TestHooks {
        child_open_count: Cell::new(0),
        child_parsed_line_count: Cell::new(0),
        directory_open_count: Cell::new(0),
        fail_read_dir: None,
        final_completion_stage: std::cell::Cell::new(false),
    };
    let inv = super::inventory::load_inventory_with_test_hooks(
        home.path(),
        &|_| None,
        InventoryLimits {
            deadline: Duration::from_millis(1),
            ..InventoryLimits::default()
        },
        &|| {
            if hooks.directory_open_count.get() >= 2 {
                Duration::from_millis(1)
            } else {
                Duration::ZERO
            }
        },
        &hooks,
    )
    .unwrap();
    assert!(!inv.complete);
    assert!(inv.diagnostics.iter().any(|d| d.kind == DiagnosticKind::Deadline));
    assert_eq!(hooks.directory_open_count.get(), 2);
}

#[test]
fn ssh_prefix_components_never_count_as_wildcards() {
    for prefix in [r"\\?\C:\", r"\\?\UNC\server\share\"] {
        assert!(!super::inventory::path_part_has_wildcard_for_test(
            false,
            std::ffi::OsStr::new(prefix)
        ));
    }
    assert!(super::inventory::path_part_has_wildcard_for_test(
        true,
        std::ffi::OsStr::new("*.conf")
    ));
}

#[cfg(windows)]
#[test]
fn ssh_windows_prefixes_are_structural_and_never_enumerated_by_tests() {
    use std::path::Path;
    let ssh = Path::new(r"C:\home\.ssh");
    for pattern in [
        r"C:\parts\*.conf",
        r"\\server\share\*.conf",
        r"\\?\C:\parts\*.conf",
        r"\\?\UNC\server\share\*.conf",
    ] {
        let path = Path::new(pattern);
        let prefix = super::inventory::path_before_first_wildcard(path, ssh);
        assert_eq!(prefix, path.parent().unwrap());
    }
}

#[test]
fn ssh_snapshot_home_and_path_are_checked_independently() {
    let (_home, inv) = inventory_from(b"Host dev\n");
    let mut wrong_home = inv.main.clone();
    wrong_home.home.push("other");
    assert!(matches!(
        prepare_change(&wrong_home, &inv, Mutation::Add(EntryDraft::new("new"))),
        Err(ConfigError::SnapshotMismatch)
    ));
    let mut wrong_path = inv.main.clone();
    wrong_path.path.push("other");
    assert!(matches!(
        prepare_change(&wrong_path, &inv, Mutation::Add(EntryDraft::new("new"))),
        Err(ConfigError::SnapshotMismatch)
    ));
}

#[test]
fn ssh_presentation_preserves_braces_and_both_cleanup_warnings() {
    use crate::i18n::{trf, with_lang, Lang};
    for lang in Lang::ALL {
        with_lang(lang, || {
            for (template, first, second) in [
                ("Cannot delete {alias}; used by profiles: {profiles}.", "alias", "profiles"),
                ("Alias {alias} already occurs at {source}.", "alias", "source"),
                ("Cannot save SSH configuration at {path}: {error}", "path", "error"),
            ] {
                let left = format!("a{{{second}}}");
                let right = format!("b{{{first}}}");
                let rendered = trf(template, &[(first, &left), (second, &right)]);
                assert!(rendered.contains(&left));
                assert!(rendered.contains(&right));
            }
            let report = CleanupReport {
                detail: Some(std::io::Error::other("issue-{path}")),
                retained_directory: Some("dir-{error}".into()),
            };
            let details = report.localized_details();
            assert_eq!(details.lines().count(), 2);
            assert!(details.contains("issue-{path}"));
            assert!(details.contains("dir-{error}"));
            assert_eq!(details.contains("暂存"), lang == Lang::ZhCn);
            assert!(CleanupReport::default().localized_details().is_empty());
        });
    }
}

#[test]
fn ssh_chrome_covers_all_dynamic_labels_reasons_and_errors() {
    let keys = chrome();
    for field in [Field::Alias, Field::HostName, Field::User, Field::Port, Field::IdentityFile, Field::ProxyJump, Field::OptionValue] {
        assert!(keys.contains(&field.name()));
    }
    assert!(keys.contains(&FieldBlockReason::MultipleArguments.message()));
    for reason in [WriteBlock::IncludedFile, WriteBlock::PatternsOrMultipleNames, WriteBlock::MatchBlock, WriteBlock::GlobalOptions, WriteBlock::ContainsInclude, WriteBlock::DuplicateAlias, WriteBlock::UnsupportedSyntax, WriteBlock::WrongOwner, WriteBlock::UnsafeMode, WriteBlock::NonRegular, WriteBlock::MultipleHardLinks, WriteBlock::ReadOnlyFile, WriteBlock::PosixAcl, WriteBlock::SpecialMode, WriteBlock::UnsafeSshDirectory, WriteBlock::UnsafeParent] {
        assert!(keys.contains(&reason.message()));
    }
    let errors = [
        ConfigError::InvalidAlias,
        ConfigError::InvalidOptionName,
        ConfigError::MissingOptionValue,
        ConfigError::InvalidControl { field: Field::User },
        ConfigError::NotSingleArgument { field: Field::User },
        ConfigError::InvalidQuoting { field: Field::User },
        ConfigError::InvalidPort,
        ConfigError::InvalidProxyJump,
        ConfigError::RenameNotAllowed,
        ConfigError::OccurrenceIdNotAllowed,
        ConfigError::FieldDisabled { field: Field::User },
        ConfigError::InternalConsistency,
        ConfigError::AliasExists {
            alias: "x".into(),
            provenance: Provenance {
                file: "config".into(),
                line: 1,
                include_chain: Vec::new(),
            },
        },
        ConfigError::IncompleteDiscovery,
        ConfigError::CanonicalFinal,
        ConfigError::LimitsExceeded,
        ConfigError::ReadOnly(WriteBlock::IncludedFile),
        ConfigError::StaleEntry,
        ConfigError::SnapshotMismatch,
        ConfigError::Read {
            path: "config".into(),
            source: std::io::Error::other("test"),
        },
        ConfigError::Save {
            path: "config".into(),
            source: std::io::Error::other("test"),
        },
        ConfigError::CannotPreserveMetadata,
        ConfigError::TempIncluded,
        ConfigError::ProfilesUsingAlias {
            alias: "dev".into(),
            profiles: "work".into(),
        },
        ConfigError::ProfileGuard,
        ConfigError::CannotCheckSecurityMetadata,
        ConfigError::CreatedDirectoryChanged { path: ".ssh".into() },
        ConfigError::Indeterminate { path: "config".into(), cleanup: Default::default() },
        ConfigError::StagingCleanup {
            path: "staged".into(),
            cleanup: Default::default(),
            original: Box::new(ConfigError::CannotPreserveMetadata),
        },
        ConfigError::Unsupported,
    ];
    for error in errors {
        assert!(keys.contains(&error.message_key()), "{}", error.message_key());
    }
}

use super::*;
use crate::proto::{HistoryLimit, CAN_SESSION_HISTORY, CAN_SESSION_WORKSPACES};

const ALL: HistoryLimit = HistoryLimit {
    max_lines: u32::MAX,
    max_bytes: u32::MAX,
};

#[test]
fn workspaces_follow_the_creator_not_the_shell_or_later_attachments() {
    let server = TestServer::start();
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let start = root.join("src");
    std::fs::create_dir(&start).unwrap();
    let other = tempfile::tempdir().unwrap();
    let first = server.client();
    let second = server.client();
    assert!(first.can(CAN_SESSION_WORKSPACES));
    let create = |client: &Client, name: &str, root: &std::path::Path| {
        client.attach_with_options(
            name,
            start.to_str().unwrap(),
            "/bin/sh",
            6,
            80,
            crate::AttachOptions {
                workspace_root: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
    };
    assert!(create(&first, "invalid", &root.join("missing")).is_err());
    assert!(second.workspaces().unwrap().workspaces.is_empty());
    let shell = create(&first, "demo", &root).unwrap();
    let group = second.workspaces().unwrap().workspaces.remove(0);
    let instance = group.sessions[0].instance.as_deref().unwrap();
    assert_eq!(group.root, root.to_str().unwrap());
    let _peer = create(&second, "demo", other.path()).unwrap();
    let _same = create(&second, "x", &root).unwrap();
    let _different = create(&second, "y", other.path()).unwrap();
    let _legacy = attach(&server, "unassigned");
    let _late = create(&second, "unassigned", &root).unwrap();
    second.set_session_label("demo", "build").unwrap();
    shell
        .input(format!("cd '{}' && echo $((12000+345))\r", other.path().display()).as_bytes())
        .unwrap();
    read_until(&shell, "12345").unwrap();
    let list = first.workspaces().unwrap();
    assert_eq!(list.workspaces.len(), 2);
    assert_eq!(list.unassigned.len(), 1);
    assert_eq!(list.unassigned[0].session.name, "unassigned");
    let found = list.workspaces.iter().find(|w| w.id == group.id).unwrap();
    assert_eq!(found.sessions.len(), 2);
    let demo = &found.sessions[0];
    assert_eq!(demo.session.name, "demo");
    assert_eq!(demo.session.clients, 2);
    assert_eq!(demo.session.display_name, "build");
    assert_eq!(demo.instance.as_deref(), Some(instance));
    #[cfg(target_os = "linux")]
    assert_eq!(
        demo.session.dir,
        other.path().canonicalize().unwrap().to_str().unwrap()
    );
    first.kill("demo").unwrap();
    wait_for("demo removed", || {
        !first.list().unwrap().iter().any(|s| s.name == "demo")
    });
    assert!(second.resume("demo", instance, None).is_err());
    let replacement = create(&first, "demo", &root).unwrap();
    assert!(replacement.created());
    assert!(second.resume("demo", instance, Some(ALL)).is_err());
    assert_eq!(
        first
            .list()
            .unwrap()
            .iter()
            .find(|s| s.name == "demo")
            .unwrap()
            .clients,
        1
    );
}

#[test]
fn resume_during_output_has_one_copy_of_each_row_and_preserves_shell_state() {
    let server = TestServer::start();
    let shell = server
        .client()
        .attach("busy", "/", "/bin/sh", 6, 80)
        .unwrap();
    let mobile = server.client();
    assert!(mobile.can(CAN_SESSION_HISTORY));
    let instance = mobile
        .workspaces()
        .unwrap()
        .unassigned
        .remove(0)
        .instance
        .unwrap();
    // Input can arrive before the first prompt. Start the numbered stream on a fresh row.
    shell.input(b"printf '\\n'; saved=123; i=1; while [ $i -le 80 ]; do printf 'row-%03d\\n' $i; i=$((i+1)); sleep 0.01; done; echo $((saved+10000))\r").unwrap();
    read_until(&shell, "row-020").unwrap();
    let (joined, info) = mobile.resume("busy", &instance, Some(ALL)).unwrap();
    assert!(!joined.created());
    assert_eq!((info.rows, info.cols), (6, 80));
    let history = info.history.unwrap();
    assert!(!history.truncated);
    assert!(history.lines.iter().any(|s| s == "row-001"), "{history:?}");
    let mut terminal = vt100::Parser::new(
        info.rows.try_into().unwrap(),
        info.cols.try_into().unwrap(),
        200,
    );
    let mut received = 0;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !terminal.screen().contents().contains("10123") {
        let Some(Incoming::Output(bytes)) = joined
            .next_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
        else {
            panic!("lost the live shell")
        };
        received += bytes.len() as u64;
        terminal.process(&bytes);
    }
    assert!(
        received > joined.snapshot_bytes().unwrap(),
        "missing live delivery"
    );
    let mut rows = history.lines;
    for offset in (1..=terminal.screen().scrollback_len()).rev() {
        terminal.screen_mut().set_scrollback(offset);
        rows.push(terminal.screen().rows(0, 80).next().unwrap());
    }
    terminal.screen_mut().set_scrollback(0);
    rows.extend(terminal.screen().rows(0, 80));
    let numbered: Vec<_> = rows.into_iter().filter(|s| s.starts_with("row-")).collect();
    assert_eq!(
        numbered,
        (1..=80).map(|i| format!("row-{i:03}")).collect::<Vec<_>>()
    );
    joined.input(b"echo $((saved+20000))\r").unwrap();
    read_until(&joined, "20123").unwrap();
    joined.detach();
    shell.detach();
    let (fresh, info) = server
        .client()
        .resume(
            "busy",
            &instance,
            Some(HistoryLimit {
                max_lines: 2,
                ..ALL
            }),
        )
        .unwrap();
    let h = info.history.unwrap();
    assert!(h.truncated);
    assert_eq!(h.lines.len(), 2);
    assert!(!fresh.created());
}

#[test]
fn history_limits_rendered_rows_and_respects_clear_and_alternate_screen() {
    let mut parser = vt100::Parser::new(
        2.try_into().unwrap(),
        80.try_into().unwrap(),
        crate::agent_screen::HISTORY_ROWS,
    );
    parser.process("old\r\n\x1b]52;c;SECRET\x07中\r\nvisible\r\nend".as_bytes());
    let read = |p: &mut vt100::Parser, max_bytes| {
        crate::agent_screen::resume_info(p.screen_mut(), Some(HistoryLimit { max_bytes, ..ALL }))
    };
    let before = parser.screen().contents();
    let h = read(&mut parser, 8).history.unwrap();
    assert_eq!(h.lines, ["old", "中"]);
    assert_eq!(h.bytes, 8);
    assert!(!h.truncated);
    assert_eq!(read(&mut parser, 4).history.unwrap().lines, ["中"]);
    assert!(read(&mut parser, 3).history.unwrap().lines.is_empty());
    assert!(read(&mut parser, 0).history.unwrap().truncated);
    assert_eq!(parser.screen().contents(), before);
    parser.process(b"\x1b[?1049hALT");
    let alt = read(&mut parser, 100);
    assert!(alt.alternate_screen && alt.history.unwrap().lines.is_empty());
    parser.process(b"\x1b[?1049l\x1b[2J");
    assert_eq!(read(&mut parser, 100).history.unwrap().lines, ["old", "中"]);
    parser.process(b"\x1b[3J");
    assert!(read(&mut parser, 100).history.unwrap().lines.is_empty());
}

#[test]
fn fresh_stdio_client_can_request_pre_attach_rows_without_replaying_commands() {
    let server = TestServer::start();
    let shell = server
        .client()
        .attach("demo", "/", "/bin/sh", 24, 80)
        .unwrap();
    shell
        .input(b"n=1; printf '\\nBEFORE_%s\\n' ACTIVITY; seq 1 140; echo AFTER_$((n+99))\r")
        .unwrap();
    read_until(&shell, "AFTER_100").unwrap();
    shell.detach();
    let (mut tx, mut rx, relay) = greeted_relay(&server);
    let mut ask = |request: serde_json::Value| {
        write_frame(&mut tx, &Frame::json(Kind::Request, &request)).unwrap();
        let reply = read_frame(&mut rx).unwrap().unwrap();
        assert_eq!(reply.kind, Kind::Reply);
        reply.parse::<crate::proto::Reply>().unwrap().ok.unwrap()
    };
    let list = ask(serde_json::json!({"id":1,"op":"workspaces"}));
    let entry = &list["unassigned"][0];
    assert_eq!(entry["name"], "demo");
    let reply = ask(serde_json::json!({"id":2,"op":"resume","name":"demo",
        "instance":entry["instance"],"history":{"max_lines":200,"max_bytes":4096}}));
    assert_eq!(reply["created"], false);
    let history = &reply["resume"]["history"];
    assert_eq!(history["truncated"], false);
    assert!(history["lines"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l == "BEFORE_ACTIVITY"));
    assert!(!history["lines"].to_string().contains("AFTER_100"));
    let frame = read_frame(&mut rx).unwrap().unwrap();
    assert_eq!(frame.kind, Kind::Data);
    let snapshot = String::from_utf8_lossy(&frame.body[4..]);
    assert!(snapshot.contains("AFTER_100"));
    assert!(!snapshot.contains("BEFORE_ACTIVITY"));
    drop(tx);
    relay_ended(relay, server);
}

#[test]
fn scrollback_capacity_and_budget_apply_even_to_oversized_requests() {
    let mut parser = vt100::Parser::new(
        2.try_into().unwrap(),
        200.try_into().unwrap(),
        crate::agent_screen::HISTORY_ROWS,
    );
    let wide = format!("{}\r\n", "\"".repeat(190));
    for _ in 0..2100 {
        parser.process(wide.as_bytes());
    }
    let info = crate::agent_screen::resume_info(parser.screen_mut(), Some(ALL));
    assert!(serde_json::to_vec(&info).unwrap().len() < crate::proto::MAX_BODY);
    let h = info.history.unwrap();
    assert!(h.at_capacity && h.truncated);
    assert_eq!(h.lines.len(), (256 * 1024) / 191);
    assert_eq!(h.bytes, h.lines.len() * 191);
}

use super::*;

#[test]
fn explicit_default_survives_reopen_but_not_clear_or_a_different_profile() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("one/outlook-client-id");
    let app = "01234567-89ab-4cde-8fab-0123456789ab";
    assert!(saved_client(&path)?.is_none());
    set_client(&path, app)?;
    assert_eq!(saved_client(&path)?.as_deref(), Some(app));
    assert!(saved_client(&dir.path().join("other/outlook-client-id"))?.is_none());
    assert!(set_client(&path, "invalid").is_err());
    assert_eq!(saved_client(&path)?.as_deref(), Some(app));
    set_client(&path, "clear")?;
    assert!(saved_client(&path)?.is_none());
    Ok(())
}

#[test]
fn client_id_is_for_one_run_only_and_empty_input_cancels() -> Result<()> {
    const APP: &str = "01234567-89ab-4cde-8fab-0123456789ab";
    let manual = choose_client(None, || Ok(format!("  {APP}  \r\n")))?;
    assert_eq!(manual.as_deref(), Some(APP));
    for blank in ["", " \n", "\r\n"] {
        assert!(choose_client(None, || Ok(blank.into()))?.is_none());
    }
    let configured = choose_client(Some(APP), || {
        panic!("must not prompt for a configured build")
    })?;
    assert_eq!(configured, manual);
    Ok(())
}

#[test]
fn invalid_client_is_rejected_without_disclosing_input_or_falling_back() {
    for invalid in [
        "not-a-client-id",
        "01234567-89ab-4cde-8fab-0123456789ag",
        "00000000-0000-0000-0000-000000000000",
        "01234567-89ab-4cde-8fab-0123456789ab&extra",
    ] {
        let err = choose_client(None, || Ok(invalid.to_owned())).unwrap_err();
        assert!(!err.to_string().contains(invalid));
        assert!(choose_client(Some(invalid), || panic!("unexpected fallback")).is_err());
    }
}

#[test]
fn diagnose_requests_only_read_scope() -> Result<()> {
    let _ = poll(
        READ_SCOPE,
        5,
        10,
        |_| true,
        || {
            Ok((
                200,
                json!({
                    "token_type":"Bearer","scope":"Calendars.Read","access_token":"fixture"
                }),
            ))
        },
    )?;
    assert_eq!(READ_SCOPE, "https://graph.microsoft.com/Calendars.Read");
    Ok(())
}

#[test]
fn no_implicit_calendar_consent() -> Result<()> {
    assert!(primary_calendar(|_| Ok((200, json!({"id":"cal"})))).is_err());
    let (id, owner) = primary_calendar(|r| {
        assert_eq!(r.method, "GET");
        assert_eq!(r.url.as_str(), IDENTITY);
        Ok((
            200,
            json!({"id":"cal","owner":{"address":"local@example.invalid"}}),
        ))
    })?;
    assert_eq!(
        (id.as_str(), owner.as_str()),
        ("cal", "local@example.invalid")
    );
    Ok(())
}

#[test]
fn device_poll_honors_slow_down_expiry_and_calendar_permission() -> Result<()> {
    let mut waits = Vec::new();
    let mut replies = [
        (400, json!({"error":"authorization_pending"})),
        (400, json!({"error":"slow_down"})),
        (
            200,
            json!({"token_type":"Bearer","scope":"Calendars.ReadWrite","access_token":"fixture"}),
        ),
    ]
    .into_iter();
    let _ = poll(
        SCOPE,
        1,
        120,
        |seconds| {
            waits.push(seconds);
            true
        },
        || Ok(replies.next().unwrap()),
    )?;
    assert_eq!(waits, [5, 5, 10]);
    for bad in [
        (400, json!({"error":"authorization_declined"})),
        (
            200,
            json!({"token_type":"Bearer","scope":"Calendars.Read","access_token":"fixture"}),
        ),
    ] {
        assert!(poll(SCOPE, 5, 10, |_| true, || Ok(bad.clone())).is_err());
    }
    assert!(poll(SCOPE, 10, 5, |_| panic!(), || panic!()).is_err());
    Ok(())
}

#[test]
fn local_http_checks_conditional_writes_204_and_refused_redirects() -> Result<()> {
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let addr = listener.local_addr()?;
    let server = std::thread::spawn(move || -> Result<()> {
        for (verb, status, body) in [
            ("PATCH", "412 Precondition Failed", "{}"),
            ("DELETE", "204 No Content", ""),
            ("GET", "302 Found", ""),
        ] {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut input = BufReader::new(&stream);
            let mut line = String::new();
            input.read_line(&mut line)?;
            assert!(line.starts_with(&format!("{verb} /v1.0/me/events/one ")));
            let mut size = 0;
            let mut condition = false;
            let mut prefer = false;
            loop {
                line.clear();
                ensure!(input.read_line(&mut line)? > 0, "EOF");
                if line == "\r\n" {
                    break;
                }
                let (key, value) = line.split_once(':').context("bad header")?;
                match key.to_ascii_lowercase().as_str() {
                    "content-length" => size = value.trim().parse()?,
                    "if-match" => condition = value.trim() == "W/\"v1\"",
                    "prefer" => prefer = value.trim() == PREFER,
                    _ => {}
                }
            }
            assert!(prefer);
            assert_eq!(condition, verb != "GET");
            let mut bytes = vec![0; size];
            input.read_exact(&mut bytes)?;
            if verb == "PATCH" {
                assert_eq!(
                    serde_json::from_slice::<Value>(&bytes)?,
                    json!({"subject":"新"})
                );
            } else {
                assert!(bytes.is_empty())
            }
            write!(stream,"HTTP/1.1 {status}\r\nConnection: close\r\nLocation: /not-allowed\r\nContent-Length: {}\r\n\r\n{body}",body.len())?;
        }
        Ok(())
    });
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(5)))
            .build(),
    );
    for (method, status) in [("PATCH", 412), ("DELETE", 204), ("GET", 302)] {
        let mut wire = graph_request(
            "fixture",
            Request {
                method,
                url: event_url("one")?,
                prefer: PREFER,
                if_match: (method != "GET").then(|| "W/\"v1\"".to_owned()),
                body: if method == "PATCH" {
                    json!({"subject":"新"})
                } else {
                    Value::Null
                },
            },
        )?;
        assert!(wire.headers()["authorization"].is_sensitive());
        *wire.uri_mut() = format!("http://{addr}/v1.0/me/events/one").parse()?;
        let reply = response(agent.run(wire), 4096);
        if status == 302 {
            assert!(reply.is_err())
        } else {
            assert_eq!(reply?.0, status)
        }
    }
    server.join().unwrap()?;
    Ok(())
}

#[test]
fn an_empty_gone_response_expires_only_a_calendar_continuation() -> Result<()> {
    fn gone(
        _: ureq::http::Request<ureq::SendBody>,
        _: ureq::middleware::MiddlewareNext,
    ) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        Ok(ureq::http::Response::builder()
            .status(410)
            .header("Location", "https://example.invalid/")
            .body(ureq::Body::builder().data(Vec::new()))
            .unwrap())
    }
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .middleware(gone)
            .build(),
    );
    let mut peer = Graph {
        account: "fixture".into(),
        start: "2026-01-01".parse()?,
        end: "2027-01-01".parse()?,
        transport: |r| microsoft(&agent, "fixture", r),
    };
    assert!(peer.changes(&format!("{DELTA}?$deltatoken=old"))?.is_none());
    assert!(peer.changes("").is_err());
    assert!(peer.fetch("event", true).is_err());
    Ok(())
}

#[test]
fn graph_http_client_rejects_other_hosts_and_redirects_before_sending() -> Result<()> {
    let agent = agent();
    assert_eq!(agent.config().max_redirects(), 0);
    assert!(agent.config().https_only());
    for url in [
        "https://example.invalid/v1.0/me/events",
        "http://graph.microsoft.com/v1.0/me/events",
        "https://graph.microsoft.com/v1.0/users",
    ] {
        let result = microsoft(
            &agent,
            "fixture",
            Request {
                method: "GET",
                url: Url::parse(url)?,
                if_match: None,
                prefer: PREFER,
                body: Value::Null,
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "invalid Graph target");
    }
    Ok(())
}

#[test]
fn calendar_defaults_to_the_mail_registration_and_honors_overrides() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("outlook-client-id");
    let build = "01234567-89ab-4cde-8fab-0123456789ab";
    let calendar = |configured| sync_client(&path, Calendar::ID, configured, None);
    assert_eq!(calendar(None)?.as_deref(), Some(THUNDERBIRD_MICROSOFT));
    assert!(!path.exists());
    assert_eq!(calendar(Some(build))?.as_deref(), Some(build));
    assert!(calendar(Some("invalid")).is_err());
    set_client(&path, THUNDERBIRD_MICROSOFT)?;
    assert_eq!(
        calendar(Some(build))?.as_deref(),
        Some(THUNDERBIRD_MICROSOFT)
    );
    set_client(&path, build)?;
    assert_eq!(calendar(None)?.as_deref(), Some(build));
    set_client(&path, "clear")?;
    assert_eq!(calendar(None)?.as_deref(), Some(THUNDERBIRD_MICROSOFT));
    assert_eq!(sync_client(&path, "todo", None, None)?, None);
    assert_eq!(
        sync_client(&path, "todo", None, Some(build))?.as_deref(),
        Some(build)
    );
    std::fs::write(&path, "invalid")?;
    assert!(calendar(None).is_err());
    Ok(())
}

#[test]
fn device_sign_in_names_the_public_registration_only_when_used() {
    let code = "TEST-ONLY";
    let public = sign_in_message(&THUNDERBIRD_MICROSOFT.to_ascii_uppercase(), code);
    assert!(public.contains("Mozilla Thunderbird"));
    assert!(public.ends_with("https://microsoft.com/devicelogin\nTEST-ONLY"));
    let custom = sign_in_message("01234567-89ab-4cde-8fab-0123456789ab", code);
    assert!(!custom.contains("Thunderbird"));
    assert!(custom.ends_with("https://microsoft.com/devicelogin\nTEST-ONLY"));
}

use super::*;

pub(super) fn authorize_url(client_id: &str, state: &str) -> Result<Url> {
    if !Client::valid_id(client_id) || state.is_empty() {
        return Err(Failure::Configuration);
    }
    let mut url = Url::parse(routes::AUTHORIZE).map_err(|_| Failure::Configuration)?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", client_id),
        ("response_type", "code"),
        ("scope", SCOPE),
        ("redirect_uri", REDIRECT),
        ("state", state),
    ]);
    Ok(url)
}

// None is an unrelated or invalid request. Only a state-bound error may
// terminate the user's pending login. Never echo a provider message or a code.
pub(super) fn callback(line: &str, expected: &str) -> Option<Result<Zeroizing<String>>> {
    let mut words = line.trim_end_matches("\r\n").split(' ');
    let (Some("GET"), Some(target), Some("HTTP/1.0" | "HTTP/1.1"), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return None;
    };
    if target.contains('#') || !target.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let query = target.strip_prefix("/quark/callback?")?;
    let mut seen = HashSet::new();
    let (mut state, mut code, mut error) = (None, None, None);
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if !seen.insert(key.to_string()) {
            return None;
        }
        match key.as_ref() {
            "state" => state = Some(value),
            "code" => code = Some(Zeroizing::new(value.into_owned())),
            "error" => error = Some(value),
            _ => (),
        }
    }
    if expected.is_empty() || state.as_deref() != Some(expected) {
        return None;
    }
    match (code, error.as_deref()) {
        (None, Some("access_denied")) => Some(Err(Failure::Denied)),
        (None, Some(e)) if !e.is_empty() => Some(Err(Failure::Invalid)),
        (Some(code), None)
            if !seen.contains("error_description")
                && !seen.contains("error_uri")
                && !code.is_empty()
                && code.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            Some(Ok(code))
        }
        _ => None,
    }
}

// Consume the entire header block before replying. Closing a socket with
// unread headers can reset the connection even after writing a valid reply.
fn request_line(
    mut socket: &std::net::TcpStream,
    stop: &AtomicBool,
    end: Instant,
) -> Option<Zeroizing<String>> {
    let until = end.min(Instant::now() + Duration::from_secs(2));
    let host = socket.local_addr().ok()?.to_string();
    let mut bytes = Zeroizing::new([0u8; 16 * 1024]);
    let mut len = 0;
    loop {
        check(stop, until).ok()?;
        socket
            .set_read_timeout(Some(until.saturating_duration_since(Instant::now())))
            .ok()?;
        let n = socket.read(&mut bytes[len..]).ok()?;
        if n == 0 {
            return None;
        }
        let start = len.saturating_sub(3);
        len += n;
        if bytes[start..len].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let request = std::str::from_utf8(&bytes[..len])
        .ok()?
        .split_once("\r\n\r\n")?
        .0;
    let mut lines = request.split("\r\n");
    let line = lines.next()?;
    let mut hosts = lines
        .filter_map(|h| h.split_once(':'))
        .filter(|(k, _)| k.eq_ignore_ascii_case("host"));
    if hosts.next()?.1.trim() != host || hosts.next().is_some() {
        return None;
    }
    Some(Zeroizing::new(line.to_owned()))
}

pub(super) fn wait_for_code(
    listener: TcpListener,
    state: &str,
    stop: &AtomicBool,
    end: Instant,
) -> Result<Zeroizing<String>> {
    listener.set_nonblocking(true).map_err(|_| Failure::Local)?;
    loop {
        check(stop, end)?;
        match listener.accept() {
            Ok((mut socket, _)) => {
                let Some(line) = request_line(&socket, stop, end) else {
                    continue;
                };
                socket
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .map_err(|_| Failure::Local)?;
                let response = callback(&line, state);
                let status = if response.is_some() {
                    "200 OK"
                } else {
                    "400 Bad Request"
                };
                let _ = write!(socket, "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\nReturn to robotou to check sign-in.");
                if let Some(outcome) = response {
                    check(stop, end)?;
                    return outcome;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(60))
            }
            Err(_) => return Err(Failure::Local),
        }
    }
}

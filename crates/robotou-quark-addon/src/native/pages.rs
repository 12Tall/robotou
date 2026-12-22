use super::*;

pub(super) fn list(
    client: &Client,
    parent: &str,
    stop: &AtomicBool,
    end: Instant,
) -> Result<Vec<Value>> {
    let mut entries = Vec::new();
    let mut seen_fids = HashSet::new();
    let mut cursors = HashSet::new();
    let mut query = json!({"parent_fid":parent,"sort":"updated_at:desc","size":100});
    let mut remaining = MAX_RESPONSE as usize;
    // Empty pages consume the page budget too.
    for _ in 0..1000 {
        check(stop, end)?;
        let mut page = client.post(routes::LIST, query.clone())?;
        check(stop, end)?;
        remaining = remaining
            .checked_sub(page.to_string().len())
            .ok_or(Failure::Limit)?;
        match page["file_list"].take() {
            Value::Null => (),
            Value::Array(rows) => {
                for row in rows {
                    let fid = field(&row, "fid")?;
                    if seen_fids.insert(fid.to_owned()) {
                        if entries.len() >= 20_000 {
                            return Err(Failure::Limit);
                        }
                        entries.push(row);
                    }
                }
            }
            _ => return Err(Failure::Invalid),
        }
        if page["last_page"].as_bool().ok_or(Failure::Invalid)? {
            return Ok(entries);
        }
        let cursor = page["next_query_cursor"].take();
        let token = field(&cursor, "token")?;
        let version = &cursor["version"];
        if !(version.is_number() || version.as_str().is_some_and(|v| !v.is_empty()))
            || !cursors.insert((version.clone(), token.to_owned()))
        {
            return Err(Failure::Invalid);
        }
        query["query_cursor"] = cursor;
        let gap = page["metadata"]["tq_gap"].as_u64().unwrap_or_default();
        wait_gap(Duration::from_millis(gap), stop, end)?;
    }
    Err(Failure::Limit)
}

pub(super) fn wait_gap(gap: Duration, stop: &AtomicBool, end: Instant) -> Result<()> {
    let now = Instant::now();
    if gap >= end.saturating_duration_since(now) {
        return Err(Failure::Cancelled);
    }
    let ready = now + gap;
    loop {
        check(stop, end)?;
        let remaining = ready.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

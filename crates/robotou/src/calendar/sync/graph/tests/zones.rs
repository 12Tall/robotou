use super::*;

fn series(zone: &str) -> Value {
    // The master is returned in UTC, but repeats on Friday in China and Japan.
    let mut item = event("series", 1, "Friday");
    item["type"] = json!("seriesMaster");
    item["recurrence"] = json!({"pattern":{"type":"weekly","daysOfWeek":["friday"],"interval":1},
        "range":{"type":"noEnd","startDate":"2027-06-11","recurrenceTimeZone":zone}});
    item
}

#[test]
fn graph_utc_master_uses_original_civil_weekday_without_rewriting_time() -> Result<()> {
    for (zone, expected) in [
        ("China Standard Time", "07:00 +08:00"),
        ("Asia/Shanghai", "07:00 +08:00"),
        ("Tokyo Standard Time", "08:00 +09:00"),
        ("Asia/Tokyo", "08:00 +09:00"),
        ("UTC+05:30", "04:30 +05:30"),
    ] {
        let data = series(zone);
        let spec = decode(&data)?.spec;
        assert!(
            spec.starts_with(&format!("2027-06-11 {expected}")),
            "{spec}"
        );
        assert_eq!(
            event::patch(&data, &spec.replace("Friday", "Renamed"))?,
            json!({"subject":"Renamed"})
        );
        let parsed = Event::parse(&spec)?;
        assert_eq!(
            parsed.start.to_utc().to_rfc3339(),
            "2027-06-10T23:00:00+00:00"
        );
        assert!(parsed.occurs("2027-06-18".parse()?).is_some());
    }
    Ok(())
}

#[test]
fn single_event_converts_each_boundary_and_all_day_stays_civil() -> Result<()> {
    let mut data = event("a", 1, "Local");
    data["start"] =
        json!({"dateTime":"2027-06-11T07:00:00.0000000","timeZone":"China Standard Time"});
    data["end"] = json!({"dateTime":"2027-06-11T10:00:00","timeZone":"Asia/Tokyo"});
    let spec = decode(&data)?.spec;
    let saved = Event::parse(&spec)?;
    assert_eq!(saved.duration, TimeDelta::hours(2));
    assert_eq!(encode(&spec)?["start"]["dateTime"], "2027-06-10T23:00:00");
    data["isAllDay"] = json!(true);
    data["start"] = json!({"dateTime":"2027-06-11T00:00:00","timeZone":"China Standard Time"});
    data["end"] = json!({"dateTime":"2027-06-12T00:00:00","timeZone":"China Standard Time"});
    assert!(decode(&data)?.spec.starts_with("2027-06-11 | Local"));
    Ok(())
}

#[test]
fn empty_recurrence_zone_uses_original_event_zone_and_checks_the_local_date() -> Result<()> {
    let mut data = series("");
    data["originalStartTimeZone"] = json!("China Standard Time");
    let spec = decode(&data)?.spec;
    assert!(spec.starts_with("2027-06-11 07:00 +08:00"));
    data["recurrence"]["range"]
        .as_object_mut()
        .unwrap()
        .remove("recurrenceTimeZone");
    assert_eq!(decode(&data)?.spec, spec);
    data["recurrence"]["range"]["startDate"] = json!("2027-06-10");
    assert!(decode(&data).is_err());
    Ok(())
}

#[test]
fn month_and_year_boundaries_do_not_shift_to_previous_utc_date() -> Result<()> {
    for rule in ["monthly", "yearly"] {
        let spec = format!("2027-01-01 00:15 +08:00 | New year | {rule} | ");
        let mut payload = encode(&spec)?;
        assert_eq!(payload["recurrence"]["range"]["startDate"], "2027-01-01");
        assert_eq!(payload["recurrence"]["pattern"]["dayOfMonth"], 1);
        assert_eq!(payload["start"]["timeZone"], "China Standard Time");
        payload["type"] = json!("seriesMaster");
        assert_eq!(event::decode_fields(&payload)?, spec);
        payload["start"] = json!({"dateTime":"2026-12-31T16:15:00","timeZone":"UTC"});
        payload["end"] = json!({"dateTime":"2026-12-31T17:15:00","timeZone":"UTC"});
        assert_eq!(event::decode_fields(&payload)?, spec);
    }
    Ok(())
}

#[test]
fn british_summer_time_shifts_the_master_to_the_next_civil_date() -> Result<()> {
    let spec = decode(&series("GMT Standard Time"))?.spec;
    assert!(spec.starts_with("2027-06-11 00:00 Europe/London"));
    let winter = Event::parse(&spec)?.occurs("2027-12-03".parse()?).unwrap();
    assert_eq!(winter.to_utc().to_rfc3339(), "2027-12-03T00:00:00+00:00");
    Ok(())
}

#[test]
fn mismatched_weekday_or_unrecognized_series_never_take_the_machine_offset() {
    for zone in [
        "Pacific Standard Time",
        "America/New_York",
        "UTC+24:00",
        "UTC+08:60",
        "Other/Zone",
    ] {
        let data = series(zone);
        assert!(decode(&data).is_err(), "{zone}");
        assert!(event::patch(&data, "2027-06-11 | Replacement").is_err());
    }
}

#[test]
fn unchanged_legacy_skip_is_recovered_once_even_when_delta_is_empty() -> Result<()> {
    for reason in [None, Some("timezone")] {
        let db = local()?;
        db.execute(
            "UPDATE sync_scope SET cursor=?",
            [format!("{DELTA}?$deltatoken=0")],
        )?;
        db.execute(
            "INSERT INTO sync_unsupported(remote_id,reason) VALUES('series',?)",
            [reason],
        )?;
        let mut calls = 0;
        let mut lookups = 0;
        let mut peer = graph(|req| {
            assert_eq!(req.method, "GET");
            calls += 1;
            if req.url.path().ends_with("/delta") {
                return Ok((200, delta(calls, vec![])));
            }
            assert!(req.url.path().ends_with("/events/series"));
            lookups += 1;
            Ok((200, series("China Standard Time")))
        });
        run(&db, &mut peer)?;
        run(&db, &mut peer)?;
        // Legacy cursor, one fresh window, one skipped-event lookup, then a delta.
        assert_eq!(calls, 4);
        assert_eq!(lookups, 1);
        assert!(stored_reasons(&db)?.is_empty());
        let rows = events(&db)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.repeat.to_string(), "weekly");
        assert_eq!(rows[0].1.start.offset().local_minus_utc(), 28800);
    }
    Ok(())
}

#[test]
fn delta_wins_over_legacy_retry_and_wrong_calendar_never_fetches() -> Result<()> {
    let db = local()?;
    db.execute(
        "INSERT INTO sync_unsupported(remote_id, reason) VALUES ('series', 'timezone')",
        [],
    )?;
    let mut other = graph(|_| panic!("unbound calendar must not make requests"));
    other.account = "other".into();
    assert!(run(&db, &mut other).is_err());
    let mut peer = graph(|r| {
        assert!(r.url.path().ends_with("/delta"));
        Ok((200, delta(2, vec![series("Asia/Tokyo")])))
    });
    run(&db, &mut peer)?;
    assert!(stored_reasons(&db)?.is_empty());
    let rows = events(&db)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.start.offset().local_minus_utc(), 32400);
    Ok(())
}

#[test]
fn missing_retry_does_not_delete_or_push_and_exceptions_stay_blocked() -> Result<()> {
    let db = local()?;
    let mut peer = graph(|_| Ok((200, delta(1, vec![event("a", 1, "Original")]))));
    run(&db, &mut peer)?;
    db.execute_batch("INSERT INTO sync_unsupported(remote_id,reason) VALUES('a','timezone'),('b','exception'),('c','cancelled');")?;
    let mut peer = graph(|r| {
        assert_eq!(r.method, "GET");
        if r.url.path().ends_with("/delta") {
            return Ok((200, delta(2, vec![])));
        }
        assert!(r.url.path().ends_with("/events/a"));
        Ok((404, json!({"error":{"code":"ErrorItemNotFound"}})))
    });
    run(&db, &mut peer)?;
    assert_eq!(events(&db)?.len(), 1);
    assert_eq!(stored_reasons(&db)?.get("not_found"), Some(&1));
    Ok(())
}

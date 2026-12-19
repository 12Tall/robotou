use super::*;

fn master(pattern: Value, limit: Value) -> Value {
    // Monday before the US spring change. Graph sends UTC boundaries.
    let mut item = event("timed", 1, "Standup");
    item["type"] = json!("seriesMaster");
    item["start"] = json!({"dateTime":"2027-03-08T14:00:00","timeZone":"UTC"});
    item["end"] = json!({"dateTime":"2027-03-08T15:00:00","timeZone":"UTC"});
    item["recurrence"] = json!({"pattern":pattern,"range":limit});
    let range = &mut item["recurrence"]["range"];
    range["startDate"] = json!("2027-03-08");
    range["recurrenceTimeZone"] = json!("Eastern Standard Time");
    item
}

fn weekly() -> Value {
    json!({"type":"weekly","interval":1,"daysOfWeek":["monday"]})
}

fn instant(event: &Event, day: &str) -> Option<String> {
    event
        .occurs(day.parse().unwrap())
        .map(|t| t.to_utc().to_rfc3339())
}

#[test]
fn named_series_tracks_both_dst_changes_after_save_and_alarms_fire_once() -> Result<()> {
    let item = master(weekly(), json!({"type":"noEnd"}));
    let spec = decode(&item)?.spec;
    assert!(spec.contains("America/New_York"), "{spec}");
    let db = local()?;
    Calendar::default().save(&db, None, &spec)?;
    let saved = &events(&db)?[0].1;
    for (day, hour) in [
        ("2027-03-08", 14),
        ("2027-03-15", 13),
        ("2027-11-01", 13),
        ("2027-11-08", 14),
    ] {
        let utc = format!("{day}T{hour}:00:00+00:00");
        assert_eq!(instant(saved, day), Some(utc.clone()));
        let alarm = utc.parse::<DateTime<Utc>>()? - TimeDelta::minutes(15);
        assert_eq!(due(&db, alarm - TimeDelta::minutes(1))?, 0);
        assert_eq!(due(&db, alarm)?, 1);
        assert_eq!(due(&db, alarm)?, 0);
    }
    assert_eq!(
        event::patch(&item, &spec.replace("Standup", "New"))?,
        json!({"subject":"New"})
    );
    let wire = encode(&spec)?;
    assert_eq!(wire["start"]["dateTime"], "2027-03-08T09:00:00");
    assert_eq!(wire["start"]["timeZone"], "Eastern Standard Time");
    Ok(())
}

#[test]
fn multiple_weekdays_use_calendar_week_origin_and_stop_after_exact_count() -> Result<()> {
    for (origin, sunday) in [("sunday", "2027-03-21"), ("monday", "2027-03-14")] {
        let item = master(
            json!({"type":"weekly","interval":2,"daysOfWeek":["sunday","monday"],
            "firstDayOfWeek":origin}),
            json!({"type":"numbered","numberOfOccurrences":3}),
        );
        let spec = decode(&item)?.spec;
        let saved = Event::parse(&spec)?;
        let dates: Vec<_> = saved
            .start
            .date_naive()
            .iter_days()
            .take(60)
            .filter(|d| saved.occurs(*d).is_some())
            .map(|d| d.to_string())
            .collect();
        assert_eq!(dates, ["2027-03-08", sunday, "2027-03-22"]);
        let mut payload = encode(&spec)?;
        assert_eq!(payload["recurrence"]["range"]["numberOfOccurrences"], 3);
        assert_eq!(payload["recurrence"]["pattern"]["firstDayOfWeek"], origin);
        payload["type"] = json!("seriesMaster");
        assert_eq!(event::decode_fields(&payload)?, spec);
        assert_eq!(event::patch(&item, &spec)?, json!({}));
    }
    Ok(())
}

#[test]
fn inclusive_end_date_and_monthly_weekday_ordinals_survive_round_trip() -> Result<()> {
    for (pattern, dates, after) in [
        (
            json!({"type":"daily","interval":2}),
            ["2027-03-10", "2027-03-12"],
            "2027-03-14",
        ),
        (
            json!({"type":"absoluteMonthly","interval":2,"dayOfMonth":8}),
            ["2027-05-08", "2027-07-08"],
            "2027-09-08",
        ),
        (
            json!({"type":"relativeMonthly","interval":1,"daysOfWeek":["monday"],"index":"second"}),
            ["2027-04-12", "2027-05-10"],
            "2027-06-14",
        ),
        (
            json!({"type":"relativeYearly","interval":1,"daysOfWeek":["monday"],"index":"second","month":3}),
            ["2028-03-13", "2029-03-12"],
            "2030-03-11",
        ),
    ] {
        let item = master(
            pattern.clone(),
            json!({"type":"endDate","endDate":dates[1]}),
        );
        let spec = decode(&item)?.spec;
        let saved = Event::parse(&spec)?;
        assert!(instant(&saved, "2027-03-09").is_none());
        for day in dates {
            assert!(instant(&saved, day).is_some(), "{day}");
        }
        assert!(instant(&saved, after).is_none());
        let data = encode(&spec)?;
        assert_eq!(data["recurrence"]["range"]["endDate"], dates[1]);
        assert_eq!(data["recurrence"]["pattern"], pattern);
    }
    Ok(())
}

#[test]
fn finite_all_day_series_does_not_become_unbounded() -> Result<()> {
    let mut item = master(
        json!({"type":"daily","interval":3}),
        json!({"type":"numbered","numberOfOccurrences":2}),
    );
    item["isAllDay"] = json!(true);
    item["start"] = json!({"dateTime":"2027-03-08T00:00:00","timeZone":"UTC"});
    item["end"] = json!({"dateTime":"2027-03-09T00:00:00","timeZone":"UTC"});
    let spec = decode(&item)?.spec;
    let saved = Event::parse(&spec)?;
    assert!(instant(&saved, "2027-03-11").is_some());
    assert!(instant(&saved, "2027-03-14").is_none());
    assert_eq!(
        encode(&spec)?["recurrence"]["range"]["numberOfOccurrences"],
        2
    );
    Ok(())
}

#[test]
fn a_transition_inside_a_series_preserves_wall_end_and_actual_elapsed_time() -> Result<()> {
    for (date, start, end, hours) in [
        ("2027-03-14", "01:30", "03:30", 1),
        ("2027-11-07", "00:30", "02:30", 3),
    ] {
        let spec = format!("{date} {start} America/New_York | Night | weekly#2 | 0 | {end}");
        let mut data = encode(&spec)?;
        data["type"] = json!("seriesMaster");
        assert_eq!(event::decode_fields(&data)?, spec);
        let saved = Event::parse(&spec)?;
        let next = saved
            .occurs(saved.start.date_naive() + Days::new(7))
            .unwrap();
        assert_eq!(
            saved.finish(saved.start).unwrap() - saved.start,
            TimeDelta::hours(hours)
        );
        assert_eq!(saved.finish(next).unwrap() - next, TimeDelta::hours(2));
    }
    let db = local()?;
    Calendar::default().save(
        &db,
        None,
        "2027-03-15 00:15 America/New_York | Early | weekly | 1439",
    )?;
    // The lead begins on March 13 at 23:16 in New York, two civil dates before.
    assert_eq!(due(&db, "2027-03-14T04:16:00Z".parse()?)?, 1);
    Ok(())
}

#[test]
fn southern_winter_and_last_weekday_do_not_use_the_first_offset_or_week_number() -> Result<()> {
    let spec = "2027-01-29 09:00 Australia/Sydney | Month end | monthly:last#7 | 5";
    let mut wire = encode(spec)?;
    assert_eq!(wire["start"]["timeZone"], "AUS Eastern Standard Time");
    wire["type"] = json!("seriesMaster");
    assert_eq!(event::decode_fields(&wire)?, spec);
    let saved = Event::parse(spec)?;
    assert_eq!(
        instant(&saved, "2027-01-29").unwrap(),
        "2027-01-28T22:00:00+00:00"
    );
    assert!(instant(&saved, "2027-02-26").is_some());
    assert!(instant(&saved, "2027-07-23").is_none());
    assert_eq!(
        instant(&saved, "2027-07-30").unwrap(),
        "2027-07-29T23:00:00+00:00"
    );
    assert!(instant(&saved, "2027-08-27").is_none());
    Ok(())
}

#[test]
fn invalid_limits_and_patterns_never_fall_back_to_simple_repeats() -> Result<()> {
    for limit in [
        json!({"type":"numbered","numberOfOccurrences":0}),
        json!({"type":"numbered","numberOfOccurrences":-1}),
        json!({"type":"numbered"}),
        json!({"type":"endDate","endDate":"2027-03-07"}),
        json!({"type":"other"}),
    ] {
        assert!(decode(&master(weekly(), limit)).is_err());
    }
    for pattern in [
        json!({"type":"weekly","daysOfWeek":["tuesday"],"interval":1}),
        json!({"type":"weekly","daysOfWeek":["monday","monday"],"interval":1}),
        json!({"type":"weekly","daysOfWeek":["monday","wednesday"],"firstDayOfWeek":"unknown","interval":2}),
        json!({"type":"weekly","daysOfWeek":[],"interval":1}),
        json!({"type":"relativeMonthly","daysOfWeek":["monday","wednesday"],"index":"second","interval":1}),
        json!({"type":"relativeMonthly","daysOfWeek":["monday"],"index":"last","interval":1}),
        json!({"type":"daily","interval":0}),
    ] {
        let item = master(pattern, json!({"type":"noEnd"}));
        assert!(decode(&item).is_err());
        assert!(event::patch(&item, "2027-03-08 | Changed | daily").is_err());
    }
    for spec in [
        "2028-02-29 | Leap | yearly#4",
        "2027-01-31 | Short | monthly#2",
        "2027-03-08 00:15 +08:17 | Cutoff | daily~2027-03-09",
        "2027-03-08 00:15 +08:17 | Mask | weekly:Mon,Wed",
    ] {
        assert!(encode(spec).is_err(), "{spec}");
    }
    Ok(())
}

#[test]
fn synced_complex_series_preserves_title_edits_and_stops_at_exceptions() -> Result<()> {
    let db = local()?;
    let item = master(
        json!({"type":"weekly","interval":2,"daysOfWeek":["monday","friday"]}),
        json!({"type":"numbered","numberOfOccurrences":5}),
    );
    run(&db, &mut graph(|_| Ok((200, delta(1, vec![item.clone()])))))?;
    let rows = events(&db)?;
    assert_eq!(rows.len(), 1);
    let (key, saved) = &rows[0];
    let renamed = saved.format(true).replace("Standup", "Edited");
    Calendar::default().save(&db, Some(*key), &renamed)?;
    let mut response = item.clone();
    response["@odata.etag"] = json!("W/\"2\"");
    response["subject"] = json!("Edited");
    let mut calls = Vec::new();
    run(
        &db,
        &mut graph(|req| {
            calls.push(req.method);
            if req.url.path().ends_with("/delta") {
                return Ok((200, delta(2, vec![])));
            }
            if req.method == "GET" {
                return Ok((200, item.clone()));
            }
            assert_eq!(req.body, json!({"subject":"Edited"}));
            assert_eq!(req.if_match.as_deref(), Some("W/\"1\""));
            Ok((200, response.clone()))
        }),
    )?;
    assert_eq!(calls, ["GET", "GET", "PATCH"]);
    let rows = events(&db)?;
    Calendar::default().save(&db, Some(rows[0].0), &renamed.replace("Edited", "Offline"))?;
    for (seq, change) in [
        json!({"type":"exception","seriesMasterId":"timed","id":"ex"}),
        response,
    ]
    .into_iter()
    .enumerate()
    {
        run(
            &db,
            &mut graph(|req| {
                assert_eq!(req.method, "GET");
                assert!(req.url.path().ends_with("/delta"));
                Ok((200, delta(seq + 3, vec![change.clone()])))
            }),
        )?;
        assert_eq!(stored_reasons(&db)?.get("exception"), Some(&1));
        assert_eq!(events(&db)?[0].1.title, "Offline");
    }
    Ok(())
}

#[test]
fn ambiguous_or_nonexistent_local_graph_times_fail_closed() -> Result<()> {
    let mut item = event("once", 1, "New York");
    for time in ["2027-03-14T02:30:00", "2027-11-07T01:30:00"] {
        item["start"] = json!({"dateTime":time,"timeZone":"America/New_York"});
        assert!(decode(&item).is_err());
    }
    item["start"] = json!({"dateTime":"2027-03-14T01:30:00","timeZone":"Eastern Standard Time"});
    item["end"] = json!({"dateTime":"2027-03-14T03:30:00","timeZone":"America/New_York"});
    assert_eq!(
        Event::parse(&decode(&item)?.spec)?.duration,
        TimeDelta::hours(1)
    );
    Ok(())
}

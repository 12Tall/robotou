use super::*;

fn clause(field: MatchField, value: &str) -> Condition {
    Condition {
        field,
        value: value.into(),
    }
}

#[test]
fn combined_rules_preserve_unknown_and_bound_input() {
    use MatchField::*;
    let f = Fixture::new();
    let l = f.local("one");
    let msg = mail("Invoice", "payment");
    let check = |r: Rule| {
        edit(&l, &msg, Edit::Preview { rule: r })
            .trial
            .unwrap()
            .verdict
    };
    let mut r = rule(Category, "Bills", false);
    r.additional = vec![clause(Subject, "invoice")];
    assert_eq!(check(r.clone()), Verdict::Unknown);
    r.any = true;
    assert_eq!(check(r.clone()), Verdict::Match);
    r.additional = vec![clause(Subject, "flight")];
    assert_eq!(check(r.clone()), Verdict::Unknown);
    r.any = false;
    assert_eq!(check(r.clone()), Verdict::Miss);
    let p = view(&l, &msg);
    for bad in [
        vec![clause(NoAttachment, "hidden")],
        vec![clause(Subject, "")],
        vec![clause(LargerThan, "-2")],
        vec![clause(SmallerThan, "18446744073709551616")],
        vec![clause(From, "test"); MAX_CONDITIONS],
    ] {
        r.additional = bad;
        assert!(l
            .categories(
                "INBOX",
                msg.as_bytes(),
                Some(change(&p, Edit::Save { rule: r.clone() }))
            )
            .is_none());
    }
    assert!(!f.dir.path().join("vault.categories").exists());
}

#[test]
fn attachments_and_bytes_use_the_complete_message() {
    let f = Fixture::new();
    let l = f.local("one");
    let msg="Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nHello\r\n--x\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=test\r\n\r\nabc\r\n--x--\r\n";
    let mut r = rule(MatchField::HasAttachment, "", false);
    r.additional = vec![
        clause(MatchField::LargerThan, &(msg.len() - 1).to_string()),
        clause(MatchField::SmallerThan, &(msg.len() + 1).to_string()),
    ];
    assert_eq!(
        edit(&l, msg, Edit::Preview { rule: r.clone() })
            .trial
            .unwrap()
            .verdict,
        Verdict::Match
    );
    r.additional[0].value = msg.len().to_string();
    assert_eq!(
        edit(&l, msg, Edit::Preview { rule: r })
            .trial
            .unwrap()
            .verdict,
        Verdict::Miss
    );
}

#[test]
fn replacement_tests_in_place_and_pause_survives_reopen() {
    let f = Fixture::new();
    let l = f.local("one");
    let msg = mail("Invoice", "payment");
    let old: Rule = serde_json::from_str(
        r#"{"field":"subject","value":"invoice","effect":"star","stop":true}"#,
    )
    .unwrap();
    assert!(!old.any && !old.paused && old.additional.is_empty());
    edit(&l, &msg, Edit::Save { rule: old.clone() });
    edit(&l, &msg, Edit::Save { rule: old.clone() });
    let mut r = rule(MatchField::Body, "absent", false);
    r.any = true;
    r.additional.push(clause(MatchField::NoAttachment, ""));
    let p = edit(
        &l,
        &msg,
        Edit::TestReplacement {
            index: 0,
            rule: r.clone(),
        },
    );
    assert_eq!(p.trial.unwrap().verdict, Verdict::Match);
    assert_eq!(p.trial_index, Some(0));
    assert_eq!(p.revision, 2);
    assert_eq!(p.rules[0].rule.field, MatchField::Subject);
    let stale = edit(
        &l,
        &msg,
        Edit::TestReplacement {
            index: 1,
            rule: r.clone(),
        },
    );
    assert_eq!(stale.trial.as_ref().unwrap().verdict, Verdict::Stopped);
    edit(
        &l,
        &msg,
        Edit::Replace {
            index: 0,
            rule: r.clone(),
        },
    );
    assert!(l
        .categories(
            "INBOX",
            msg.as_bytes(),
            Some(change(&stale, Edit::Replace { index: 1, rule: r }))
        )
        .is_none());
    edit(
        &l,
        &msg,
        Edit::Pause {
            index: 0,
            paused: true,
        },
    );
    let reopened = view(&f.local("one"), &msg);
    assert_eq!(reopened.rules.len(), 2);
    assert!(reopened.rules[0].rule.any);
    assert_eq!(reopened.rules[0].verdict, Verdict::Paused);
    assert_eq!(reopened.rules[1].verdict, Verdict::Match);
}

#[test]
fn flags_are_bound_to_folder_and_epoch_and_frozen_for_batch() {
    use crate::{offline::Identity, Reply, Request, Summary};
    let f = Fixture::new();
    let l = f.local("one");
    let msg = mail("Meeting", "time");
    let id = Identity {
        folder: "INBOX".into(),
        uid: 7,
        epoch: 2,
    };
    let page = |epoch| Reply::List {
        folder: "INBOX".into(),
        uid_validity: epoch,
        total: 1,
        messages: vec![Summary {
            uid: 7,
            seen: false,
            flagged: true,
            answered: true,
            ..Default::default()
        }],
    };
    let mut r = rule(MatchField::Unread, "", false);
    r.additional = vec![
        clause(MatchField::Starred, ""),
        clause(MatchField::Answered, ""),
    ];
    edit(&l, &msg, Edit::Save { rule: r });
    let preview =
        |id: &Identity| l.categories_for(id, msg.as_bytes(), None).unwrap().rules[0].verdict;
    assert_eq!(preview(&id), Verdict::Unknown);
    l.publish(&page(2), None, true);
    assert_eq!(preview(&id), Verdict::Match);
    assert_eq!(
        preview(&Identity {
            folder: "Archive".into(),
            ..id.clone()
        }),
        Verdict::Unknown
    );
    l.categories_for(
        &id,
        msg.as_bytes(),
        Some(change(&view(&l, &msg), Edit::Select { selected: true })),
    )
    .unwrap();
    l.publish(
        &Reply::Done(Request::SetFlag {
            folder: id.folder.clone(),
            uid_validity: 2,
            uids: vec![7],
            batch: None,
            flag: "\\Seen".into(),
            on: true,
        }),
        None,
        false,
    );
    assert_eq!(preview(&id), Verdict::Miss);
    assert_eq!(l.category_report(1).unwrap().matches, [1]);
    l.publish(&page(3), None, true);
    assert_eq!(preview(&id), Verdict::Unknown);
}

#[test]
fn comparing_a_proposal_shows_downstream_effects_without_writing() {
    let f = Fixture::new();
    let l = f.local("one");
    let a = mail("Invoice", "details");
    let b = mail("Travel", "details");
    for msg in [&a, &b] {
        edit(&l, msg, Edit::Select { selected: true });
    }
    for field in [MatchField::Body, MatchField::Body] {
        edit(
            &l,
            &a,
            Edit::Save {
                rule: rule(field, "details", false),
            },
        );
    }
    let path = f.dir.path().join("vault.categories");
    let before = std::fs::read(&path).unwrap();
    let proposed = |index| {
        Some(Proposal {
            index,
            rule: rule(MatchField::Subject, "invoice", true),
        })
    };
    let report = l.preview_report(2, proposed(Some(0))).unwrap();
    assert_eq!(report.previous_matches.unwrap(), [2, 2]);
    assert_eq!(report.matches, [1, 1]);
    assert_eq!(
        report.trials[0].previous.as_deref(),
        Some([Verdict::Match, Verdict::Match].as_slice())
    );
    assert_eq!(
        report.trials[0].verdicts,
        [Verdict::Match, Verdict::Stopped]
    );
    assert_eq!(report.trials[1].verdicts, [Verdict::Miss, Verdict::Match]);
    assert_eq!(
        l.preview_report(2, proposed(None)).unwrap().matches,
        [2, 2, 1]
    );
    assert!(l.preview_report(2, proposed(Some(2))).is_none());
    assert!(l.preview_report(1, proposed(None)).is_none());
    assert_eq!(l.category_report(2).unwrap().matches, [2, 2]);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

use super::*;
use crate::{
    net::{Security, Server},
    offline::Client,
    Account, Auth,
};
use robotou_otp::{Cost, Keyring, SealKey, Unlocked};
use std::sync::Arc;
use zeroize::Zeroizing;

struct Fixture {
    dir: tempfile::TempDir,
    ring: Arc<Keyring>,
}
impl Fixture {
    fn new() -> Self {
        let ring = Keyring::new();
        ring.unlock(Unlocked {
            key: SealKey::new("test", Cost::MIN).unwrap(),
            passphrase: Zeroizing::new("test".into()),
        });
        Self {
            dir: tempfile::tempdir().unwrap(),
            ring,
        }
    }
    fn local(&self, login: &str) -> Local {
        let account = Account {
            address: "test@example.com".into(),
            login: login.into(),
            imap: Server::new("localhost", 993, Security::Tls),
            smtp: Server::new("localhost", 465, Security::Tls),
            display_name: String::new(),
            auth: Auth::Password {
                password: Zeroizing::new("example".into()),
            },
        };
        Local {
            feed: Default::default(),
            owner: Owner::from(&account),
            client: Client::new(
                &self.ring,
                self.ring.generation(),
                &self.dir.path().join("vault"),
            ),
        }
    }
}
fn mail(subject: &str, body: &str) -> String {
    format!("From: user@sample.test\r\nTo: Receiver <r@sample.test>\r\nCc: team@work.test\r\nList-ID: News <sales.test>\r\nMessage-ID: <reused@test>\r\nContent-Type: text/plain; charset=utf-8\r\nSubject: {subject}\r\n\r\n{body}")
}
fn view(l: &Local, s: &str) -> Panel {
    l.categories("INBOX", s.as_bytes(), None).unwrap()
}
fn change(p: &Panel, edit: Edit) -> Change {
    Change {
        key: p.key.clone(),
        revision: p.revision,
        edit,
    }
}
fn edit(l: &Local, s: &str, e: Edit) -> Panel {
    l.categories("INBOX", s.as_bytes(), Some(change(&view(l, s), e)))
        .unwrap()
}
fn train(l: &Local, s: &str, name: &str) -> Panel {
    edit(l, s, Edit::Label { name: name.into() })
}

#[test]
fn ranks_one_unseen_message_per_category_and_abstains_on_unknown_or_ties() {
    let f = Fixture::new();
    let l = f.local("one");
    let a = mail("发票 报销", "付款收据");
    let b = mail("项目周会", "工作进度");
    let c = mail("flight reservation", "boarding pass");
    assert!(view(&l, &a).categories.is_empty());
    assert!(!f.dir.path().join("vault.categories").exists());
    train(&l, &a, "财务");
    assert!(view(&l, &mail("新发票", "报销")).suggestion.is_none());
    train(&l, &b, "工作");
    train(&l, &c, "Trip");
    for (subject, body, want) in [
        ("电子发票", "报销明细", "财务"),
        ("下周项目周会", "进度汇报", "工作"),
        ("FLIGHT boarding", "reservation changed", "Trip"),
    ] {
        let msg = mail(subject, body);
        let result = view(&l, &msg);
        assert_eq!(result.category(), Some(want));
        assert!(!result.suggestion.unwrap().terms.is_empty());
        assert_eq!(view(&l, &msg).revision, 3);
    }
    assert!(view(&l, &mail("other", "music")).suggestion.is_none());
    let tie = f.local("tie");
    train(&tie, &mail("weekly", "1"), "Home");
    train(&tie, &mail("weekly", "2"), "Work");
    assert!(view(&tie, &mail("weekly", "3")).suggestion.is_none());
}
#[test]
fn relabel_replaces_one_example_and_persists_without_plaintext() {
    let f = Fixture::new();
    let l = f.local("one");
    let a = mail("private recipe", "potato soup");
    let b = mail("newsletter", "private new mail");
    let old = train(&l, &a, "Cooking");
    train(&l, &a, "cooking");
    train(&l, &b, "Inbox");
    let updated = train(&l, &a, "INBOX");
    assert_eq!(updated.categories.len(), 1);
    assert_eq!(updated.categories[0].count, 2);
    assert_eq!(updated.label.as_deref(), Some("Inbox"));
    assert!(l
        .categories("INBOX", a.as_bytes(), Some(change(&old, Edit::Forget)))
        .is_none());
    assert!(l
        .categories("INBOX", b.as_bytes(), Some(change(&updated, Edit::Forget)))
        .is_none());
    let reopened = f.local("one");
    assert_eq!(view(&reopened, &a).label.as_deref(), Some("Inbox"));
    assert!(view(&f.local("two"), &a).categories.is_empty());
    let saved = std::fs::read_to_string(f.dir.path().join("vault.categories")).unwrap();
    for secret in [
        "private recipe",
        "potato",
        "Inbox",
        "sample.test",
        &updated.key,
    ] {
        assert!(!saved.contains(secret))
    }
    assert!(edit(&l, &a, Edit::Forget).label.is_none());
    assert!(edit(&l, &b, Edit::ClearTraining).categories.is_empty());
    f.ring.lock();
    assert!(l.categories("INBOX", a.as_bytes(), None).is_none());
}
fn rule(field: MatchField, value: &str, stop: bool) -> Rule {
    Rule {
        additional: vec![],
        any: false,
        paused: false,
        field,
        value: value.into(),
        effect: Effect::Move,
        destination: "Research".into(),
        stop,
    }
}
#[test]
fn preview_is_read_only_and_respects_order_stop_and_manual_override() {
    let f = Fixture::new();
    let l = f.local("one");
    train(&l, &mail("invoice tax", "payment"), "Finance");
    train(&l, &mail("weekly standup", "sprint"), "Work");
    let s = mail("invoice payment", "tax notice");
    let trial = rule(MatchField::Category, "finance", true);
    let p = edit(
        &l,
        &s,
        Edit::Preview {
            rule: trial.clone(),
        },
    );
    assert_eq!(p.trial.unwrap().verdict, Verdict::Match);
    assert_eq!(view(&l, &s).revision, 2);
    assert!(view(&l, &s).rules.is_empty());
    edit(&l, &s, Edit::Save { rule: trial });
    let p = edit(
        &l,
        &s,
        Edit::Save {
            rule: rule(MatchField::From, "@sample", false),
        },
    );
    assert_eq!(p.rules[1].verdict, Verdict::Stopped);
    let p = train(&l, &s, "Work");
    assert_eq!(p.rules[0].verdict, Verdict::Miss);
    assert_eq!(p.rules[1].verdict, Verdict::Match);
    let p = edit(&l, &s, Edit::Earlier { index: 1 });
    assert_eq!(p.rules[0].verdict, Verdict::Match);
    assert_eq!(edit(&l, &s, Edit::Remove { index: 0 }).rules.len(), 1);
    assert!(l.outbox().unwrap().is_empty());
}
#[test]
fn only_bounded_visible_text_and_literal_headers_are_used() {
    let f = Fixture::new();
    let l = f.local("one");
    let s = mail("A literal * special", "Newsletter");
    for (field, value) in [
        (MatchField::From, "USER@"),
        (MatchField::To, "r@"),
        (MatchField::Cc, "team@"),
        (MatchField::Body, "news"),
        (MatchField::Subject, "*"),
        (MatchField::ListId, "sales.test"),
        (MatchField::Folder, "inbox"),
    ] {
        let p = edit(
            &l,
            &s,
            Edit::Preview {
                rule: rule(field, value, false),
            },
        );
        assert_eq!(p.trial.unwrap().verdict, Verdict::Match, "{field:?}");
    }
    let huge = mail("hello", &"news".repeat(5000));
    let attachment="Content-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=a.txt\r\n\r\nnews";
    for raw in [huge.as_str(), attachment] {
        let p = edit(
            &l,
            raw,
            Edit::Preview {
                rule: rule(MatchField::Body, "news", true),
            },
        );
        assert_eq!(p.trial.unwrap().verdict, Verdict::Unknown);
    }
    let p = edit(
        &l,
        &s,
        Edit::Preview {
            rule: rule(MatchField::Subject, ".*", false),
        },
    );
    assert_eq!(p.trial.unwrap().verdict, Verdict::Miss);
    assert!(!f.dir.path().join("vault.categories").exists());
}
#[test]
fn invalid_or_failed_edits_cannot_change_training() {
    let f = Fixture::new();
    let l = f.local("one");
    let s = mail("urgent", "secret");
    let p = train(&l, &s, "Finance");
    for name in [" ", "bad\rheader", "bad\u{202e}text", &"x".repeat(41)] {
        assert!(l
            .categories(
                "INBOX",
                s.as_bytes(),
                Some(change(&p, Edit::Label { name: name.into() }))
            )
            .is_none());
    }
    l.fail_next_write_for_test();
    assert!(l
        .categories("INBOX", s.as_bytes(), Some(change(&p, Edit::ClearTraining)))
        .is_none());
    assert_eq!(view(&l, &s).label.as_deref(), Some("Finance"));
    assert!(serde_json::from_str::<Edit>(r#"{"op":"save","rule":{"field":"from","value":"a","effect":"forward","destination":"a@b","stop":true}}"#).is_err());
}

#[test]
fn leave_one_out_agrees_with_retraining_and_never_counts_singletons() {
    let f = Fixture::new();
    let l = f.local("one");
    let mut messages = vec![];
    for (label, subject) in [
        ("Bills", "invoice payment tax private"),
        ("Bills", "invoice payment tax receipt"),
        ("Trip", "flight booking resort"),
        ("Trip", "flight booking hotel"),
        ("Other", "unique"),
        ("Other", "unrelated"),
        ("Other", "invoice payment tax mislabel"),
        ("Rare", "rare"),
    ] {
        let msg = format!("Subject: {subject}\r\n\r\n");
        train(&l, &msg, label);
        messages.push(msg);
    }
    let (profile, ()) = l.profile(false, |_| Some(())).unwrap();
    let categories = profile.categories();
    let model = bayes::Model::fit(&profile.samples, &categories).unwrap();
    let report = l.category_report(profile.revision).unwrap();
    let mut expected = Results::default();
    for (i, msg) in messages.iter().enumerate() {
        let mut copy = profile.clone();
        let sample = copy.samples.remove(i);
        if sample.label == "Rare" {
            expected.skipped += 1;
            continue;
        }
        let query = Facts::new("INBOX", msg.as_bytes()).unwrap().features();
        let guess = bayes::Model::fit(&copy.samples, &copy.categories())
            .unwrap()
            .predict(&query)
            .map(|s| s.name);
        assert_eq!(guess, model.hold_out(i).unwrap().map(|s| s.name));
        match guess {
            Some(c) if c == sample.label => expected.correct += 1,
            Some(_) => expected.wrong += 1,
            None => expected.abstained += 1,
        }
    }
    assert_eq!(report.total, expected);
    assert_eq!(report.categories["Rare"].skipped, 1);
    assert_eq!(report.categories["Other"].abstained, 2);
    assert_eq!(report.categories["Other"].wrong, 1);
    assert_eq!(report.categories["Trip"].correct, 2);
}

#[test]
fn batch_is_session_only_and_replays_current_rules_and_labels() {
    let f = Fixture::new();
    let l = f.local("one");
    let a = mail("invoice tax", "payment");
    let b = mail("flight booking", "hotel");
    let c = mail("flight booking", "resort");
    for s in [&a, &c, &c] {
        assert!(edit(&l, s, Edit::Select { selected: true }).batch.selected);
    }
    assert_eq!(view(&l, &b).batch.count, 2);
    assert!(!f.dir.path().join("vault.categories").exists());
    assert!(f.local("one").category_report(0).unwrap().trials.is_empty());
    assert!(f.local("two").category_report(0).unwrap().trials.is_empty());
    train(&l, &a, "Bills");
    assert_eq!(l.category_report(1).unwrap().total.skipped, 1);
    train(&l, &b, "Trip");
    for r in [
        rule(MatchField::Category, "Trip", true),
        rule(MatchField::Body, "payment", false),
    ] {
        edit(&l, &a, Edit::Save { rule: r });
    }
    assert!(l.category_report(3).is_none());
    let file = f.dir.path().join("vault.categories");
    let before = std::fs::read(&file).unwrap();
    let report = l.category_report(4).unwrap();
    assert_eq!(report.matches, [1, 1]);
    assert!(report.trials[0].manual);
    assert_eq!(report.trials[0].verdicts, [Verdict::Miss, Verdict::Match]);
    assert!(!report.trials[1].manual);
    assert_eq!(
        report.trials[1].verdicts,
        [Verdict::Match, Verdict::Stopped]
    );
    assert!(!serde_json::to_string(&report).unwrap().contains("resort"));
    assert_eq!(std::fs::read(file).unwrap(), before);
    train(&l, &c, "Bills");
    assert_eq!(l.category_report(5).unwrap().matches, [0, 1]);
    edit(&l, &a, Edit::ClearTraining);
    assert_eq!(
        l.category_report(6).unwrap().trials[0].verdicts[0],
        Verdict::Unknown
    );
    assert_eq!(
        edit(&l, &a, Edit::Select { selected: false }).batch.count,
        1
    );
    assert_eq!(edit(&l, &b, Edit::ClearBatch).batch.count, 0);
    f.ring.lock();
    assert!(l.category_report(6).is_none());
}

#[test]
fn batch_limit_does_not_evict_or_train() {
    let f = Fixture::new();
    let l = f.local("one");
    for n in 0..20 {
        edit(
            &l,
            &mail(&format!("bill {n}"), "private"),
            Edit::Select { selected: true },
        );
    }
    let extra = mail("extra", "body");
    let change = change(&view(&l, &extra), Edit::Select { selected: true });
    assert!(l
        .categories("INBOX", extra.as_bytes(), Some(change))
        .is_none());
    let report = l.category_report(0).unwrap();
    assert_eq!(report.trials.len(), 20);
    assert_eq!(report.trials[0].subject, "bill 0");
    assert_eq!(report.total, Results::default());
}

#[test]
fn copies_in_different_folders_share_training_but_keep_their_own_preview() {
    let f = Fixture::new();
    let l = f.local("one");
    let s = mail("Trip to Kyoto", "flight");
    train(&l, &s, "Travel");
    edit(
        &l,
        &s,
        Edit::Save {
            rule: rule(MatchField::Folder, "inbox", false),
        },
    );
    edit(&l, &s, Edit::Select { selected: true });
    let other = l.categories("Archive", s.as_bytes(), None).unwrap();
    assert!(!other.batch.selected);
    let add = change(&other, Edit::Select { selected: true });
    let selected = l.categories("Archive", s.as_bytes(), Some(add)).unwrap();
    assert_eq!(selected.batch.count, 2);
    let report = l.category_report(2).unwrap();
    assert_eq!(report.total.skipped, 1);
    assert_eq!(report.trials[0].subject, "Trip to Kyoto");
    assert_eq!(report.trials[1].folder, "Archive");
    assert!(report
        .trials
        .iter()
        .all(|t| t.manual && t.category.as_deref() == Some("Travel")));
    assert_eq!(report.trials[0].verdicts, [Verdict::Match]);
    assert_eq!(report.trials[1].verdicts, [Verdict::Miss]);
}

#[path = "tests_conditions.rs"]
mod conditions;

#[path = "tests_automatic.rs"]
mod automatic_execution;

#[test]
fn deleting_a_category_forgets_only_its_examples_and_checks_the_revision() {
    let fixture = Fixture::new();
    let local = fixture.local("one");
    let (a, b, c) = (mail("a", "alpha"), mail("b", "beta"), mail("c", "gamma"));
    let old = train(&local, &a, "Training");
    train(&local, &b, "Training");
    train(&local, &c, "Other");
    let delete = || Edit::DeleteCategory {
        name: "Training".into(),
    };
    assert!(local
        .categories("INBOX", a.as_bytes(), Some(change(&old, delete())))
        .is_none());
    let updated = edit(&local, &c, delete());
    assert_eq!(updated.categories.len(), 1);
    assert_eq!(updated.label.as_deref(), Some("Other"));
    for message in [a, b] {
        assert!(view(&local, &message).label.is_none());
    }
    assert!(local
        .categories("INBOX", c.as_bytes(), Some(change(&updated, delete())))
        .is_none());
}

#[test]
fn filing_prefers_the_first_active_matching_category_move() {
    let f = Fixture::new();
    let l = f.local("one");
    train(&l, &mail("invoice tax", "payment"), "Finance");
    train(&l, &mail("weekly standup", "sprint"), "Work");
    let s = mail("invoice payment", "tax notice");
    assert_eq!(view(&l, &s).filing_folder(), Some("Finance"));
    edit(
        &l,
        &s,
        Edit::Save {
            rule: rule(MatchField::Subject, "invoice", false),
        },
    );
    assert_eq!(view(&l, &s).filing_folder(), Some("Finance"));
    let panel = edit(
        &l,
        &s,
        Edit::Save {
            rule: rule(MatchField::Category, "Finance", false),
        },
    );
    assert_eq!(panel.filing_folder(), Some("Research"));
    let panel = edit(
        &l,
        &s,
        Edit::Pause {
            index: 1,
            paused: true,
        },
    );
    assert_eq!(panel.filing_folder(), Some("Finance"));
}

use super::*;
use crate::module::tests::Fixture;

// Totals survive a failed check, unlike the --explain output. General
// summaries must never disagree either.
fn run(files: &[(&str, &str)]) -> (Totals, Option<String>) {
    let (small, general, error) = run_both(files);
    assert_eq!(general.disagree, 0);
    assert_eq!(general.compared, small.compared);
    (small, error)
}

fn run_both(files: &[(&str, &str)]) -> (Totals, Totals, Option<String>) {
    let fixture = Fixture::new();
    for (path, source) in files {
        fixture.write(path, source);
    }
    let graph = ModuleGraph::from_file(&fixture.0.join("main.jx")).unwrap();
    let mut pass = Analysis::new(false);
    let result = crate::Vm::default().process_graph(
        graph,
        false,
        None::<&mut std::io::Sink>,
        Some(&mut pass),
    );
    (
        pass.totals,
        pass.general_totals,
        result.err().map(|e| e.to_string()),
    )
}

fn counts(t: &Totals) -> [usize; 5] {
    [t.compared, t.agree, t.weaker, t.unavailable, t.disagree]
}

const LIB: &str = "export fn store(box, value) { box.child = value }\n";

#[test]
fn a_cycle_inside_a_callee_is_reported_with_the_same_message() {
    let (t, error) = run(&[
        ("lib.jx", LIB),
        (
            "main.jx",
            "import { store } from './lib'\nconst a = {}; const b = {}\nstore(a, b)\nstore(b, a)\n",
        ),
    ]);
    assert!(error.unwrap().contains("in 'store' at"));
    assert_eq!(counts(&t), [2, 2, 0, 0, 0]);
}

#[test]
fn nested_frames_produce_the_expansion_message() {
    let (t, error) = run(&[(
        "main.jx",
        "fn inner(box, v) { box.child = v }\nfn outer(x, y) { inner(x, y) }\nconst a = {}; const b = {}\nouter(a, b)\nouter(b, a)\n",
    )]);
    let error = error.unwrap();
    assert!(
        error.contains("; in 'inner' at") && error.contains("; in 'outer' at"),
        "{error}"
    );
    // The nested inner calls are compared during each outer expansion as well.
    assert_eq!(t.disagree, 0);
    assert!(t.agree >= 2, "{:?}", counts(&t));
}

#[test]
fn a_conditional_write_is_only_less_precise() {
    let (t, error) = run(&[(
        "main.jx",
        "fn maybe(box, v, flag: bool) { if flag { box.child = v } }\nconst a = {}; const b = {}\nmaybe(a, b, true)\nmaybe(b, a, true)\n",
    )]);
    assert!(error.unwrap().contains("in 'maybe' at"));
    assert_eq!(counts(&t), [2, 0, 2, 0, 0]);
}

#[test]
fn aliased_arguments_make_the_summary_unavailable() {
    let (t, error) = run(&[
        ("lib.jx", LIB),
        (
            "main.jx",
            "import { store } from './lib'\nconst a = {}\nstore(a, a)\n",
        ),
    ]);
    assert!(error.unwrap().contains("cannot contain itself"));
    assert_eq!(counts(&t), [1, 0, 0, 1, 0]);
}

#[test]
fn defaults_bindings_and_unresolved_calls_are_summarized() {
    let (t, error) = run(&[(
        "main.jx",
        "let kept = {}\nfn keep(v) { kept = v }\nfn add(box, v = []) { box.items = v }\nfn opaque(box) { box.text.trim(); box.n = 1 }\nconst a = {}\nkeep(a)\nadd(a)\nopaque(a)\nprint(kept == a)\n",
    )]);
    assert_eq!(error, None);
    assert_eq!(t.disagree, 0);
    assert_eq!(t.unavailable, 0, "{:?}", counts(&t));
    assert_eq!(t.compared, 3);
}

#[test]
fn general_summaries_cover_loops_and_stay_comparable_around_large_callees() {
    // `big` has a loop, so it is never expanded; `small` calls it. Both
    // summary kinds treat that call as the expansion does today.
    let (small, general, error) = run_both(&[(
        "main.jx",
        "fn big(box) {\n  let i = 0\n  while i < 3 { i += 1 }\n  box.n = 1\n}\nfn small(a, b) {\n  big(a)\n  a.child = b\n}\nconst c = {}; const d = {}\nc.x = d\nconst p = {}; const q = {}\nsmall(p, q)\n",
    )]);
    assert_eq!(error, None);
    assert_eq!(counts(&small), [1, 1, 0, 0, 0]);
    assert_eq!(counts(&general), [1, 1, 0, 0, 0]);
    // A general summary only forgets and restores, so it never reports a
    // cycle itself: the expansion's cycle counts as less precise.
    let (_, general, error) = run_both(&[
        ("lib.jx", LIB),
        (
            "main.jx",
            "import { store } from './lib'\nconst a = {}; const b = {}\nstore(a, b)\nstore(b, a)\n",
        ),
    ]);
    assert!(error.is_some());
    assert_eq!(counts(&general), [2, 1, 1, 0, 0]);
}

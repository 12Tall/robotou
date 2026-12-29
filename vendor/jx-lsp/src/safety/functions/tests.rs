use super::*;
use crate::module::ModuleGraph;

fn parse(source: &str) -> crate::module::ModuleResult<Module> {
    let program = crate::syntax::parse(source).unwrap();
    Ok(
        ModuleGraph::from_program(program, "test", Path::new(""), None, |_| None)?
            .modules
            .pop()
            .unwrap(),
    )
}

// Inspect the checked AST, not elapsed time or identical output, to ensure
// that only proved operations have actually disappeared before codegen.
fn initializer(source: &str) -> Expr {
    let p = parse(source).unwrap();
    let S::Function(_, _, _, body) = &p.body.last().unwrap().kind else {
        panic!()
    };
    body.iter()
        .rev()
        .find_map(|s| match &s.kind {
            S::Define(p, _, e) if p.name.starts_with("#loan:") => Some(e.clone()),
            _ => None,
        })
        .unwrap()
}
#[test]
fn static_bounds_remove_only_literal_in_range_admission() {
    let init = |ty: &str, index: &str| {
        initializer(&format!(
            "fn at(a,i)=>&a[i]\nfn f(a:{ty},i:i32):i32{{const p=at(a,{index});return raw p[0];}}"
        ))
    };
    assert!(matches!(
        init("[i32;2]", "1").kind,
        E::Literal(Value::Int(1))
    ));
    for (ty, i) in [
        ("[i32;2]", "2"),
        ("[i32;2]", "-1"),
        ("[i32;2]", "i"),
        ("i32[]", "0"),
    ] {
        assert!(matches!(init(ty,i).kind,E::Call(n,_) if n=="#loan_index"));
    }
}
#[test]
fn array_comparisons_survive_unknown_origins_and_disappear_for_distinct_literals() {
    let probe = |params: &str, init: &str| {
        initializer(&format!(
            "fn f({params}):i32 {{ {init} const p=&a[0];const q=&b[0];raw p[0]+=raw q[0];return a[0];}}"
        ))
    };
    for e in [
        probe("a:i32[],b:i32[]", ""),
        probe("a:i32[]", "const b:i32[]=[1];"),
        probe("", "let a:i32[]=[1];const b:i32[]=[2];a=b;"),
    ] {
        assert!(matches!(e.kind,E::Call(n,_) if n=="#loan_guard"));
    }
    assert!(
        matches!(probe("","const a:i32[]=[1];const c:i32[]=[1];const b=c;").kind,E::Call(n,_) if n=="#loan_index")
    );
}
#[test]
fn interval_guards_cover_only_possible_overlap() {
    let check = |first: &str, second: &str| {
        let e = initializer(&format!(
            "fn f(a:i32[],b:i32[],n:i32):i32 {{const p=&a[{first}];const q=&b[{second}];raw p[0]+=raw q[0];return a[0];}}"
        ));
        let E::Call(kind, _) = e.kind else { panic!() };
        kind
    };
    assert_eq!(check("0..2", "2..4"), "#loan_range");
    assert_eq!(check("0..3", "2..4"), "#loan_ranges");
    assert_eq!(check("0..n", "2"), "#loan_range_point");
    assert_eq!(check("2", "0..n"), "#loan_point_range");
    assert_eq!(check("1", "1..1"), "#loan_range");
}

#[test]
fn literal_span_admission_requires_the_whole_fixed_range() {
    let admission = |ty: &str, bounds: &str| {
        initializer(&format!(
            "fn f(a:{ty}) {{const p=&a[{bounds}];print(p.length);}}"
        ))
        .kind
    };
    for bounds in ["0..3", "3..3", "1..3"] {
        assert!(matches!(
            admission("[i32;3]", bounds),
            E::Literal(Value::Int(3))
        ));
    }
    for (ty, bounds) in [
        ("[i32;3]", "0..4"),
        ("[i32;3]", "2..1"),
        ("[i32;3]", "-1..1"),
        ("i32[]", "0..3"),
    ] {
        assert!(matches!(admission(ty, bounds), E::Call(n, _) if n == "#loan_range"));
    }
}

#[test]
fn adjacent_endpoints_must_refer_to_the_same_stable_slot() {
    let check = |first: &str, between: &str, second: &str| {
        let e = initializer(&format!(
            "fn f(a:i32[],b:i32[],n:i32,m:i32) {{const p=&a[{first}];{between}const q=&b[{second}];raw p[0]+=raw q[0];}}"
        ));
        let E::Call(kind, _) = e.kind else { panic!() };
        kind
    };
    assert_eq!(check("0..n", "", "n..m"), "#loan_range");
    assert_eq!(check("n..n+2", "", "n+2..m"), "#loan_range");
    assert_eq!(check("0..n", "", "n"), "#loan_index");
    assert_eq!(check("n-1", "", "n..m"), "#loan_range");
    assert_eq!(check("n..n", "", "0..m"), "#loan_range");
    assert_eq!(check("n..n+2", "", "n+1..m"), "#loan_ranges");
    assert_eq!(check("0..n", "", "m..4"), "#loan_ranges");
    assert_eq!(check("0..n", "n--;", "n..4"), "#loan_ranges");
    assert_eq!(
        check("0..n", "const s=&n;raw s[0]--;", "n..4"),
        "#loan_ranges"
    );
}

#[test]
fn loop_access_proofs_are_per_slot_and_per_loan() {
    let guarded = |bounds: &str, start: &str, end: &str, before: &str, index: &str| {
        let m = parse(&format!("fn f(a:i32[],n:i32){{const p=&a[{bounds}]; const q=&a[0..n];for i in {start}..{end} {{{before}print(raw p[{index}]);}}}}" )).unwrap();
        let S::Function(_, _, _, body) = &m.body[0].kind else {
            panic!()
        };
        let S::ForIn { body, .. } = &body.last().unwrap().kind else {
            panic!()
        };
        let S::Print(values) = &body.last().unwrap().kind else {
            panic!()
        };
        let E::Index(_, offset) = &values[0].kind else {
            panic!()
        };
        matches!(&offset.kind, E::Call(n, _) if n == "#loan_offset")
    };
    assert!(!guarded("1..n", "0", "p.length", "", "i"));
    assert!(!guarded(
        "1..n",
        "0",
        "p.length",
        "const j=(i+1)%p.length;",
        "j"
    ));
    assert!(!guarded("n..n+4", "1", "4", "", "i"));
    assert!(!guarded("n..n+4", "0", "q.length", "", "3"));
    assert!(guarded("n..n+4", "0", "q.length", "", "4"));
    assert!(guarded("1..n", "0", "q.length", "", "i"));
    assert!(guarded("1..n", "-1", "p.length", "", "i"));
    assert!(guarded("1..n", "0", "p.length", "i++;", "i"));
    assert!(guarded(
        "1..n",
        "0",
        "p.length",
        "const s=&i;raw s[0]++;",
        "i"
    ));
    assert!(guarded("1..n", "0", "p.length", "", "(i-1)%p.length"));
    assert!(guarded("1..2", "0", "4", "", "i%-3"));
}

#[test]
fn field_comparison_requires_actual_alias_uncertainty() {
    let probe = |params: &str, init: &str| {
        let p=parse(&format!("struct Pair{{x:i32}} fn f({params}):i32 {{ {init} const p=&a.x;const q=&b.x;raw p[0]+=raw q[0];return a.x;}}" )).unwrap();
        let S::Function(_, _, _, body) = &p.body.last().unwrap().kind else {
            panic!()
        };
        body.iter().any(|s|matches!(&s.kind,S::Evaluate(Expr{kind:E::Property(base,_),..}) if matches!(&base.kind,E::Call(n,_) if n=="#loan_field_guard")))
    };
    assert!(probe("a:Pair,b:Pair", ""));
    assert!(!probe("", "const a=Pair{x:1};const b=Pair{x:1};"));
}

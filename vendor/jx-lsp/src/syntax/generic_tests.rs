use super::{Expression, RecordDecl, Statement, Type, parse};

#[test]
fn only_requested_specializations_emit_declarations_and_methods() {
    let program = parse(
        r#"
class Unused<T>(x: T)
class Box<T>(x: T) { get(): T => x }
const a: Box<i32> = Box(1)
const b = Box<int32>(2)
const c = Box<i32>(3)
const d = Box(false)
"#,
    )
    .unwrap();
    let mut calls = Vec::new();
    let mut classes = Vec::new();
    let mut functions = Vec::new();
    for stmt in &program.body {
        match &stmt.kind {
            Statement::Define(_, _, expr) => {
                let Expression::Call(name, _) = &expr.kind else {
                    panic!("expected constructor call")
                };
                calls.push(name.as_str());
            }
            Statement::StructDecl(name, fields, RecordDecl::Class) => {
                classes.push((name.as_str(), fields[0].ty.clone()));
            }
            Statement::Function(name, ..) => functions.push(name.as_str()),
            _ => panic!("unexpected statement"),
        }
    }
    assert_eq!(calls, ["Box<i32>", "Box<i32>", "Box<i32>", "Box<bool>"]);
    classes.sort_by_key(|(name, _)| *name);
    assert_eq!(
        classes,
        [("Box<bool>", Type::Bool), ("Box<i32>", Type::I32)]
    );
    functions.sort_unstable();
    assert_eq!(
        functions,
        ["#Box<bool>.get", "#Box<i32>.get", "Box<bool>", "Box<i32>"]
    );
}

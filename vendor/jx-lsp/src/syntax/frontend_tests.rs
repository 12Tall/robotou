//! Feed identical source to the Rust front end and the JX modules in a fresh VM.
//! The input is quoted data, never interpreted by the driver.
use super::*;
use crate::{module::ModuleGraph, vm::Vm};
use std::{fmt::Write, path::Path};

fn compare(sources: &[&str], driver: &str, expected: String) {
    let mut program =
        String::from("import {parse, Tree} from './parser'\nimport {lex} from './lexer'\n");
    program.push_str(driver);
    for source in sources {
        let literal = source
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\r', "\\r")
            .replace('\n', "\\n")
            .replace('\t', "\\t");
        writeln!(program, "\ninspect(\"{literal}\")").unwrap();
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("compiler/main.jx");
    let graph = ModuleGraph::from_file_text(&path, "comparison", &program).unwrap();
    let mut out = Vec::new();
    Vm::default().execute_graph(graph, false, &mut out).unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), expected);
}

#[test]
fn tokens_and_exclusive_spans() {
    let sources = [
        "",
        "x &&= true; y ||= false; z ??= null; const n: ?i32 = null",
        include_str!("../../compiler/main.jx"),
        include_str!("../../compiler/fmt.jx"),
        include_str!("../../compiler/formatter.jx"),
        include_str!("../../compiler/lexer.jx"),
        include_str!("../../compiler/parser.jx"),
        "\u{a0}\u{2003}分数２\r\n$_π\u{2028}x\u{2029}y\tZ",
        "0o7_7 0B11 0xFFFF_FFFF 0X00000 1_2.3_4E+5 1.e-2 1..3 1...2 1.",
        "'甲\\n🙂' /* multi\rline */ \"\\t\\r\\\\\\'\\\"\" // comment\n ok",
        "(){}[];,:?. ... .. ++ -- += -= *= /= %= + - * / % &= |= ^= & | ^ ~",
        ">>>= >>> >>= >> >= > <<= << <= < => == != = ! >>>>= <<<= ==> !=>",
        "`a\r\n${{a: `b${x}`}.a /* } */} ${'}'}\\`\\$\\n` ``",
    ];
    let mut expected = String::new();
    for source in sources {
        for t in lex(source).unwrap() {
            let mut tail = false;
            let (kind, value) = match t.kind {
                Kind::Word(v) => ("Word", v),
                Kind::Text(v) => ("Text", v),
                Kind::Number(v) => ("Number", v),
                Kind::RadixInt(v) => ("RadixInt", v.to_string()),
                Kind::Template { text, tail: end } => {
                    tail = end;
                    ("Template", text)
                }
                Kind::Symbol(v) => ("Symbol", v.to_owned()),
                Kind::End => ("End", String::new()),
            };
            writeln!(
                expected,
                "{kind} {} {} {} {tail} {}\n{value}",
                t.pos,
                t.end_line,
                t.end_col,
                value.chars().count()
            )
            .unwrap();
        }
    }
    compare(
        &sources,
        r#"
fn inspect(source: string) {
    const scan = lex(source)
    for t in scan.tokens {
        print(t.kind, `${t.line}:${t.col}`, t.endLine, t.endCol, t.tail, t.value.length)
        print(t.value)
    }
}
"#,
        expected,
    );
}

#[test]
fn first_error_and_continuation() {
    let nested = format!("{}x{}", "(".repeat(64), ")".repeat(64));
    let suffix = format!("x{}", ".v".repeat(64));
    let indices = format!("x{}", "[0]".repeat(64));
    let sources = [
        "0o",
        "0x_",
        "0b102",
        "0o8",
        "0x汉",
        "0x100000000",
        "1e+",
        "1e_1",
        "1._1",
        "10__1",
        "x === 1",
        "a !== b",
        "分数\r\n  🙂",
        "x\u{7f}",
        "'\\q'",
        "'x\n'",
        "/* unclosed",
        "`oops",
        "`a${1}\\q`",
        "`a${`b${x",
        "`a${1}b${foo",
        "`${}`",
        "let x =\n",
        "let = 3",
        "const if = 1",
        "a + * b",
        "a\nb..name",
        "true ? a",
        "obj.",
        "print(1",
        "print(a,)",
        "let x = 1 let y = 2",
        "const a = [1,2",
        "foo(x:1, x:2)",
        "foo(x:1, 2)",
        "fn add(a, a) => a",
        "fn f(a=1,b) {}",
        "fn f() { return\nx }",
        "fn f():i32 { return; }",
        "fn f() {",
        "struct X { a:i32, a:i32 }",
        "import {a} from x",
        "export 1",
        "fn f() { import {x} from 'x' }",
        "if ok",
        "if (x) let a = 2",
        "return 1",
        "break",
        "continue",
        "let x = n++",
        "++x",
        "x\n++",
        "1 = 2",
        "defer a.b()",
        "for i in 1.. {",
        "switch(x){default:default:}",
        "18446744073709551616",
        "-9223372036854775809",
        "let a: [i32; 2.0] = []",
        &nested,
        &suffix,
        &indices,
        "fn f(x):i32 { if x { return 1 } }",
        "fn f():i32 { switch (x) { case 1: break; default: return 1 } }",
        "interface A { f(x:i32 = 1):i32 }",
        "interface A { f():i32 => 1 }",
        "class A { override f() {} }",
        "class A { f() {}; f() {} }",
        "fn f(n) { let n = 3 }",
        "let x=1; const x=2",
        "export const x=1; export const x=2",
        "import {foo as x, x} from 'lib'",
        "const a=0; import {a} from 'lib'",
        "{let [a, b] = pair(); const b = 1}",
        "struct X {}; class X",
        "class A {",
        "class A { foo():i32 => 1",
        "[",
        "const s = fn F(a)",
        "const s = fn F(a) { return a }",
    ];
    let mut expected = String::new();
    for source in sources {
        let Err(e) = parse(source) else {
            panic!("expected invalid source {source}")
        };
        writeln!(expected, "0 0 -1 {} {} {}", e.pos, e.incomplete, e.message).unwrap();
    }
    compare(
        &sources,
        r#"
fn inspect(source: string) {
    const t = parse(source)
    print(t.tokens.length, t.nodes.length, t.root, `${t.line}:${t.col}`, t.incomplete, t.message)
}
"#,
        expected,
    );
}

// Compare preorder with arity, which uniquely specifies an ordered tree.
// Rust distinguishes overloadable infix arithmetic after parsing. Both are
// Binary in the source AST. Grouping changes the Rust diagnostic anchor.
fn trace(e: &Expr, out: &mut String) {
    use Expression::*;
    let (kind, children): (&str, Vec<&Expr>) = match &e.kind {
        Name(n) if n == "#receiver" => ("Receiver", vec![]),
        Name(_) => ("Name", vec![]),
        Literal(Value::Bool(_) | Value::Null) => ("Literal", vec![]),
        Literal(Value::Text(_)) => ("Text", vec![]),
        Literal(_) => ("Number", vec![]),
        Unary(_, x) => ("Unary", vec![x]),
        Binary(_, x, y) => ("Binary", vec![x, y]),
        Arithmetic(_, args) => ("Binary", args.values.iter().collect()),
        ShortCircuit(op, x, y) => (
            match *op {
                "??" => "Coalesce",
                "?." => "Optional",
                _ => "Binary",
            },
            vec![x, y],
        ),
        Choose(x, y, z) => ("Choose", vec![x, y, z]),
        Call(_, args) => ("Call", args.values.iter().collect()),
        MethodCall { args, .. } => ("MethodCall", args.values.iter().collect()),
        Index(x, y) => ("Index", vec![x, y]),
        Property(x, _) => ("Property", vec![x]),
        Spread(_, xs) => ("Spread", xs.iter().collect()),
        Array(xs) => ("Array", xs.iter().collect()),
        Template(xs) => ("Template", xs.iter().collect()),
        Record(_, _) => unreachable!(),
    };
    writeln!(out, "{kind} {} {}", e.pos, children.len()).unwrap();
    for child in children {
        trace(child, out);
    }
}

#[test]
fn ordered_expression_trees() {
    let sources = [
        "a + b * c - d / e % f",
        "a | b ^ c & d == e < f << g + h * i",
        "a - b - c",
        "(a+b)*c",
        "f((x + y), ((1)))",
        "((a.b)[0])",
        "a ? b : c ? d : e",
        "a ? b ? c : d : e",
        "a?.b.c?.[i].method(x) ?? b ?? c",
        "x ?? false ? a : y ?? 2 + 3",
        "a ?? b || c && d == e ? f : !g",
        "(a?.b).c",
        "f(1, -2, [true, false])[i + 1].map(x).length",
        "!~x != -y",
        "`甲${f(a)}:\n${`b${n}`}`",
        "甲(1, 2).字段[0]",
        "x +\r\n y * z",
        "[]",
        "a >>> b >> c << d",
        "1..value",
        "null",
        "-9223372036854775808",
        "9223372036854775808",
        "18446744073709551615",
    ];
    let mut expected = String::new();
    for source in sources {
        let program = parse(source).unwrap();
        let Statement::Evaluate(expr) = &program.body[0].kind else {
            panic!()
        };
        trace(expr, &mut expected);
    }
    compare(
        &sources,
        r#"
fn visit(t: Tree, id: i32) {
    const n = t.nodes[id]
    const tok = t.tokens[n.pos]
    print(n.kind, `${tok.line}:${tok.col}`, n.children.length)
    for child in n.children { visit(t, child) }
}
fn inspect(source: string) {
    const t = parse(source)
    if t.message != "" { print(t.message); return }
    const stmt = t.nodes[t.root].children[0]
    visit(t, t.nodes[stmt].children[0])
}
"#,
        expected,
    );
}

// Normalize wrappers that only the source tree retains. Include block
// boundaries, so moving a return across an else cannot pass by accident.
#[test]
fn functions_and_control_flow() {
    fn suite(body: &[Stmt], out: &mut String) {
        writeln!(out, "body {}", body.len()).unwrap();
        for stmt in body {
            let pos = stmt.pos;
            match &stmt.kind {
                Statement::Function(name, params, _, body) => {
                    writeln!(out, "Function {pos} {name} {}", params.len()).unwrap();
                    for p in params {
                        writeln!(out, "{} {}", p.pos, p.name).unwrap();
                    }
                    suite(body, out);
                }
                Statement::If(test, yes, no) => {
                    writeln!(out, "If {pos}").unwrap();
                    trace(test, out);
                    suite(yes, out);
                    suite(no, out);
                }
                Statement::While(test, body) => {
                    writeln!(out, "While {pos}").unwrap();
                    trace(test, out);
                    suite(body, out);
                }
                Statement::Define(p, _, expr) => {
                    writeln!(out, "Define {pos} {}", p.name).unwrap();
                    trace(expr, out);
                }
                Statement::Return(expr) => {
                    writeln!(out, "Return {pos}").unwrap();
                    trace(expr, out);
                }
                Statement::Print(args) => {
                    writeln!(out, "Print {pos} {}", args.len()).unwrap();
                    for e in args {
                        trace(e, out);
                    }
                }
                Statement::Break => writeln!(out, "Break {pos}").unwrap(),
                _ => unreachable!(),
            }
        }
    }
    let sources = [
        "fn sum(a:i32,b:i32):i32 => a+b\nconst 和=sum(1,2)\nprint(和)",
        "fn f(x) { if x > 0 { return x } else { return -x } }\nwhile f(1) == 1 { print(1,2); break }",
    ];
    let mut expected = String::new();
    for source in sources {
        suite(&parse(source).unwrap().body, &mut expected);
    }
    compare(
        &sources,
        r#"
fn suite(t: Tree, ids: i32[]) {
    print("body",ids.length)
    for id in ids { visit(t,id) }
}
fn visit(t: Tree, id: i32) {
    const n = t.nodes[id]
    const anchor = t.tokens[n.pos]
    const pos = `${anchor.line}:${anchor.col}`
    const kids = n.children
    if n.kind == "Function" {
        const args = t.nodes[kids[1]].children
        print(n.kind, pos, t.tokens[t.nodes[kids[0]].at].value, args.length)
        for arg in args {
            const p = t.tokens[t.nodes[arg].at]
            print(`${p.line}:${p.col}`, p.value)
        }
        const body = t.nodes[kids[kids.length-1]]
        if body.kind == "Block" { suite(t,body.children) }
        else { suite(t,[kids[kids.length-1]]) }
    } else if n.kind == "Block" { suite(t,kids) }
    else if n.kind == "Define" {
        print(n.kind,pos,t.tokens[t.nodes[kids[0]].at].value)
        visit(t,kids[kids.length-1])
    } else {
        if " If While Return Break ".indexOf(" " + n.kind + " ") >= 0 { print(n.kind,pos) }
        else { print(n.kind,pos,kids.length) }
        for child in kids { visit(t,child) }
    }
}
fn inspect(source: string) {
    const t=parse(source)
    if t.message == "" { suite(t,t.nodes[t.root].children) }
    else { print(t.message) }
}
"#,
        expected,
    );
}

//! Validate a closed scalar program before any module runs. A worker sees
//! only numbered slots, checked operators, branches and immutable callees.
use super::*;
use crate::stdlib::{simd, worker::Scalar};
use std::fmt::Write;
use std::sync::Arc;

const LIMIT: usize = 64;
const MAX_DEPTH: usize = 8;

type Execution<T> = std::result::Result<T, &'static str>;
// Each constant costs at least two nodes; also reserve the input slot.
const SLOTS: usize = 1 + LIMIT / 2;
type Frame = [i32; SLOTS];

#[derive(Clone, Debug)]
pub(crate) struct Kernel(Arc<Body>);

#[derive(Debug)]
struct Body {
    steps: Vec<Step>,
    cost: usize,
    depth: usize,
}

#[derive(Debug)]
pub(crate) enum Step {
    Bind(usize, Node),
    Block(Vec<Step>),
    If(Node, Vec<Step>, Vec<Step>),
    Return(Node),
}

#[derive(Debug)]
pub(crate) enum Node {
    Local(usize),
    Constant(i32),
    Apply(Scalar, Box<Node>, Box<Node>),
    Select(Box<Node>, Box<Node>, Box<Node>),
    Call(Kernel, Box<Node>),
}

impl Kernel {
    // Bottom-up closure, bounded independently of module size. A forward
    // call may need another round. Cycles have no seed, and the depth check
    // also applies to imported and previously compiled REPL summaries.
    pub(super) fn collect(program: &mut Module, kernels: &mut HashMap<String, Self>) {
        let mut pending = Vec::new();
        for stmt in &program.body {
            if let S::Function(name, params, Type::I32, body) = &stmt.kind
                && !name.starts_with('#')
                && let [p] = params.as_slice()
                && p.ty == Type::I32
                && p.default.is_none()
                && p.pattern.is_none()
            {
                pending.push((name, p, body));
            }
        }
        for _ in 0..MAX_DEPTH {
            let before = pending.len();
            pending.retain(|&(name, p, body)| {
                let Some(kernel) = Check::compile(p, body, kernels) else {
                    return true;
                };
                if program.path.is_none() || program.exports.contains(name) {
                    program.loans.kernels.insert(name.clone(), kernel.clone());
                }
                kernels.insert(name.clone(), kernel);
                false
            });
            if pending.is_empty() || before == pending.len() {
                break;
            }
        }
    }

    pub(crate) fn steps(&self) -> &[Step] {
        &self.0.steps
    }

    pub(crate) fn eval(&self, x: i32) -> Execution<i32> {
        let mut frame = [0; SLOTS];
        frame[0] = x;
        Ok(execute(&self.0.steps, &mut frame)?.expect("validated scalar return"))
    }

    // Only a direct return can skip the interpreter. Earlier bindings and
    // statements may fail even if the returned expression never uses them.
    fn vector_op(&self) -> Option<simd::Op> {
        let [Step::Return(value)] = self.0.steps.as_slice() else {
            return None;
        };
        value.vector_op()
    }

    pub(crate) fn map(&self) -> impl simd::Block + use<> {
        let kernel = self.clone();
        simd::Map::new(move |x| kernel.eval(x), self.vector_op())
    }

    pub(crate) fn native_map(&self) -> String {
        let op = self
            .vector_op()
            .map_or_else(|| "None".into(), |op| format!("Some(simd::Op::{op:?})"));
        format!("simd::Map::new({}, {op})", self.native())
    }

    fn native(&self) -> String {
        let mut out = String::from("(|k0:i32| -> Result<i32,&'static str> {");
        emit(&self.0.steps, &mut out);
        out.push_str("})");
        out
    }
}

// All scalar values occupy one i32 slot. Keep booleans distinct until
// validation is complete, including inferred locals and ternary branches.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Int,
    Bool,
}

#[derive(Clone, Copy)]
enum Binding {
    Pending,
    Local(usize, Kind),
}

struct Check<'a> {
    kernels: &'a HashMap<String, Kernel>,
    // A present but uninitialized binding masks both outer variables and
    // helper names throughout the block, even in its own initializer.
    scopes: Vec<HashMap<&'a str, Binding>>,
    next: usize,
    remaining: usize,
    depth: usize,
}

impl<'a> Check<'a> {
    fn compile(
        p: &'a Param,
        body: &'a [Stmt],
        kernels: &'a HashMap<String, Kernel>,
    ) -> Option<Kernel> {
        let mut check = Self {
            kernels,
            scopes: vec![HashMap::from([(
                p.name.as_str(),
                Binding::Local(0, Kind::Int),
            )])],
            next: 1,
            remaining: LIMIT,
            depth: 1,
        };
        let (steps, returns) = check.block(body)?;
        returns.then(|| {
            Kernel(Arc::new(Body {
                steps,
                cost: LIMIT - check.remaining,
                depth: check.depth,
            }))
        })
    }

    fn lookup(&self, name: &str) -> Option<Binding> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
    }

    fn charge(&mut self, cost: usize) -> Option<()> {
        self.remaining = self.remaining.checked_sub(cost)?;
        Some(())
    }

    fn block(&mut self, body: &'a [Stmt]) -> Option<(Vec<Step>, bool)> {
        if body.len() > self.remaining {
            return None;
        }
        self.scopes.push(
            body.iter()
                .flat_map(|s| s.kind.declared_names())
                .map(|n| (n, Binding::Pending))
                .collect(),
        );
        let mut steps = Vec::new();
        let mut returns = false;
        for stmt in body {
            if returns {
                return None;
            }
            let step = match &stmt.kind {
                S::Define(p, false, init) if p.pattern.is_none() => {
                    self.charge(1)?;
                    let (value, kind) = self.expr(init)?;
                    if !matches!(
                        (&p.ty, kind),
                        (Type::Dynamic, _) | (Type::I32, Kind::Int) | (Type::Bool, Kind::Bool)
                    ) {
                        return None;
                    }
                    let slot = self.next;
                    self.next += 1;
                    self.scopes
                        .last_mut()?
                        .insert(&p.name, Binding::Local(slot, kind));
                    Step::Bind(slot, value)
                }
                S::If(test, yes, no) => {
                    self.charge(1)?;
                    let condition = self.typed(test, Kind::Bool)?;
                    let (yes, a) = self.block(yes)?;
                    let (no, b) = self.block(no)?;
                    returns = a && b;
                    Step::If(condition, yes, no)
                }
                S::Block(body) => {
                    self.charge(1)?;
                    let (inner, done) = self.block(body)?;
                    returns = done;
                    Step::Block(inner)
                }
                S::Return(e) => {
                    returns = true;
                    // The returned expression pays for this step, preserving
                    // the original 64-node limit for expression functions.
                    Step::Return(self.typed(e, Kind::Int)?)
                }
                _ => return None,
            };
            steps.push(step);
        }
        self.scopes.pop();
        Some((steps, returns))
    }

    fn typed(&mut self, e: &Expr, expected: Kind) -> Option<Node> {
        let (node, kind) = self.expr(e)?;
        (kind == expected).then_some(node)
    }

    fn expr(&mut self, e: &Expr) -> Option<(Node, Kind)> {
        use Scalar::*;
        self.charge(1)?;
        Some(match &e.kind {
            E::Name(n) => {
                let Binding::Local(slot, kind) = self.lookup(n)? else {
                    return None;
                };
                (Node::Local(slot), kind)
            }
            E::Literal(Value::Int(i)) => (Node::Constant(*i), Kind::Int),
            E::Literal(Value::Bool(b)) => (Node::Constant(i32::from(*b)), Kind::Bool),
            E::Unary("-", v) => (
                Node::Apply(
                    Sub,
                    Box::new(Node::Constant(0)),
                    Box::new(self.typed(v, Kind::Int)?),
                ),
                Kind::Int,
            ),
            E::Binary(op, ..) | E::Arithmetic(op, _) => {
                let (a, b) = e.kind.operands();
                let op = match *op {
                    "+" => Add,
                    "-" => Sub,
                    "*" => Mul,
                    "%" => Rem,
                    "&" => And,
                    "|" => Or,
                    "^" => Xor,
                    "==" => Eq,
                    "!=" => Ne,
                    "<" => Lt,
                    "<=" => Le,
                    ">" => Gt,
                    ">=" => Ge,
                    _ => return None,
                };
                let kind = if matches!(op, Eq | Ne | Lt | Le | Gt | Ge) {
                    Kind::Bool
                } else {
                    Kind::Int
                };
                let left = self.typed(a, Kind::Int)?;
                let right = self.typed(b, Kind::Int)?;
                (Node::Apply(op, Box::new(left), Box::new(right)), kind)
            }
            E::Choose(t, a, b) => {
                let condition = self.typed(t, Kind::Bool)?;
                let (yes, kind) = self.expr(a)?;
                let no = self.typed(b, kind)?;
                (
                    Node::Select(Box::new(condition), Box::new(yes), Box::new(no)),
                    kind,
                )
            }
            E::Call(name, args) if self.lookup(name).is_none() && args.named.is_empty() => {
                let [arg] = args.values.as_slice() else {
                    return None;
                };
                let callee = self.kernels.get(name)?.clone();
                // Count every occurrence (including both sides of a branch),
                // not just distinct callees. No exponential code expansion.
                self.charge(callee.0.cost)?;
                self.depth = self.depth.max(callee.0.depth + 1);
                if self.depth > MAX_DEPTH {
                    return None;
                }
                (
                    Node::Call(callee, Box::new(self.typed(arg, Kind::Int)?)),
                    Kind::Int,
                )
            }
            _ => return None,
        })
    }
}

fn execute(steps: &[Step], frame: &mut Frame) -> Execution<Option<i32>> {
    for step in steps {
        let result = match step {
            Step::Bind(slot, value) => {
                frame[*slot] = value.eval(frame)?;
                continue;
            }
            Step::Block(body) => execute(body, frame)?,
            Step::If(test, yes, no) => {
                execute(if test.eval(frame)? != 0 { yes } else { no }, frame)?
            }
            Step::Return(value) => Some(value.eval(frame)?),
        };
        if result.is_some() {
            return Ok(result);
        }
    }
    Ok(None)
}

// Generated identifiers are internal slot numbers only. A nested closure
// gives each callee a fresh frame and its own return/error boundary.
fn emit(steps: &[Step], out: &mut String) {
    for step in steps {
        match step {
            Step::Bind(slot, value) => write!(out, "let k{slot}={};", value.native()).unwrap(),
            Step::Block(body) => {
                out.push('{');
                emit(body, out);
                out.push('}');
            }
            Step::If(test, yes, no) => {
                write!(out, "if {} != 0 {{", test.native()).unwrap();
                emit(yes, out);
                out.push_str("} else {");
                emit(no, out);
                out.push('}');
            }
            Step::Return(value) => write!(out, "return Ok({});", value.native()).unwrap(),
        }
    }
}

impl Node {
    fn literal(&self) -> Option<i32> {
        match self {
            Self::Constant(n) => Some(*n),
            Self::Apply(Scalar::Sub, zero, n) if matches!(**zero, Self::Constant(0)) => {
                n.literal()?.checked_neg()
            }
            _ => None,
        }
    }

    // Recognize input * constant, never a reassociated product.
    fn scale(&self) -> Option<i32> {
        let Self::Apply(Scalar::Mul, a, b) = self else {
            return None;
        };
        match (&**a, &**b) {
            (Self::Local(0), k) | (k, Self::Local(0)) => k.literal(),
            _ => None,
        }
    }

    fn vector_op(&self) -> Option<simd::Op> {
        use simd::Op;
        if let Self::Select(test, yes, no) = self {
            let Self::Apply(cmp, x, bound) = &**test else {
                return None;
            };
            if !matches!(**x, Self::Local(0)) {
                return None;
            }
            let k = bound.literal()?;
            if matches!(cmp, Scalar::Lt | Scalar::Le)
                && k == 0
                && matches!(&**yes, Self::Apply(Scalar::Sub, a, b) if a.literal() == Some(0) && matches!(**b, Self::Local(0)))
                && matches!(**no, Self::Local(0))
            {
                return Some(Op::Abs);
            }
            // Only constant or identity branches. Reject crossed bounds
            // rather than silently changing the order of two comparisons.
            if yes.literal()? != k {
                return None;
            }
            let (lo, hi) = match &**no {
                Self::Local(0) => (i32::MIN, i32::MAX),
                other => match other.vector_op()? {
                    Op::Clamp(lo, hi) => (lo, hi),
                    _ => return None,
                },
            };
            return match cmp {
                Scalar::Lt | Scalar::Le if lo <= k && k <= hi => Some(Op::Clamp(k, hi)),
                Scalar::Gt | Scalar::Ge if lo <= k && k <= hi => Some(Op::Clamp(lo, k)),
                _ => None,
            };
        }
        let Self::Apply(op, a, b) = self else {
            return None;
        };
        if matches!(op, Scalar::Mul) {
            if matches!((&**a, &**b), (Self::Local(0), Self::Local(0))) {
                return Some(Op::Square);
            }
            return Some(Op::MulAdd(self.scale()?, 0));
        }
        let (input, k) = if let Some(k) = b.literal() {
            (&**a, k)
        } else if !matches!(op, Scalar::Sub) {
            (&**b, a.literal()?)
        } else {
            return None;
        };
        if !matches!(input, Self::Local(0)) {
            let bias = match op {
                Scalar::Add => k,
                Scalar::Sub => k.checked_neg()?,
                _ => return None,
            };
            return Some(Op::MulAdd(input.scale()?, bias));
        }
        Some(match op {
            Scalar::Add => Op::Add(k),
            Scalar::Sub => Op::Sub(k),
            Scalar::And => Op::And(k),
            Scalar::Or => Op::Or(k),
            Scalar::Xor => Op::Xor(k),
            _ => return None,
        })
    }

    fn eval(&self, frame: &Frame) -> Execution<i32> {
        match self {
            Self::Local(slot) => Ok(frame[*slot]),
            Self::Constant(n) => Ok(*n),
            Self::Apply(op, a, b) => op.apply(a.eval(frame)?, b.eval(frame)?),
            Self::Select(t, a, b) => if t.eval(frame)? != 0 { a } else { b }.eval(frame),
            Self::Call(callee, arg) => callee.eval(arg.eval(frame)?),
        }
    }

    fn native(&self) -> String {
        match self {
            Self::Local(slot) => format!("k{slot}"),
            Self::Constant(i) => format!("({i}i32)"),
            Self::Apply(op, a, b) => format!(
                "worker::Scalar::{op:?}.apply({}, {})?",
                a.native(),
                b.native()
            ),
            Self::Select(t, a, b) => format!(
                "(if {} != 0 {{ {} }} else {{ {} }})",
                t.native(),
                a.native(),
                b.native()
            ),
            Self::Call(callee, arg) => format!("{}({})?", callee.native(), arg.native()),
        }
    }
}

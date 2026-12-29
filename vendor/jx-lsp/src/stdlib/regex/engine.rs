//! Ordered Thompson instructions. No backreferences or lookaround: whether
//! a continuation succeeds depends only on its instruction and input offset.
use super::alloc::{vec, vec::Vec};
use super::syntax::{self, Assert, Atom, Expr, word};
use super::{MAX_GROUPS, Result};

const MAX_CODE: usize = 4096;
const MAX_STATES: usize = 32 * 1024 * 1024;
const MAX_TRAIL: usize = 1024 * 1024;

#[derive(Debug)]
enum Inst {
    Consume(Atom, usize),
    Check(Assert, usize),
    Save(usize, usize),
    Fork(usize, usize),
    Accept,
}

#[derive(Debug)]
pub struct Program {
    code: Vec<Inst>,
    entry: usize,
    pub(super) groups: usize,
    cost: usize,
}

struct Compiler {
    code: Vec<Inst>,
    visits: usize,
}

impl Compiler {
    fn emit(&mut self, inst: Inst) -> Result<usize> {
        let pc = self.code.len();
        if pc == MAX_CODE {
            return Err("regex program exceeds 4096 instructions".into());
        }
        self.code.push(inst);
        Ok(pc)
    }

    // Compile right to left with an explicit continuation. Limit work even
    // when nested counted repetitions expand a body that emits no code.
    fn build(&mut self, expr: &Expr, mut next: usize) -> Result<usize> {
        self.visits += 1;
        if self.visits > 65536 {
            return Err("regex compilation work limit exceeded".into());
        }
        match expr {
            Expr::Consume(atom) => self.emit(Inst::Consume(atom.clone(), next)),
            Expr::Check(check) => self.emit(Inst::Check(*check, next)),
            Expr::Sequence(terms) => {
                for term in terms.iter().rev() {
                    next = self.build(term, next)?;
                }
                Ok(next)
            }
            Expr::Either(choices) => {
                let (last, rest) = choices.split_last().unwrap();
                let mut entry = self.build(last, next)?;
                for choice in rest.iter().rev() {
                    let first = self.build(choice, next)?;
                    entry = self.emit(Inst::Fork(first, entry))?;
                }
                Ok(entry)
            }
            Expr::Capture(id, body) => {
                let end = self.emit(Inst::Save(2 * id + 1, next))?;
                let inner = self.build(body, end)?;
                self.emit(Inst::Save(2 * id, inner))
            }
            Expr::Repeat {
                body,
                min,
                max,
                lazy,
            } => {
                let fork = |take, skip| {
                    if *lazy {
                        Inst::Fork(skip, take)
                    } else {
                        Inst::Fork(take, skip)
                    }
                };
                let mut required = *min;
                if let Some(limit) = max {
                    let exit = next;
                    for _ in *min..*limit {
                        let take = self.build(body, next)?;
                        next = self.emit(fork(take, exit))?;
                    }
                } else {
                    let head = self.emit(Inst::Accept)?;
                    let take = self.build(body, head)?;
                    self.code[head] = fork(take, next);
                    // For + and {m,} the first mandatory trip through the
                    // loop can reuse its body. Nested + stays linear in size.
                    next = if required > 0 {
                        required -= 1;
                        take
                    } else {
                        head
                    };
                }
                for _ in 0..required {
                    next = self.build(body, next)?;
                }
                Ok(next)
            }
        }
    }
}

impl Program {
    pub(super) fn compile(pattern: &str) -> Result<Self> {
        let (expr, groups) = syntax::parse(pattern)?;
        let mut compiler = Compiler {
            code: vec![Inst::Accept],
            visits: 0,
        };
        let entry = compiler.build(&expr, 0)?;
        let code = compiler.code;
        let cost = code
            .iter()
            .map(|inst| match inst {
                Inst::Consume(atom, _) => atom.cost(),
                _ => 1,
            })
            .sum();
        Ok(Self {
            code,
            entry,
            groups,
            cost,
        })
    }
}

pub(super) struct Hit {
    pub(super) start: usize,
    pub(super) end: usize,
    slots: [usize; 2 * (MAX_GROUPS + 1)],
}

impl Hit {
    pub(super) fn span(&self, group: usize) -> Option<(usize, usize)> {
        let start = self.slots[2 * group];
        (start != usize::MAX).then(|| (start, self.slots[2 * group + 1]))
    }
}

pub(super) struct Search<'a> {
    program: &'a Program,
    text: Vec<char>,
    seen: Vec<u64>,
    // A compact trail of forks and capture boundaries on the current path.
    // Offsets are below MAX_STATES, so each entry fits in one u32.
    trail: Vec<u32>,
    from: usize,
}

impl<'a> Search<'a> {
    pub(super) fn new(program: &'a Program, text: Vec<char>) -> Result<Self> {
        let rows = text.len() + 1;
        if program.cost > MAX_STATES / rows {
            return Err("regex match work limit exceeded".into());
        }
        let seen = vec![0; (rows * program.code.len()).div_ceil(64)];
        Ok(Self {
            program,
            text,
            seen,
            trail: Vec::new(),
            from: 0,
        })
    }

    fn check(&self, test: Assert, at: usize) -> bool {
        match test {
            Assert::Start => at == 0,
            Assert::End => at == self.text.len(),
            Assert::Boundary(want) => {
                let left = at > 0 && word(self.text[at - 1]);
                let right = self.text.get(at).is_some_and(|&ch| word(ch));
                (left != right) == want
            }
        }
    }

    fn push(&mut self, index: usize) -> Result<()> {
        if self.trail.len() == MAX_TRAIL {
            return Err("regex trail limit exceeded".into());
        }
        self.trail.push(index as u32);
        Ok(())
    }

    fn accept(&mut self, end: usize) -> Hit {
        let code = &self.program.code;
        let mut slots = [usize::MAX; 2 * (MAX_GROUPS + 1)];
        slots[0] = self.from;
        slots[1] = end;
        for index in self.trail.drain(..) {
            if let Inst::Save(slot, _) = code[index as usize % code.len()] {
                slots[slot] = index as usize / code.len();
            }
        }
        let start = self.from;
        self.from = if start == end { end + 1 } else { end };
        // A new match can reuse the previous end, including zero-width
        // assertions. Later rows were visited only on failed branches.
        if start != end {
            for index in end * code.len()..(end + 1) * code.len() {
                self.seen[index / 64] &= !(1 << (index % 64));
            }
        }
        Hit { start, end, slots }
    }

    pub(super) fn next(&mut self) -> Result<Option<Hit>> {
        let code = &self.program.code;
        let width = code.len();
        while self.from <= self.text.len() {
            let mut at = self.from;
            let mut pc = self.program.entry;
            'path: loop {
                let index = at * width + pc;
                let mask = 1 << (index % 64);
                let bits = &mut self.seen[index / 64];
                if *bits & mask == 0 {
                    *bits |= mask;
                    match &code[pc] {
                        Inst::Accept => return Ok(Some(self.accept(at))),
                        Inst::Fork(first, _) | Inst::Save(_, first) => {
                            self.push(index)?;
                            pc = *first;
                            continue;
                        }
                        Inst::Check(test, next) if self.check(*test, at) => {
                            pc = *next;
                            continue;
                        }
                        Inst::Consume(atom, next)
                            if self.text.get(at).is_some_and(|&ch| atom.matches(ch)) =>
                        {
                            at += 1;
                            pc = *next;
                            continue;
                        }
                        _ => {}
                    }
                }
                // Discard captures from a failed path. Only the first visit
                // to a fork can schedule its lower-priority continuation.
                while let Some(index) = self.trail.pop() {
                    if let Inst::Fork(_, other) = code[index as usize % width] {
                        at = index as usize / width;
                        pc = other;
                        continue 'path;
                    }
                }
                break;
            }
            self.from += 1;
        }
        Ok(None)
    }
}

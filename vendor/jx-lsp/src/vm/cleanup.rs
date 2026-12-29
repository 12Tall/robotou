//! A registration owns only the evaluated arguments, not the registering frame.
//! Normal exits pop a statically known suffix. On error the remaining suffixes
//! across all callers are already in the correct unwind order.
use super::*;

pub(super) enum Action {
    Call(Rc<Code>),
    Handler {
        _groups: crate::stdlib::worker::CatchBoundary,
        depth: usize,
        pc: usize,
        source: usize,
    },
    Group(Pos, crate::stdlib::worker::Group),
}

struct Pending {
    // A registration is interleaved with lexical value drops. Its arguments
    // are owned separately, so truncating later locals never invalidates them.
    slots: usize,
    cursors: usize,
    optional: usize,
    module: usize,
    on_error: bool,
    action: Action,
    arguments: Vec<Value>,
}

#[derive(Default)]
pub(super) struct Execution {
    pub stack: Vec<Value>,
    pub cursors: Vec<(Cursor, usize)>,
    pub named: NamedStack,
    depth: usize,
    pending: Vec<Pending>,
}

impl Execution {
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn only_stack(&self) -> bool {
        self.pending.is_empty()
            && self.depth == 0
            && self.cursors.is_empty()
            && self.named.pending.is_empty()
    }

    pub fn register(&mut self, module: usize, on_error: bool, action: Action, argc: usize) {
        let arguments = self.stack.split_off(self.stack.len() - argc);
        self.pending.push(Pending {
            slots: self.stack.len(),
            cursors: self.cursors.len(),
            optional: self.named.pending.len(),
            module,
            on_error,
            action,
            arguments,
        });
    }

    fn pop(&mut self) -> Option<Pending> {
        let item = self.pending.pop()?;
        self.stack.truncate(item.slots);
        self.cursors.truncate(item.cursors);
        self.named.pending.truncate(item.optional);
        Some(item)
    }

    pub fn run(
        mut self,
        vm: &mut Runtime,
        module: usize,
        code: &Code,
        active: &mut usize,
        out: &mut impl Write,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<()> {
        let result = vm
            .resume(
                coroutines::Frames::new(module, code, false),
                active,
                out,
                undo,
                &mut self,
            )
            .map(|pause| {
                debug_assert!(pause.is_none());
            });
        if result.is_err() {
            // Keep the original error and its defining module. A failing
            // cleanup must neither mask it nor skip the next registration.
            self.unwind(0, vm, out, undo);
        }
        debug_assert!(self.pending.is_empty());
        result
    }

    // The marker is part of the same stack as defers. Popping it
    // restores the operand stack, iterators and pending default arguments.
    pub(super) fn recover(
        &mut self,
        vm: &mut Runtime,
        out: &mut impl Write,
        undo: &mut ArrayConstraintUndo,
    ) -> Option<(usize, usize, usize)> {
        let index = self
            .pending
            .iter()
            .rposition(|item| matches!(item.action, Action::Handler { .. }))?;
        self.unwind(index + 1, vm, out, undo);
        let Action::Handler {
            depth, pc, source, ..
        } = self.pop()?.action
        else {
            unreachable!()
        };
        Some((depth, pc, source))
    }

    pub(super) fn unwind(
        &mut self,
        mark: usize,
        vm: &mut Runtime,
        out: &mut impl Write,
        undo: &mut ArrayConstraintUndo,
    ) {
        crate::stdlib::worker::stop_unwinding();
        while self.pending.len() > mark {
            let item = self.pop().unwrap();
            let mut source = item.module;
            let _ = item.invoke(true, self.depth, vm, &mut source, out, undo);
        }
    }

    pub fn leave(
        &mut self,
        count: usize,
        vm: &mut Runtime,
        active: &mut usize,
        out: &mut impl Write,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<()> {
        let mark = self.pending.len() - count;
        for _ in 0..count {
            let item = self.pop().expect("registered cleanup");
            if !item.on_error {
                let saved = *active;
                if let Err(error) = item.invoke(false, self.depth, vm, active, out, undo) {
                    // Keep the computed return value alive until this exit's
                    // remaining guards have run, even when one fails.
                    // A failed exit can still be caught inside this suffix.
                    let stop = self.pending[mark..]
                        .iter()
                        .rposition(|item| matches!(item.action, Action::Handler { .. }))
                        .map_or(mark, |i| mark + i + 1);
                    self.unwind(stop, vm, out, undo);
                    return Err(error);
                }
                *active = saved;
            }
        }
        Ok(())
    }
}

impl Pending {
    fn invoke(
        self,
        failing: bool,
        depth: usize,
        vm: &mut Runtime,
        active: &mut usize,
        out: &mut impl Write,
        undo: &mut ArrayConstraintUndo,
    ) -> Result<()> {
        *active = self.module;
        let action = match self.action {
            Action::Group(at, mut group) => {
                return group.finish(failing).map_err(|message| at.error(message));
            }
            Action::Handler { .. } => return Ok(()),
            Action::Call(code) => code,
        };
        let (at, op) = &action[0];
        if matches!(op, Op::Print(_)) {
            return print(self.arguments, *at, out);
        }
        // Ordinary calls still use the iterative interpreter. Bound the
        // additional interpreter entries from nested cleanup functions.
        if depth >= 16 {
            return Err(at.error("cleanup depth exceeded"));
        }
        Execution {
            stack: self.arguments,
            depth: depth + 1,
            ..Execution::default()
        }
        .run(vm, self.module, &action, active, out, undo)
    }
}

pub(super) fn print(
    values: impl IntoIterator<Item = Value>,
    at: Pos,
    out: &mut impl Write,
) -> Result<()> {
    let fields = values
        .into_iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>();
    writeln!(out, "{}", fields.join(" ")).map_err(|e| at.error(e.to_string()))
}

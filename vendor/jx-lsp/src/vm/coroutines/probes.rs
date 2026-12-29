//! Test-only experiments, not an alternative policy for `--isolated`.
//! The only allowed caller is the synthetic zero-argument entry wrapper.
use super::*;
use crate::module::tests::Fixture;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

mod readiness;

enum Scalar {
    Int(i32),
    Bool(bool),
}

// No Value, frame pointer or namespace index crosses a thread boundary. The
// immutable source snapshot is also the identity of the code we resume in.
struct Suspended<'a> {
    file: &'a FileSource,
    pc: usize,
    stack: Vec<Scalar>,
}

struct Worker<'a> {
    file: &'a FileSource,
    vm: Vm,
    wrapper: Code,
    output: Vec<u8>,
}

impl<'a> Worker<'a> {
    fn new(file: &'a FileSource) -> Self {
        let graph = file.coroutine_graph().unwrap();
        let wrapper = entry_calls(&graph, &["work".into()])
            .unwrap()
            .pop()
            .unwrap();
        assert!(matches!(
            graph.modules[0].body.as_slice(),
            [Stmt {
                kind: Statement::Function(..),
                ..
            }]
        ));
        let mut vm = Vm::default();
        vm.execute_graph(graph, false, &mut Vec::new()).unwrap();
        Self {
            file,
            vm,
            wrapper,
            output: Vec::new(),
        }
    }

    fn step(
        &mut self,
        previous: Option<Suspended<'a>>,
    ) -> std::result::Result<Option<Suspended<'a>>, &'static str> {
        let module = self.vm.modules.len() - 1;
        let ns = &self.vm.modules[module];
        let body = &ns.bodies[ns.functions["work"]];
        let mut execution = cleanup::Execution::default();
        let mut frames = Frames::new(module, &self.wrapper, true);
        if let Some(state) = previous {
            if !std::ptr::eq(state.file, self.file) {
                return Err("different snapshot");
            }
            frames.frame.pc = 1; // discard the return value, do not call work again
            frames.callers.push(frames.frame);
            frames.frame = Frame {
                code: &body.code,
                pc: state.pc,
                result: &body.result,
                module,
                source: module,
                base: 0,
                cursor_base: 0,
                deferred_return: None,
            };
            execution.stack = state
                .stack
                .into_iter()
                .map(|v| match v {
                    Scalar::Int(n) => Value::Int(n),
                    Scalar::Bool(b) => Value::Bool(b),
                })
                .collect();
        }
        let mut undo = ArrayConstraintUndo::new(self.vm.next_run);
        let mut runtime = Runtime {
            running_tasks: true,
            modules: &self.vm.modules,
            methods: &self.vm.methods,
            globals: &mut self.vm.globals,
            next_run: self.vm.next_run + 1,
        };
        let mut active = module;
        let pause = runtime
            .resume(
                frames,
                &mut active,
                &mut self.output,
                &mut undo,
                &mut execution,
            )
            .unwrap();
        let Some(pause) = pause else { return Ok(None) };
        let frame = pause.frames.frame;
        let stack: Option<Vec<_>> = execution
            .stack
            .iter()
            .map(|v| match v {
                Value::Int(n) => Some(Scalar::Int(*n)),
                Value::Bool(b) => Some(Scalar::Bool(*b)),
                _ => None,
            })
            .collect();
        if let Some(stack) = stack
            && matches!(pause.request, Request::Yield)
            && execution.only_stack()
            && matches!(pause.frames.callers.as_slice(), [caller] if std::ptr::eq(caller.code, &self.wrapper) && caller.pc == 1)
            && std::ptr::eq(frame.code, &body.code)
            && frame.result == &body.result
            && frame.module == module
            && frame.source == module
            && frame.base == 0
            && frame.cursor_base == 0
            && frame.deferred_return.is_none()
        {
            return Ok(Some(Suspended {
                file: self.file,
                pc: frame.pc,
                stack,
            }));
        }
        // Rejected state remains on its owner, including user cleanup.
        execution.unwind(0, &mut runtime, &mut self.output, &mut undo);
        Err("pinned")
    }
}

#[test]
fn suspended_scalar_frame_moves_between_live_vms() {
    let dir = Fixture::new();
    let path = dir.write(
        "task.jx",
        r#"
fn work() {
    let x = 0
    let odd = false
    while x < 128 {
        x += 1
        odd = !odd
        print(x)
        yieldNow()
        if !odd { print(0) }
    }
    return x
}"#,
    );
    let file = &FileSource::open(&path).unwrap();
    let mut left = Worker::new(file);
    let (tx, rx) = mpsc::sync_channel(0);
    let (back, next) = mpsc::sync_channel(0);
    let timeout = Duration::from_secs(5);
    thread::scope(|s| {
        let right = s.spawn(move || {
            let mut right = Worker::new(file);
            for _ in 0..64 {
                let state = rx.recv_timeout(timeout).unwrap();
                back.send(right.step(Some(state)).unwrap().unwrap())
                    .unwrap();
            }
            (thread::current().id(), right.output)
        });
        let mut state = None;
        for _ in 0..64 {
            tx.send(left.step(state).unwrap().unwrap()).unwrap();
            state = Some(next.recv_timeout(timeout).unwrap());
        }
        assert!(left.step(state).unwrap().is_none());
        let (tid, output) = right.join().unwrap();
        assert_ne!(thread::current().id(), tid);
        let expected: String = (1..=64).map(|i| format!("{}\n", i * 2)).collect();
        assert_eq!(output, expected.as_bytes());
        let expected: String = (1..=64).map(|i| format!("{}\n0\n", i * 2 - 1)).collect();
        assert_eq!(left.output, expected.as_bytes());
    });
}

#[test]
fn stale_program_counter_cannot_resume_in_another_snapshot() {
    let dir = Fixture::new();
    let path = dir.write("task.jx", "fn work(){yieldNow(); print(1); return 0}");
    let file = FileSource::open(&path).unwrap();
    let suspended = Worker::new(&file).step(None).unwrap().unwrap();
    dir.write("task.jx", "fn work(){print(2); return 0}");
    let other = FileSource::open(&path).unwrap();
    let mut worker = Worker::new(&other);
    assert!(matches!(
        worker.step(Some(suspended)),
        Err("different snapshot")
    ));
    assert!(worker.output.is_empty());
}

#[test]
fn non_scalar_state_stays_local_and_unwinds_once() {
    let dir = Fixture::new();
    for (before, expected) in [
        ("let a = [1]", ""),
        ("defer print(7)", "7\n"),
        ("let t = \"abc\"", ""),
    ] {
        let path = dir.write(
            "task.jx",
            &format!("fn work() {{ {before}; yieldNow(); print(99); return 0 }}"),
        );
        let file = FileSource::open(&path).unwrap();
        let mut owner = Worker::new(&file);
        assert!(matches!(owner.step(None), Err("pinned")));
        assert_eq!(owner.output, expected.as_bytes());
    }
}

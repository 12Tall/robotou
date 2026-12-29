//! Opt-in, single-threaded VM task group. A suspension moves the entire
//! continuation back to the FIFO; no Rust stack, worker or borrowed pointer
//! is captured. Each task keeps its own value stack and pending cleanups.
mod events;
mod isolated;
#[cfg(all(test, target_os = "linux"))]
mod probes;
use super::*;
use crate::module::FileSource;
use events::{Events, Operation};
use std::collections::VecDeque;

pub(super) struct Frames<'a> {
    pub frame: Frame<'a>,
    pub callers: Vec<Frame<'a>>,
    pub cooperative: bool,
}
impl<'a> Frames<'a> {
    pub fn new(module: usize, code: &'a Code, cooperative: bool) -> Self {
        Self {
            frame: Frame {
                code,
                module,
                source: module,
                pc: 0,
                base: 0,
                cursor_base: 0,
                result: &Type::Dynamic,
                deferred_return: None,
            },
            callers: Vec::new(),
            cooperative,
        }
    }
}

pub(super) enum Request {
    Yield,
    Wait(usize),
    Event(Operation, u32),
}
impl Request {
    pub(super) fn network(job: crate::stdlib::net::Transfer) -> Self {
        let ms = job.ms;
        Self::Event(Operation::Network(job), ms)
    }
}
pub(super) struct Pause<'a> {
    pub frames: Frames<'a>,
    pub request: Request,
    pub pos: Pos,
}

/// The argument count of a function that only --coroutines provides.
pub(super) fn arity(name: &str) -> Option<usize> {
    Some(match name {
        "yieldNow" | "cancelTasks" => 0,
        "awaitTask" | "sleepMs" | "awaitStdinByte" => 1,
        "awaitStdoutByte" => 2,
        _ => return None,
    })
}

pub(super) fn request(
    site: &CallSite,
    stack: &mut Vec<Value>,
    pos: Pos,
) -> Result<Option<Request>> {
    let name = site.name.as_str();
    let Some(arity) = arity(name) else {
        return Ok(None);
    };
    if site.named.is_some() || site.argc != arity {
        return Err(pos.error(format!("invalid arguments to {name}")));
    }
    let request = match name {
        "yieldNow" => Request::Yield,
        "awaitTask" => {
            let Some(Value::Int(index)) = stack.pop() else {
                return Err(pos.error("awaitTask requires an i32 index"));
            };
            Request::Wait(usize::try_from(index).map_err(|_| pos.error("invalid coroutine index"))?)
        }
        "sleepMs" | "awaitStdinByte" | "awaitStdoutByte" => {
            let Some(Value::Int(ms @ 0..)) = stack.pop() else {
                return Err(pos.error(format!("{name} requires a nonnegative i32 duration")));
            };
            let op = match name {
                "sleepMs" => Operation::Sleep,
                "awaitStdinByte" => Operation::Read,
                _ => {
                    let Some(Value::Int(byte @ 0..=255)) = stack.pop() else {
                        return Err(pos.error("awaitStdoutByte requires an i32 byte in 0..255"));
                    };
                    Operation::Write(byte as u8)
                }
            };
            // The event loop supplies the result when it queues this task.
            return Ok(Some(Request::Event(op, ms as u32)));
        }
        _ => return Err(pos.error("coroutine group cancelled")),
    };
    // The call has already advanced PC. On resume this is its return value.
    stack.push(Value::Bool(true));
    Ok(Some(request))
}

struct Task<'a> {
    frames: Option<Frames<'a>>,
    execution: cleanup::Execution,
}

fn check_wait(id: usize, target: usize, waiting: &[Option<usize>], pos: Pos) -> Result<()> {
    if target >= waiting.len() {
        return Err(pos.error("invalid coroutine index"));
    }
    let mut cursor = target;
    let mut chain = vec![id];
    loop {
        chain.push(cursor);
        if cursor == id {
            return Err(pos.error(format!("coroutine dependency deadlock: {chain:?}")));
        }
        let Some(next) = waiting[cursor] else {
            return Ok(());
        };
        cursor = next;
    }
}

fn schedule(
    vm: &mut Runtime,
    module: usize,
    entries: &[Code],
    out: &mut impl Write,
    undo: &mut ArrayConstraintUndo,
) -> Result<()> {
    let mut tasks: Vec<_> = entries
        .iter()
        .map(|entry| Task {
            frames: Some(Frames::new(module, entry, true)),
            execution: cleanup::Execution::default(),
        })
        .collect();
    let mut ready: VecDeque<_> = (0..tasks.len()).collect();
    let mut waiters = vec![Vec::<usize>::new(); tasks.len()];
    let mut waiting = vec![None; tasks.len()];
    let mut run = || -> Result<()> {
        let mut events = Events::default();
        loop {
            events.drive(&mut tasks, &mut ready, undo)?;
            let Some(id) = ready.pop_front() else {
                break;
            };
            let task = &mut tasks[id];
            let frames = task.frames.take().expect("one ready entry per task");
            let mut active = frames.frame.source;
            match vm.resume(frames, &mut active, out, undo, &mut task.execution)? {
                None => {
                    // A finished task never re-enters the queue. Waiters registered
                    // after this point see the finished state directly.
                    for waiter in waiters[id].drain(..) {
                        waiting[waiter] = None;
                        ready.push_back(waiter);
                    }
                }
                Some(Pause {
                    frames,
                    request,
                    pos,
                }) => {
                    task.frames = Some(frames);
                    match request {
                        Request::Yield => ready.push_back(id),
                        Request::Event(op, ms) => events.register(id, pos, op, ms),
                        Request::Wait(target) => {
                            check_wait(id, target, &waiting, pos)?;
                            if tasks[target].frames.is_none() {
                                ready.push_back(id);
                                continue;
                            }
                            waiting[id] = Some(target);
                            waiters[target].push(id);
                        }
                    }
                }
            }
        }
        debug_assert!(tasks.iter().all(|task| task.frames.is_none()));
        Ok(())
    };
    let result = run();
    if result.is_err() {
        // Stop dispatch before invoking user cleanup. Its errors cannot replace
        // the first failure or resume a task already removed from the queue.
        for task in tasks.iter_mut().rev() {
            task.execution.unwind(0, vm, out, undo);
        }
    }
    result
}

fn entry_calls(graph: &ModuleGraph, names: &[String]) -> ModuleResult<Vec<Code>> {
    let entry = graph.modules.last().expect("entry module");
    let error = |message: &str| ModuleError::at_start(&entry.source, message);
    if !(1..=1024).contains(&names.len()) {
        return Err(error("expected 1 to 1024 coroutine entry names"));
    }
    let mut entries = Vec::new();
    for name in names {
        let Some(stmt) = entry.body.iter().find(|s| {
            matches!(&s.kind, Statement::Function(n, p, _, _) if n == name && p.is_empty() && !n.starts_with('#'))
        }) else {
            return Err(error(&format!("expected a zero-argument coroutine function '{name}'")));
        };
        let call = CallSite {
            spread: false,
            name: name.clone(),
            argc: 0,
            named: None,
            tail: false,
            target: None,
            literals: 0,
        };
        entries.push(vec![
            (stmt.pos, Op::Call(Box::new(call))),
            (stmt.pos, Op::Discard),
        ]);
    }
    Ok(entries)
}

impl Vm {
    pub fn run_coroutines(path: &Path, names: &[String], out: &mut impl Write) -> ModuleResult<()> {
        let graph = FileSource::open(path)?.task_graph(true)?;
        let entries = entry_calls(&graph, names)?;
        let mut vm = Self::default();
        vm.execute_graph(graph, false, out)?;
        let module = vm.modules.len() - 1;
        let mut undo = ArrayConstraintUndo::new(vm.next_run);
        let mut runtime = Runtime {
            running_tasks: true,
            modules: &vm.modules,
            methods: &vm.methods,
            globals: &mut vm.globals,
            next_run: vm.next_run + 1,
        };
        schedule(&mut runtime, module, &entries, out, &mut undo)
            .map_err(|e| ModuleError::runtime(&vm.modules[module].source, e))
    }
}

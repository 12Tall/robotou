//! Experimental isolated task group. A worker parses one immutable file snapshot
//! into a private VM. Only entry indices can be stolen, never live continuations.
use super::*;
use std::sync::{Condvar, Mutex};
use std::thread;

#[cfg(test)]
mod tests;

#[derive(Default)]
struct Queue {
    fresh: VecDeque<usize>,
    pinned: VecDeque<usize>,
}

struct State {
    queues: Vec<Queue>,
    starting: usize,
    remaining: usize,
    owner: Vec<Option<usize>>,
    done: Vec<bool>,
    waiting: Vec<Option<usize>>,
    waiters: Vec<Vec<usize>>,
    failure: Option<ModuleError>,
    steals: usize,
    allow_stealing: bool,
}

impl State {
    fn new(count: usize, workers: usize, allow_stealing: bool) -> Self {
        let mut queues: Vec<_> = (0..workers).map(|_| Queue::default()).collect();
        for id in 0..count {
            queues[id % workers].fresh.push_back(id);
        }
        Self {
            queues,
            starting: workers,
            remaining: count,
            owner: vec![None; count],
            done: vec![false; count],
            waiting: vec![None; count],
            waiters: vec![Vec::new(); count],
            failure: None,
            steals: 0,
            allow_stealing,
        }
    }

    // The same lock protects cancellation, dequeue and the unique start claim.
    fn claim(&mut self, worker: usize) -> Option<usize> {
        let id = if let Some(id) = self.queues[worker].fresh.pop_front() {
            id
        } else if let Some(id) = self.queues[worker].pinned.pop_front() {
            debug_assert_eq!(self.owner[id], Some(worker));
            return Some(id);
        } else if self.allow_stealing {
            let id = self.queues.iter_mut().find_map(|q| q.fresh.pop_back())?;
            self.steals += 1;
            id
        } else {
            return None;
        };
        debug_assert!(self.owner[id].is_none());
        self.owner[id] = Some(worker);
        Some(id)
    }

    fn wake(&mut self, id: usize) {
        self.waiting[id] = None;
        let owner = self.owner[id].expect("only started tasks can resume");
        self.queues[owner].pinned.push_back(id);
    }

    // Registration and completion are serialized so no wakeup can be lost.
    fn report(&mut self, id: usize, pause: Option<(Request, Pos)>) -> Result<()> {
        match pause {
            Some((Request::Yield, _)) => self.wake(id),
            Some((Request::Event(..), pos)) => {
                return Err(pos.error("event waits require --coroutines"));
            }
            Some((Request::Wait(target), pos)) => {
                check_wait(id, target, &self.waiting, pos)?;
                if self.done[target] {
                    self.wake(id);
                } else {
                    self.waiting[id] = Some(target);
                    self.waiters[target].push(id);
                }
            }
            None => {
                self.done[id] = true;
                self.remaining -= 1;
                for waiter in std::mem::take(&mut self.waiters[id]) {
                    self.wake(waiter);
                }
            }
        }
        Ok(())
    }
}

struct Pool {
    state: Mutex<State>,
    changed: Condvar,
}

impl Pool {
    fn fail(&self, error: ModuleError) {
        self.state.lock().unwrap().failure.get_or_insert(error);
        self.changed.notify_all();
    }

    fn next(&self, worker: usize) -> Option<usize> {
        let mut state = self.state.lock().unwrap();
        while state.remaining != 0 && state.failure.is_none() {
            if state.starting == 0
                && let Some(id) = state.claim(worker)
            {
                return Some(id);
            }
            state = self.changed.wait(state).unwrap();
        }
        None
    }

    fn worker(
        &self,
        worker: usize,
        file: &FileSource,
        names: &[String],
        out: &mut impl Write,
    ) -> ModuleResult<()> {
        let graph = file.coroutine_graph()?;
        let entries = entry_calls(&graph, names)?;
        let entry = &graph.modules[0];
        for stmt in &entry.body {
            if !matches!(stmt.kind, Statement::Function(..)) {
                return Err(ModuleError::new(
                    &entry.source,
                    stmt.pos
                        .error("isolated tasks require a functions-only module"),
                ));
            }
        }
        let mut vm = Vm::default();
        vm.execute_graph(graph, false, out)?;
        let module = vm.modules.len() - 1;
        let ns = &vm.modules[module];
        for f in &ns.bodies {
            validate(ns, &f.code).map_err(|e| ModuleError::new(&ns.source, e))?;
        }
        let mut undo = ArrayConstraintUndo::new(vm.next_run);
        let mut runtime = Runtime {
            running_tasks: true,
            modules: &vm.modules,
            methods: &vm.methods,
            globals: &mut vm.globals,
            next_run: vm.next_run + 1,
        };
        // No user entry runs until all OS threads and all VMs are ready. An
        // error during creation releases those already waiting at the gate.
        self.state.lock().unwrap().starting -= 1;
        self.changed.notify_all();
        let mut local = HashMap::new();
        while let Some(id) = self.next(worker) {
            let task = local.entry(id).or_insert_with(|| Task {
                frames: Some(Frames::new(module, &entries[id], true)),
                execution: cleanup::Execution::default(),
            });
            let mut active = module;
            let result = runtime.resume(
                task.frames.take().unwrap(),
                &mut active,
                out,
                &mut undo,
                &mut task.execution,
            );
            let event = match result {
                Ok(Some(pause)) => {
                    task.frames = Some(pause.frames);
                    Ok(Some((pause.request, pause.pos)))
                }
                Ok(None) => {
                    local.remove(&id);
                    Ok(None)
                }
                Err(e) => Err(e),
            };
            let mut state = self.state.lock().unwrap();
            if state.failure.is_none()
                && let Err(e) = event.and_then(|pause| state.report(id, pause))
            {
                state.failure = Some(ModuleError::runtime(&ns.source, e));
            }
            self.changed.notify_all();
        }
        // No VM code, output or cleanup runs under the scheduler lock.
        for id in (0..names.len()).rev() {
            if let Some(mut task) = local.remove(&id) {
                task.execution.unwind(0, &mut runtime, out, &mut undo);
            }
        }
        Ok(())
    }
}

fn validate(ns: &Namespace, code: &Code) -> Result<()> {
    for (pos, op) in code {
        match op {
            Op::Defer { action, .. } => validate(ns, action)?,
            Op::Call(site) => {
                if let Some(&slot) = ns.functions.get(&site.name) {
                    let f = &ns.bodies[slot];
                    if let Some(named) = &site.named {
                        named.bind(site, f, *pos)?;
                    } else {
                        f.entry(&site.name, site.argc, *pos)?;
                    }
                } else {
                    let expected = match site.name.as_str() {
                        "yieldNow" | "cancelTasks" => 0,
                        "awaitTask" | "String" | "#String" => 1,
                        _ => {
                            return Err(
                                pos.error(format!("unsupported isolated call '{}'", site.name))
                            );
                        }
                    };
                    if site.argc != expected || site.named.is_some() {
                        return Err(pos.error(format!("invalid arguments to {}", site.name)));
                    }
                }
            }
            Op::Global(_)
            | Op::GlobalSlot(..)
            | Op::SetGlobal(_)
            | Op::SetGlobalSlot(_)
            | Op::Builtin(..)
            | Op::EnterGroup(_)
            | Op::MethodCall(_) => {
                return Err(
                    pos.error("isolated tasks cannot access globals, methods or parallel groups")
                );
            }
            _ => (),
        }
    }
    Ok(())
}

impl Vm {
    pub fn run_isolated(path: &Path, names: &[String], workers: usize) -> ModuleResult<usize> {
        let source = path.display().to_string();
        if !(1..=32).contains(&workers) {
            return Err(ModuleError::at_start(
                &source,
                "expected 1 to 32 isolated workers",
            ));
        }
        if !(1..=1024).contains(&names.len()) {
            return Err(ModuleError::at_start(
                &source,
                "expected 1 to 1024 coroutine entry names",
            ));
        }
        let file = FileSource::open(path)?;
        let pool = Pool {
            state: Mutex::new(State::new(names.len(), workers, true)),
            changed: Condvar::new(),
        };
        thread::scope(|scope| {
            let (file, pool) = (&file, &pool);
            for worker in 0..workers {
                let spawned = thread::Builder::new()
                    .stack_size(8 * 1024 * 1024)
                    .spawn_scoped(scope, move || {
                        let result = std::panic::catch_unwind(|| {
                            pool.worker(worker, file, names, &mut std::io::stdout())
                        });
                        match result {
                            Ok(Ok(())) => (),
                            Ok(Err(e)) => pool.fail(e),
                            Err(_) => pool.fail(ModuleError::at_start(
                                "<worker>",
                                "isolated worker panicked",
                            )),
                        }
                    });
                if let Err(e) = spawned {
                    pool.fail(ModuleError::at_start(
                        &source,
                        format!("cannot start isolated worker: {e}"),
                    ));
                    break;
                }
            }
        });
        let state = pool.state.into_inner().unwrap();
        if let Some(e) = state.failure {
            return Err(e);
        }
        debug_assert_eq!(state.remaining, 0);
        Ok(state.steals)
    }
}

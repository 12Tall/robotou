//! Bounded, group-local dependencies between real workers. Only the parent
//! edits the open batch. Worker IDs are never reused within a group.
use super::scheduling::Event;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

struct Rule {
    targets: [usize; 2], // a single dependency repeats the same target
    either: bool,
    site: String,
}

impl Rule {
    fn ready(&self, mut done: impl FnMut(usize) -> bool) -> bool {
        let [a, b] = self.targets;
        if self.either {
            done(a) || done(b)
        } else {
            done(a) && done(b)
        }
    }
}

struct Gate {
    open_batch: bool,
    large: bool,
    // Conservative: a stopped or already satisfied follower can leave this
    // set. False proves that committing this gate cannot unblock a lane.
    has_followers: bool,
    rule: Option<Rule>,
}

#[derive(Default)]
pub(super) struct Waits {
    // Absence denotes a terminal commit, not a join. No job, thread handle,
    // user buffer or borrowed memory is retained by a dependency.
    live: BTreeMap<usize, Gate>,
    pub changed: Arc<Event>,
}

impl Waits {
    pub fn insert(&mut self, id: usize, large: bool) {
        self.live.insert(
            id,
            Gate {
                open_batch: true,
                large,
                has_followers: false,
                rule: None,
            },
        );
    }

    pub fn draft(&self, id: usize) -> bool {
        self.live.get(&id).is_some_and(|g| g.open_batch)
    }

    pub fn release(&mut self) -> bool {
        let mut released = false;
        for gate in self.live.values_mut() {
            released |= std::mem::take(&mut gate.open_batch);
        }
        if released {
            self.changed.notify_all();
        }
        released
    }

    pub fn ready(&self, id: usize) -> bool {
        let gate = &self.live[&id];
        !gate.open_batch
            && gate
                .rule
                .as_ref()
                .is_none_or(|r| r.ready(|dep| !self.live.contains_key(&dep)))
    }

    // Includes running frames, which are absent from the scheduler queue.
    pub fn ready_large(&self) -> usize {
        self.live
            .iter()
            .filter(|(id, gate)| gate.large && self.ready(**id))
            .count()
    }

    pub fn stop(&mut self, id: usize) {
        // A stopped worker has an independent path to commit even before
        // it wakes. Its dependents still wait for that actual commit.
        if let Some(gate) = self.live.get_mut(&id) {
            gate.open_batch = false;
            gate.large = false;
            gate.rule = None;
            self.changed.notify_all();
        }
    }

    // Return whether the scheduler needs to re-evaluate parallelism.
    pub fn commit(&mut self, id: usize) -> bool {
        let wake = self.live.remove(&id).is_some_and(|gate| gate.has_followers);
        if wake {
            self.changed.notify_all();
        }
        wake
    }

    pub fn register(
        &mut self,
        id: usize,
        targets: [usize; 2],
        either: bool,
        site: &str,
    ) -> Result<bool, String> {
        if !self.draft(id) || !targets.iter().all(|&t| self.draft(t)) {
            return Err("dependencies require workers in the same open plan".into());
        }
        let gate = self.live.get_mut(&id).unwrap();
        if gate.rule.is_some() {
            return Err("worker already has a dependency rule".into());
        }
        gate.rule = Some(Rule {
            targets,
            either,
            site: site.into(),
        });
        if let Some(error) = self.deadlock(id) {
            self.live.get_mut(&id).unwrap().rule = None;
            return Err(error);
        }
        for target in targets {
            self.live.get_mut(&target).unwrap().has_followers = true;
        }
        Ok(true)
    }

    // Least fixed point of possible completion after release, not simple
    // reachability. At most 16 nodes. A -> (B or C), B -> A is fine until
    // C also becomes blocked. Deadlines/aborts never satisfy a plan rule.
    fn deadlock(&self, root: usize) -> Option<String> {
        let mut possible = BTreeSet::new();
        loop {
            let before = possible.len();
            for (&id, gate) in &self.live {
                if gate.open_batch
                    && gate
                        .rule
                        .as_ref()
                        .is_none_or(|r| r.ready(|t| !self.draft(t) || possible.contains(&t)))
                {
                    possible.insert(id);
                }
            }
            if possible.contains(&root) {
                return None;
            }
            if before == possible.len() {
                break;
            }
        }
        // The previous graph was viable. Trace only blocked alternatives
        // back to this registration, not an older cycle with an escape.
        let mut stack = vec![root];
        let mut parent = BTreeMap::new();
        while let Some(id) = stack.pop() {
            let rule = self.live[&id].rule.as_ref().unwrap();
            for dep in rule.targets {
                if dep == root {
                    let mut path = vec![id];
                    while *path.last().unwrap() != root {
                        path.push(parent[path.last().unwrap()]);
                    }
                    let mut message = String::from("task dependency deadlock: ");
                    for from in path.into_iter().rev() {
                        let site = &self.live[&from].rule.as_ref().unwrap().site;
                        message.push_str(&format!("#{from} at {site} -> "));
                    }
                    return Some(format!("{message}#{root}"));
                }
                if self.draft(dep) && !possible.contains(&dep) && !parent.contains_key(&dep) {
                    parent.insert(dep, id);
                    stack.push(dep);
                }
            }
        }
        unreachable!("only a new edge can close a previously viable plan")
    }
}

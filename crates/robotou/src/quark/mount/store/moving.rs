//! Multi-step renames. A single Skill command can change the parent
//! or the name. Check each step and undo confirmed steps in reverse order.
use super::*;

#[derive(Clone, Copy)]
struct Place<'a> {
    parent: &'a str,
    name: &'a str,
}

impl Cloud<'_> {
    fn step(&self, from: Place<'_>, to: Place<'_>, entry: &Entry) -> Result<Entry> {
        self.verify(from.parent, entry)?;
        let result = if from.parent == to.parent {
            self.apply(
                to.parent,
                to.name,
                Change::Rename(entry, to.name),
                entry.dir,
                entry.size,
            )
        } else if from.name == to.name {
            self.relocate(entry, to.parent)
        } else {
            return Err(Error::Protocol);
        };
        match result {
            Ok(next) => Ok(next),
            // A lost reply may follow a successful mutation. Do not submit it again.
            Err(error) => {
                if let Ok(Some(current)) = self.find(to.parent, to.name) {
                    if current.id == entry.id
                        && current.size == entry.size
                        && current.dir == entry.dir
                        && matches!(self.find(from.parent, from.name), Ok(None))
                    {
                        return Ok(current);
                    }
                }
                Err(error)
            }
        }
    }

    pub(super) fn transfer(
        &self,
        source: &str,
        entry: &Entry,
        target: &str,
        name: &str,
    ) -> Result<Entry> {
        let case_only = entry.name != name && entry.name.to_lowercase() == name.to_lowercase();
        if source == target && !case_only {
            return self.rename(source, entry, name);
        }
        if source != target && self.find(target, name)?.is_some() {
            return Err(Error::Changed);
        }
        let origin = Place {
            parent: source,
            name: &entry.name,
        };
        let end = Place {
            parent: target,
            name,
        };
        let mut path = vec![origin];
        let temporary;
        if entry.name != name {
            // Prefer moving first. If that name is in use, rename first. If
            // both names are occupied, use a checked, unique intermediate name.
            let original_name = entry.name.to_lowercase();
            if !case_only
                && !self
                    .drive
                    .browse(target, self.stop, self.end)?
                    .iter()
                    .any(|item| item.name.to_lowercase() == original_name)
            {
                path.push(Place {
                    parent: target,
                    name: &entry.name,
                });
            } else if !case_only && self.find(source, name)?.is_none() {
                path.push(Place {
                    parent: source,
                    name,
                });
            } else {
                let stamp = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_err(|_| Error::Local)?
                    .as_nanos();
                temporary = format!("robotou-move-{stamp}");
                // Quark may treat "file" and "FILE" as one directory entry.
                // A temporary sibling lets each step verify an unoccupied name.
                if self.find(source, &temporary)?.is_some()
                    || (source != target && self.find(target, &temporary)?.is_some())
                {
                    return Err(Error::Changed);
                }
                path.push(Place {
                    parent: source,
                    name: &temporary,
                });
                if source != target {
                    path.push(Place {
                        parent: target,
                        name: &temporary,
                    });
                }
            }
        }
        path.push(end);
        if self.stop.load(Ordering::Acquire) {
            return Err(Error::Interrupted);
        }
        let stable = Cloud {
            drive: self.drive,
            stop: &AtomicBool::new(false),
            end: Instant::now() + Duration::from_secs(180),
        };
        let mut current = entry.clone();
        for (index, pair) in path.windows(2).enumerate() {
            match stable.step(pair[0], pair[1], &current) {
                Ok(updated) => current = updated,
                Err(error) => {
                    let repair = Cloud {
                        drive: self.drive,
                        stop: stable.stop,
                        end: Instant::now() + Duration::from_secs(90),
                    };
                    for prior in path[..=index].windows(2).rev() {
                        current = repair
                            .step(prior[1], prior[0], &current)
                            .map_err(|_| Error::Write)?;
                    }
                    return Err(error);
                }
            }
        }
        Ok(current)
    }
}

impl Source {
    /// Validate against the client inventory even if the SSH helper sends a forged parent.
    pub(super) fn check_move(&self, moved: usize, new_parent: u32) -> Result<()> {
        let mut at = self.index(new_parent)?;
        let mut depth = 0;
        loop {
            if at == moved || !self.files[at].original.dir {
                return Err(Error::Protocol);
            }
            if at == 0 {
                break;
            }
            at = self.index(self.files[at].parent)?;
            depth += 1;
            if depth >= drive::MAX_DEPTH {
                return Err(Error::Limit);
            }
        }
        let mut pending = vec![(moved, depth + 1)];
        while let Some((i, level)) = pending.pop() {
            if level > drive::MAX_DEPTH {
                return Err(Error::Limit);
            }
            if self.files[i].original.dir {
                for (child, slot) in self.files.iter().enumerate().skip(1) {
                    if !slot.removed && slot.parent as usize == i + 1 {
                        pending.push((child, level + 1));
                    }
                }
            }
        }
        Ok(())
    }
}

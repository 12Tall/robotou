//! Both FUSE views share inode numbers. A view must refresh before changing
//! the namespace. A writer owns its inode until the last handle is released.
use super::{store::*, *};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Shared {
    generation: u64,
    seen: [u64; 2],
    writers: HashMap<u32, (usize, u32)>,
}

impl Shared {
    pub(super) fn change(
        &mut self,
        peer: usize,
        source: &mut Source,
        drive: &dyn Drive,
        stop: &AtomicBool,
        req: [u8; 16],
        payload: &[u8],
    ) -> Result<Vec<u8>> {
        let tag = u32::from_be_bytes(req[..4].try_into().unwrap());
        let op = tag >> 28;
        let ino = tag & MASK;
        let offset = u64::from_be_bytes(req[4..12].try_into().unwrap());
        if op == SYNC && ino == 1 && payload.is_empty() {
            self.seen[peer] = self.generation;
            if offset == self.generation {
                return Ok(Vec::new());
            }
            return source.snapshot(self.generation);
        }
        let busy = |id| {
            self.writers
                .get(&id)
                .is_some_and(|(owner, _)| *owner != peer)
        };
        if busy(ino) || (op == RENAME && busy(offset as u32)) {
            return Err(Error::Busy);
        }
        if matches!(op, CREATE | MKDIR | RENAME | UNLINK | RMDIR)
            && self.seen[peer] != self.generation
        {
            return Err(Error::Changed);
        }
        match op {
            ACQUIRE if payload.is_empty() && source.is_file(ino) => {
                let (_, count) = self.writers.entry(ino).or_insert((peer, 0));
                *count = count.checked_add(1).ok_or(Error::Limit)?;
                return Ok(Vec::new());
            }
            RELEASE if payload.is_empty() => {
                let (_, count) = self.writers.get_mut(&ino).ok_or(Error::Changed)?;
                *count -= 1;
                if *count == 0 {
                    self.writers.remove(&ino);
                }
                return Ok(Vec::new());
            }
            WRITE if !self.writers.contains_key(&ino) => return Err(Error::Changed),
            _ => (),
        }
        let result = source.mutate(drive, stop, req, payload)?;
        if op == CREATE {
            let new =
                u32::from_be_bytes(result.as_slice().try_into().map_err(|_| Error::Protocol)?);
            self.writers.insert(new, (peer, 1));
        }
        if op != COMMIT {
            self.generation += 1;
        }
        Ok(result)
    }
}

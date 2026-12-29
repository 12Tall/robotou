// Shared by the VM and generated Rust. Keep only the active ancestors and
// visited pairs, never an entire container's children or a recursive borrow.
use std::collections::HashSet;

pub const LIMIT: usize = 65_536;
pub const LIMIT_ERROR: &str = "deep comparison limit exceeded";

pub enum Pair {
    Leaf(bool),
    Branch {
        left: usize,
        right: usize,
        len: usize,
    },
}

pub trait DeepValue: Sized {
    fn pair(&self, other: &Self) -> Pair;
    fn child(&self, other: &Self, index: usize) -> Option<(Self, Self)>;
}

pub fn deep_equal<T: DeepValue>(left: T, right: T) -> Result<bool, &'static str> {
    let mut visited = HashSet::new();
    let mut parents = Vec::new();
    let mut current = (left, right);
    let mut remaining = LIMIT;
    loop {
        // Count the root and each requested child, even a memoization hit.
        remaining = remaining.checked_sub(1).ok_or(LIMIT_ERROR)?;
        let (a, b) = current;
        match a.pair(&b) {
            Pair::Leaf(false) => return Ok(false),
            Pair::Leaf(true) => {}
            Pair::Branch { left, right, len } => {
                if len != 0 && visited.insert((left, right)) {
                    parents.push((a, b, 0, len));
                }
            }
        }
        loop {
            let Some((a, b, index, len)) = parents.last_mut() else {
                return Ok(true);
            };
            if index == len {
                parents.pop();
                continue;
            }
            let Some(child) = a.child(b, *index) else {
                return Ok(false);
            };
            *index += 1;
            current = child;
            break;
        }
    }
}

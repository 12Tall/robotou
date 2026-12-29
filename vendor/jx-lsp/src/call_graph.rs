//! Whole-program graphs can be much deeper than the syntax tree.
//! Visit strongly connected components iteratively, callers before callees.
//! Each edge between distinct components points to a later visit.
pub(crate) fn visit_components(edges: &[Vec<usize>], mut visit: impl FnMut(Vec<usize>)) {
    let n = edges.len();
    let mut incoming = vec![Vec::new(); n];
    for (caller, targets) in edges.iter().enumerate() {
        for &callee in targets {
            incoming[callee].push(caller);
        }
    }
    // Kosaraju: finish order, then components on the reversed graph.
    let mut seen = vec![false; n];
    let mut order = Vec::with_capacity(n);
    let mut work = Vec::new();
    for start in 0..n {
        work.push((start, false));
        while let Some((i, leaving)) = work.pop() {
            if leaving {
                order.push(i);
            } else if !std::mem::replace(&mut seen[i], true) {
                work.push((i, true));
                work.extend(edges[i].iter().map(|&j| (j, false)));
            }
        }
    }
    for start in order.into_iter().rev() {
        if !seen[start] {
            continue;
        }
        let mut component = Vec::new();
        let mut pending = vec![start];
        while let Some(i) = pending.pop() {
            if std::mem::take(&mut seen[i]) {
                component.push(i);
                pending.extend(&incoming[i]);
            }
        }
        visit(component);
    }
}

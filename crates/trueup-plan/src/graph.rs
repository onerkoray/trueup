//! Dependency graphs: Tarjan SCC over tables, Kahn topological order over
//! rows of self-referencing tables.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Strongly connected components of a directed graph with nodes `0..n`,
/// returned in reverse topological order of the condensation (a component
/// appears before every component that points to it… i.e. sinks first).
pub fn tarjan_scc(n: usize, edges: &[(usize, usize)]) -> Vec<Vec<usize>> {
    let mut adj = vec![Vec::new(); n];
    for &(a, b) in edges {
        adj[a].push(b);
    }
    struct State {
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        next: usize,
        out: Vec<Vec<usize>>,
    }
    // Iterative Tarjan to stay safe on deep graphs.
    let mut st = State {
        index: vec![None; n],
        low: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        next: 0,
        out: Vec::new(),
    };
    for root in 0..n {
        if st.index[root].is_some() {
            continue;
        }
        let mut call: Vec<(usize, usize)> = vec![(root, 0)];
        while let Some(&mut (v, ref mut child)) = call.last_mut() {
            if *child == 0 && st.index[v].is_none() {
                st.index[v] = Some(st.next);
                st.low[v] = st.next;
                st.next += 1;
                st.stack.push(v);
                st.on_stack[v] = true;
            }
            if let Some(&w) = adj[v].get(*child) {
                *child += 1;
                match st.index[w] {
                    None => call.push((w, 0)),
                    Some(wi) if st.on_stack[w] => st.low[v] = st.low[v].min(wi),
                    Some(_) => {}
                }
                continue;
            }
            call.pop();
            if let Some(&(parent, _)) = call.last() {
                st.low[parent] = st.low[parent].min(st.low[v]);
            }
            if Some(st.low[v]) == st.index[v] {
                let mut comp = Vec::new();
                while let Some(w) = st.stack.pop() {
                    st.on_stack[w] = false;
                    comp.push(w);
                    if w == v {
                        break;
                    }
                }
                comp.sort_unstable();
                st.out.push(comp);
            }
        }
    }
    st.out
}

/// Orders nodes so that for every edge `child → parent`, `parent` comes
/// first. Nodes in the same component keep ascending order. Returns the
/// order and the components with more than one node (real cycles).
pub fn parents_first(n: usize, child_to_parent: &[(usize, usize)]) -> (Vec<usize>, Vec<Vec<usize>>) {
    let comps = tarjan_scc(n, child_to_parent);
    // Tarjan emits sinks first; with child→parent edges the sinks are the
    // parents, which is exactly the order we want.
    let cycles = comps.iter().filter(|c| c.len() > 1).cloned().collect();
    (comps.into_iter().flatten().collect(), cycles)
}

/// Kahn's algorithm over row indices. `deps[i]` lists rows that must come
/// before row `i`. Rows involved in a cycle are appended at the end in
/// their original order (the engine will then rely on deferred checks or
/// fail loudly). Stable: ties keep input order.
pub fn rows_parents_first(n: usize, deps: &[Vec<usize>]) -> (Vec<usize>, bool) {
    let mut indegree = vec![0usize; n];
    let mut dependents: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, ds) in deps.iter().enumerate() {
        let unique: BTreeSet<usize> = ds.iter().copied().filter(|&d| d != i).collect();
        indegree[i] = unique.len();
        for d in unique {
            dependents.entry(d).or_default().push(i);
        }
    }
    let mut queue: VecDeque<usize> = (0..n).filter(|&i| indegree[i] == 0).collect();
    let mut order = Vec::with_capacity(n);
    while let Some(i) = queue.pop_front() {
        order.push(i);
        if let Some(ds) = dependents.get(&i) {
            for &d in ds {
                indegree[d] -= 1;
                if indegree[d] == 0 {
                    queue.push_back(d);
                }
            }
        }
    }
    let cyclic = order.len() < n;
    if cyclic {
        let placed: BTreeSet<usize> = order.iter().copied().collect();
        order.extend((0..n).filter(|i| !placed.contains(i)));
    }
    (order, cyclic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parents_come_first() {
        // 0 orders → 1 customers → 2 regions; 3 order_items → 0
        let (order, cycles) = parents_first(4, &[(0, 1), (1, 2), (3, 0)]);
        assert!(cycles.is_empty());
        let pos = |x| order.iter().position(|&n| n == x).expect("present");
        assert!(pos(2) < pos(1) && pos(1) < pos(0) && pos(0) < pos(3));
    }

    #[test]
    fn finds_cycles() {
        let (_, cycles) = parents_first(3, &[(0, 1), (1, 0), (2, 0)]);
        assert_eq!(cycles, vec![vec![0, 1]]);
    }

    #[test]
    fn row_order_for_self_reference() {
        // row 0 manager=2, row 1 manager=0, row 2 no manager
        let (order, cyclic) = rows_parents_first(3, &[vec![2], vec![0], vec![]]);
        assert!(!cyclic);
        assert_eq!(order, vec![2, 0, 1]);
    }

    #[test]
    fn deep_chain_does_not_overflow() {
        let n = 200_000;
        let edges: Vec<(usize, usize)> = (1..n).map(|i| (i, i - 1)).collect();
        let (order, cycles) = parents_first(n, &edges);
        assert!(cycles.is_empty());
        assert_eq!(order[0], 0);
        assert_eq!(order[n - 1], n - 1);
    }
}

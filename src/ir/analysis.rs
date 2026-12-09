//! Shared CFG and dominator tree analysis utilities.
//!
//! These functions compute control flow graph (CFG) information and dominator
//! trees (Semi-NCA, see [`compute_dominators`]). They are used by mem2reg
//! for SSA construction and by optimization passes (e.g., GVN) that need
//! dominator information.
//!
//! Performance: The CFG is stored as a flat CSR (Compressed Sparse Row)
//! adjacency list (`FlatAdj`) instead of `Vec<Vec<usize>>`. This reduces
//! n+1 heap allocations to 2 per build_cfg call and improves cache locality,
//! which is critical since build_cfg is called per-function by GVN, LICM,
//! if_convert, and mem2reg.

use crate::common::fx_hash::{FxHashMap, FxHashSet};
use crate::ir::reexports::{BasicBlock, BlockId, Instruction, IrFunction, Terminator};

// ── Flat adjacency list (CSR format) ──────────────────────────────────────────

/// A flat adjacency list using Compressed Sparse Row (CSR) format.
///
/// Stores `n` variable-length rows in two flat arrays:
/// - `offsets[i]..offsets[i+1]` is the range of indices into `data` for row i
/// - `data[offsets[i]..offsets[i+1]]` contains the neighbors of node i
///
/// This uses exactly 2 heap allocations regardless of the number of rows,
/// compared to n+1 for `Vec<Vec<usize>>`. The flat layout also provides
/// better cache locality when iterating over adjacency lists.
pub struct FlatAdj {
    /// offsets[i] is the start index in `data` for row i.
    /// offsets[n] is the total number of entries (= data.len()).
    /// Length: n + 1
    offsets: Vec<u32>,
    /// Flat storage of all adjacency entries.
    data: Vec<u32>,
}

impl FlatAdj {
    /// Get the adjacency list (neighbors) of node `i` as a slice.
    #[inline]
    pub fn row(&self, i: usize) -> &[u32] {
        let start = self.offsets[i] as usize;
        let end = self.offsets[i + 1] as usize;
        &self.data[start..end]
    }

    /// Get the number of neighbors of node `i`.
    #[inline]
    pub fn len(&self, i: usize) -> usize {
        (self.offsets[i + 1] - self.offsets[i]) as usize
    }

    /// Build a FlatAdj from `Vec<Vec<usize>>` for tests.
    #[cfg(test)]
    pub fn from_vecs_usize(vecs: &[Vec<usize>]) -> Self {
        let n = vecs.len();
        let mut offsets = Vec::with_capacity(n + 1);
        let total: usize = vecs.iter().map(|v| v.len()).sum();
        let mut data = Vec::with_capacity(total);

        let mut offset = 0u32;
        for v in vecs {
            offsets.push(offset);
            for &val in v {
                data.push(val as u32);
            }
            offset += v.len() as u32;
        }
        offsets.push(offset);

        FlatAdj { offsets, data }
    }

    /// Build a FlatAdj from a Vec<Vec<u32>> (used in the construction phase).
    fn from_vecs(vecs: Vec<Vec<u32>>) -> Self {
        let n = vecs.len();
        let mut offsets = Vec::with_capacity(n + 1);
        let total: usize = vecs.iter().map(|v| v.len()).sum();
        let mut data = Vec::with_capacity(total);

        let mut offset = 0u32;
        for v in &vecs {
            offsets.push(offset);
            data.extend_from_slice(v);
            offset += v.len() as u32;
        }
        offsets.push(offset);

        FlatAdj { offsets, data }
    }
}

// ── Label map ─────────────────────────────────────────────────────────────────

/// Build a map from block label to block index.
pub fn build_label_map(func: &IrFunction) -> FxHashMap<BlockId, usize> {
    func.blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.label, i))
        .collect()
}

// ── CFG construction ──────────────────────────────────────────────────────────

/// Edges that can bypass the block's terminator, including edges to a label
/// also named by that terminator. Removing the explicit arm does not remove
/// the asm-goto edge, and facts specific to the arm do not hold on that edge.
pub(crate) fn asm_goto_successors(block: &BasicBlock) -> impl Iterator<Item = BlockId> + '_ {
    block
        .instructions
        .iter()
        .flat_map(|inst| match inst {
            Instruction::InlineAsm { goto_labels, .. } => goto_labels.as_slice(),
            _ => &[],
        })
        .map(|(_, label)| *label)
}

/// Build predecessor and successor lists from the function's CFG.
/// Returns (preds, succs) as flat adjacency lists (CSR format).
///
/// Uses only 4 heap allocations total (2 per FlatAdj) instead of 2*n+2 for
/// the old `Vec<Vec<usize>>` representation.
pub fn build_cfg(
    func: &IrFunction,
    label_to_idx: &FxHashMap<BlockId, usize>,
) -> (FlatAdj, FlatAdj) {
    let n = func.blocks.len();
    // Direct CSR construction.  The old `Vec<Vec<u32>>` staging allocated
    // two inner vectors per block (DHAT: 254k blocks / 10 MB per profiling
    // TU); blocks are visited in row order, so the successor matrix can be
    // appended straight into flat storage, and the predecessor matrix is a
    // counting-sort over the recorded edges.
    //
    // Semantics preserved exactly:
    // * successor rows are duplicate-free in source-arm order (the old code
    //   deduplicated every arm that could collide; scanning the open row is
    //   the same test),
    // * predecessor rows KEEP duplicates (a `CondBranch` with both arms on
    //   one label contributes that predecessor twice, exactly as before),
    //   in the same block-visit order.
    let mut succ_offsets: Vec<u32> = Vec::with_capacity(n + 1);
    succ_offsets.push(0);
    // Most blocks end in a plain or conditional branch: ~1.5 edges each.
    // Seeding the flat stores avoids most of the doubling reallocs.
    let mut succ_data: Vec<u32> = Vec::with_capacity(n * 2);
    let mut pred_counts: Vec<u32> = vec![0; n];
    // (source, target) of every resolved edge, in visit order.
    let mut edges: Vec<(u32, u32)> = Vec::with_capacity(n * 2);
    // Successor deduplication by EPOCH STAMP instead of a scan of the open
    // row.  `stamp[t] == i` means "block i already has target t in its
    // successor row"; block indices are visited in increasing order, so the
    // stamp is unambiguous and needs no clearing.  The previous
    // `succ_data[row_start..].contains(&t)` was O(row) per edge — quadratic
    // on a `Switch` with many distinct case blocks (gcc.c-torture's
    // limits-caselabels.c: 100k case labels → 100k-edge successor row →
    // measured n^1.86 compile scaling).  This is O(1) per edge with the
    // exact same successor-row semantics: duplicate-free, source-arm order.
    let mut succ_seen_stamp: Vec<u32> = vec![u32::MAX; n];

    for (i, block) in func.blocks.iter().enumerate() {
        let i32v = i as u32;
        let push_edge = |succ_data: &mut Vec<u32>,
                         edges: &mut Vec<(u32, u32)>,
                         pred_counts: &mut Vec<u32>,
                         succ_seen_stamp: &mut Vec<u32>,
                         t: usize| {
            let t32 = t as u32;
            if succ_seen_stamp[t] != i32v {
                succ_seen_stamp[t] = i32v;
                succ_data.push(t32);
            }
            edges.push((i32v, t32));
            pred_counts[t] += 1;
        };
        match &block.terminator {
            Terminator::Branch(label) => {
                if let Some(&t) = label_to_idx.get(label) {
                    push_edge(
                        &mut succ_data,
                        &mut edges,
                        &mut pred_counts,
                        &mut succ_seen_stamp,
                        t,
                    );
                }
            }
            Terminator::CondBranch {
                true_label,
                false_label,
                ..
            } => {
                if let Some(&t) = label_to_idx.get(true_label) {
                    push_edge(
                        &mut succ_data,
                        &mut edges,
                        &mut pred_counts,
                        &mut succ_seen_stamp,
                        t,
                    );
                }
                if let Some(&f) = label_to_idx.get(false_label) {
                    push_edge(
                        &mut succ_data,
                        &mut edges,
                        &mut pred_counts,
                        &mut succ_seen_stamp,
                        f,
                    );
                }
            }
            Terminator::IndirectBranch {
                possible_targets, ..
            } => {
                for label in possible_targets {
                    if let Some(&t) = label_to_idx.get(label) {
                        push_edge(
                            &mut succ_data,
                            &mut edges,
                            &mut pred_counts,
                            &mut succ_seen_stamp,
                            t,
                        );
                    }
                }
            }
            Terminator::Switch { cases, default, .. } => {
                if let Some(&d) = label_to_idx.get(default) {
                    push_edge(
                        &mut succ_data,
                        &mut edges,
                        &mut pred_counts,
                        &mut succ_seen_stamp,
                        d,
                    );
                }
                for (_, label) in cases {
                    if let Some(&t) = label_to_idx.get(label) {
                        push_edge(
                            &mut succ_data,
                            &mut edges,
                            &mut pred_counts,
                            &mut succ_seen_stamp,
                            t,
                        );
                    }
                }
            }
            Terminator::Return(_) | Terminator::Unreachable | Terminator::Trap => {}
        }
        // InlineAsm goto_labels are implicit control flow edges.
        for label in asm_goto_successors(block) {
            if let Some(&t) = label_to_idx.get(&label) {
                push_edge(
                    &mut succ_data,
                    &mut edges,
                    &mut pred_counts,
                    &mut succ_seen_stamp,
                    t,
                );
            }
        }
        succ_offsets.push(succ_data.len() as u32);
    }

    // Predecessors: prefix-sum the counts, then scatter the edges in their
    // recorded order (stable, so each row keeps the old push order).
    let mut pred_offsets: Vec<u32> = Vec::with_capacity(n + 1);
    pred_offsets.push(0);
    for t in 0..n {
        let prev = pred_offsets[t];
        pred_offsets.push(prev + pred_counts[t]);
    }
    let mut pred_data: Vec<u32> = vec![0; *pred_offsets.last().unwrap_or(&0) as usize];
    let mut cursor: Vec<u32> = pred_offsets[..n].to_vec();
    for &(src, t) in &edges {
        let c = &mut cursor[t as usize];
        pred_data[*c as usize] = src;
        *c += 1;
    }

    (
        FlatAdj {
            offsets: pred_offsets,
            data: pred_data,
        },
        FlatAdj {
            offsets: succ_offsets,
            data: succ_data,
        },
    )
}

// ── Reverse postorder ─────────────────────────────────────────────────────────

/// Compute reverse postorder traversal of the CFG.
pub fn compute_reverse_postorder(num_blocks: usize, succs: &FlatAdj) -> Vec<usize> {
    let mut visited = vec![false; num_blocks];
    let mut postorder = Vec::with_capacity(num_blocks);

    fn dfs(node: usize, succs: &FlatAdj, visited: &mut Vec<bool>, postorder: &mut Vec<usize>) {
        visited[node] = true;
        for &succ in succs.row(node) {
            let s = succ as usize;
            if !visited[s] {
                dfs(s, succs, visited, postorder);
            }
        }
        postorder.push(node);
    }

    if num_blocks > 0 {
        dfs(0, succs, &mut visited, &mut postorder);
    }

    postorder.reverse();
    postorder
}

// ── Dominator computation ─────────────────────────────────────────────────────

/// Compute immediate dominators.
/// Returns idom[i] = immediate dominator of block i (idom[0] = 0 for entry).
/// Uses usize::MAX as sentinel for undefined/unreachable blocks.
///
/// Algorithm: Semi-NCA (Lengauer-Tarjan semidominators with path
/// compression, then the nearest-common-ancestor pass of Georgiadis et al.;
/// the variant LLVM's `GenericDomTreeConstruction` uses).  O(E log V)
/// independent of CFG shape.  The iterative Cooper-Harvey-Kennedy scheme
/// this replaces is fast on typical CFGs but walks the dominator chain once
/// per predecessor of a join: a join with P predecessors at depth D costs
/// O(P * D) per sweep, and a long compare-and-branch chain whose exits all
/// meet at one label (gcc.c-torture/compile 20001226-1: 8192 branches, two
/// joins of 4096 predecessors each) made every dominator build quadratic.
/// Does block `a` dominate block `b`, walking the immediate-dominator chain?
///
/// The single monotone predicate every pass that rewrites *uses* needs: a value
/// defined in `a` is available at `b` exactly when `a` dominates `b`.  A pass
/// that redirects reads (and therefore moves values across blocks) must prove
/// this or refuse — "it happens to work because the consumer is forgiving" is
/// how `verify` check 8 came to exist.
///
/// Semantics match the IR verifier's dominance check:
///
/// * the entry block (index 0) dominates every *reachable* block, and
/// * `idom[0] == 0`, so the walk terminates at the root.
///
/// Unreachable blocks have no dominator relationship other than the reflexive
/// one, which is reported as `false` here — a caller that rewrites a use in an
/// unreachable block is rewriting dead code either way, and refusing is the
/// conservative answer.
pub fn dominates_idom(idom: &[usize], a: usize, b: usize) -> bool {
    if a >= idom.len() || b >= idom.len() {
        return false;
    }
    if a == b {
        return true;
    }
    if a == 0 {
        // The entry dominates every block whose idom chain reaches it.
        let mut cur = b;
        for _ in 0..=idom.len() {
            if cur == 0 {
                return true;
            }
            let next = idom[cur];
            if next == cur || next >= idom.len() {
                return false;
            }
            cur = next;
        }
        return false;
    }
    let mut cur = b;
    for _ in 0..=idom.len() {
        if cur == 0 {
            return false;
        }
        let next = idom[cur];
        if next == cur || next >= idom.len() {
            return false;
        }
        cur = next;
        if cur == a {
            return true;
        }
    }
    false
}

/// Constant-time dominance over an immediate-dominator array.
///
/// [`dominates_idom`] walks the idom chain of `b`: O(depth) per query. A chain
/// of sequential branches (a `main` of 378 compare-and-count `if`s) is hundreds
/// deep, and a pass that asks O(blocks) questions per loop then goes quadratic.
/// This numbers the reachable part of the dominator tree once, by DFS
/// enter/leave times, after which a query is two comparisons.
///
/// The answers are exactly those of [`dominates_idom`] for every pair of
/// indices, including unreachable blocks (no relation but the reflexive one)
/// and out-of-range indices (`false`); the randomized test checks that against
/// the chain walk. `idom[0]` must be `0`, as for [`dominates_idom`].
#[derive(Debug, Clone)]
pub struct DomTree {
    /// DFS time at which each block is entered; `UNREACHED` if the entry
    /// does not reach it.
    enter: Vec<u32>,
    /// DFS time at which each block is left (`enter < leave`, nested).
    leave: Vec<u32>,
}

const DOM_UNREACHED: u32 = u32::MAX;

impl DomTree {
    /// Number the dominator tree of `idom` (`idom.len()` blocks).
    pub fn new(idom: &[usize]) -> Self {
        let n = idom.len();
        let mut enter = vec![DOM_UNREACHED; n];
        let mut leave = vec![DOM_UNREACHED; n];
        if n == 0 {
            return Self { enter, leave };
        }
        debug_assert_eq!(idom[0], 0, "the entry must be its own dominator");
        // Children of every block in one compressed array: `kids[first[p]..
        // first[p + 1]]`. Each block has one parent, so the walk below
        // visits every block at most once even if `idom` were cyclic away
        // from the entry.
        let mut first = vec![0u32; n + 1];
        for (b, &p) in idom.iter().enumerate().skip(1) {
            if p < n && p != b {
                first[p + 1] += 1;
            }
        }
        for p in 0..n {
            first[p + 1] += first[p];
        }
        let mut fill = first.clone();
        let mut kids = vec![0u32; first[n] as usize];
        for (b, &p) in idom.iter().enumerate().skip(1) {
            if p < n && p != b {
                kids[fill[p] as usize] = b as u32;
                fill[p] += 1;
            }
        }
        let mut clock = 0u32;
        enter[0] = clock;
        clock += 1;
        // (block, next child position) for each block on the DFS path.
        let mut path: Vec<(u32, u32)> = vec![(0, first[0])];
        while let Some(&(v, next)) = path.last() {
            let v = v as usize;
            if next < first[v + 1] {
                if let Some(top) = path.last_mut() {
                    top.1 += 1;
                }
                let c = kids[next as usize] as usize;
                enter[c] = clock;
                clock += 1;
                path.push((c as u32, first[c]));
            } else {
                leave[v] = clock;
                clock += 1;
                path.pop();
            }
        }
        Self { enter, leave }
    }

    /// Whether block `a` dominates block `b` (reflexively).
    #[inline]
    pub fn dominates(&self, a: usize, b: usize) -> bool {
        let n = self.enter.len();
        if a >= n || b >= n {
            return false;
        }
        if a == b {
            return true;
        }
        let (ea, eb) = (self.enter[a], self.enter[b]);
        if ea == DOM_UNREACHED || eb == DOM_UNREACHED {
            return false;
        }
        // The DFS intervals nest, so `a` is an ancestor of `b` exactly when
        // `b`'s interval lies inside `a`'s.
        ea < eb && self.leave[b] < self.leave[a]
    }
}

/// Immediate dominators are unique, so the result is identical; the CHK
/// version is kept as the test oracle.
pub fn compute_dominators(num_blocks: usize, preds: &FlatAdj, succs: &FlatAdj) -> Vec<usize> {
    const UNDEF: usize = usize::MAX;
    const NONE: u32 = u32::MAX;
    let mut idom = vec![UNDEF; num_blocks];
    if num_blocks == 0 {
        return idom;
    }

    // Depth-first preorder from the entry (block 0), iteratively: CFG depth
    // reaches the tens of thousands on generated code.
    let mut pre = vec![NONE; num_blocks]; // block -> preorder number
    let mut vertex: Vec<usize> = Vec::with_capacity(num_blocks); // number -> block
    let mut parent: Vec<u32> = Vec::with_capacity(num_blocks); // number -> parent number
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)]; // (block, next succ index)
    pre[0] = 0;
    vertex.push(0);
    parent.push(0);
    while let Some(&mut (b, ref mut next)) = stack.last_mut() {
        let row = succs.row(b);
        if let Some(&s) = row.get(*next) {
            *next += 1;
            let s = s as usize;
            if pre[s] == NONE {
                pre[s] = vertex.len() as u32;
                parent.push(pre[b]);
                vertex.push(s);
                stack.push((s, 0));
            }
        } else {
            stack.pop();
        }
    }
    let n = vertex.len();

    // Semidominators in reverse preorder.  `ancestor`/`label` form the
    // link-eval forest over already-processed vertices; `eval` compresses
    // paths iteratively (the forest can be as deep as the CFG).
    let mut semi: Vec<u32> = (0..n as u32).collect();
    let mut label: Vec<u32> = (0..n as u32).collect();
    let mut ancestor: Vec<u32> = vec![NONE; n];
    let mut path: Vec<u32> = Vec::new();
    for w in (1..n).rev() {
        for &p in preds.row(vertex[w]) {
            let v = pre[p as usize];
            if v == NONE {
                continue; // unreachable predecessor
            }
            let u = if ancestor[v as usize] == NONE {
                v
            } else {
                // Compress the path from `v` to its forest root.
                path.clear();
                let mut x = v;
                while ancestor[ancestor[x as usize] as usize] != NONE {
                    path.push(x);
                    x = ancestor[x as usize];
                }
                for &x in path.iter().rev() {
                    let a = ancestor[x as usize] as usize;
                    if semi[label[a] as usize] < semi[label[x as usize] as usize] {
                        label[x as usize] = label[a];
                    }
                    ancestor[x as usize] = ancestor[a];
                }
                label[v as usize]
            };
            if semi[u as usize] < semi[w] {
                semi[w] = semi[u as usize];
            }
        }
        ancestor[w] = parent[w];
    }

    // NCA pass: the idom of `w` is the nearest ancestor of `parent[w]` in
    // the (already final) dominator tree whose number is at most semi[w].
    let mut idom_num: Vec<u32> = parent;
    for w in 1..n {
        let mut d = idom_num[w];
        while d > semi[w] {
            d = idom_num[d as usize];
        }
        idom_num[w] = d;
    }
    for (w, &b) in vertex.iter().enumerate() {
        idom[b] = vertex[idom_num[w] as usize];
    }
    idom
}

/// Cooper-Harvey-Kennedy iterative dominators: the former implementation,
/// kept as an independent oracle for [`compute_dominators`].
#[cfg(test)]
fn compute_dominators_chk(num_blocks: usize, preds: &FlatAdj, succs: &FlatAdj) -> Vec<usize> {
    fn intersect(
        mut finger1: usize,
        mut finger2: usize,
        idom: &[usize],
        rpo_number: &[usize],
    ) -> usize {
        while finger1 != finger2 {
            while rpo_number[finger1] > rpo_number[finger2] {
                finger1 = idom[finger1];
            }
            while rpo_number[finger2] > rpo_number[finger1] {
                finger2 = idom[finger2];
            }
        }
        finger1
    }
    const UNDEF: usize = usize::MAX;

    let rpo = compute_reverse_postorder(num_blocks, succs);
    let mut rpo_number = vec![UNDEF; num_blocks];
    for (order, &block) in rpo.iter().enumerate() {
        rpo_number[block] = order;
    }

    let mut idom = vec![UNDEF; num_blocks];
    if rpo.is_empty() {
        return idom;
    }
    idom[rpo[0]] = rpo[0]; // Entry dominates itself

    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo.iter().skip(1) {
            let mut new_idom = UNDEF;
            for &p in preds.row(b) {
                let p = p as usize;
                if idom[p] != UNDEF {
                    new_idom = p;
                    break;
                }
            }
            if new_idom == UNDEF {
                continue;
            }
            for &p in preds.row(b) {
                let p = p as usize;
                if p != new_idom && idom[p] != UNDEF {
                    new_idom = intersect(new_idom, p, &idom, &rpo_number);
                }
            }
            if idom[b] != new_idom {
                idom[b] = new_idom;
                changed = true;
            }
        }
    }
    idom
}

// ── Dominance frontiers ───────────────────────────────────────────────────────

/// Compute dominance frontiers for each block.
/// DF(b) = set of blocks where b's dominance ends (join points).
pub fn compute_dominance_frontiers(
    num_blocks: usize,
    preds: &FlatAdj,
    idom: &[usize],
) -> Vec<FxHashSet<usize>> {
    let mut df = vec![FxHashSet::default(); num_blocks];

    for b in 0..num_blocks {
        if preds.len(b) < 2 {
            continue;
        }
        for &p in preds.row(b) {
            let mut runner = p as usize;
            while runner != idom[b] && runner != usize::MAX {
                df[runner].insert(b);
                if runner == idom[runner] {
                    break;
                }
                runner = idom[runner];
            }
        }
    }

    df
}

// ── Dominator tree ────────────────────────────────────────────────────────────

/// Build dominator tree children lists from idom array.
/// children[b] lists block indices whose immediate dominator is b.
pub fn build_dom_tree_children(num_blocks: usize, idom: &[usize]) -> Vec<Vec<usize>> {
    let mut children = vec![Vec::new(); num_blocks];
    for b in 1..num_blocks {
        if idom[b] != usize::MAX && idom[b] != b {
            children[idom[b]].push(b);
        }
    }
    children
}

// ── Cached analysis bundle ──────────────────────────────────────────────────

/// Pre-computed CFG analysis results shared across multiple passes within
/// a single pipeline iteration.
///
/// GVN, LICM, and IVSR all need the same CFG, dominator, and loop analysis.
/// Since GVN does not modify the CFG (it only replaces instruction operands),
/// these results remain valid across all three passes. Computing them once
/// and sharing avoids redundant `build_cfg` + `compute_dominators` +
/// `find_natural_loops` calls per function per iteration.
pub struct CfgAnalysis {
    pub preds: FlatAdj,
    pub succs: FlatAdj,
    pub idom: Vec<usize>,
    pub dom_children: Vec<Vec<usize>>,
    pub num_blocks: usize,
}

impl CfgAnalysis {
    /// Build a complete CFG analysis bundle for a function.
    pub fn build(func: &IrFunction) -> Self {
        let num_blocks = func.blocks.len();
        let label_to_idx = build_label_map(func);
        let (preds, succs) = build_cfg(func, &label_to_idx);
        let idom = compute_dominators(num_blocks, &preds, &succs);
        let dom_children = build_dom_tree_children(num_blocks, &idom);
        CfgAnalysis {
            preds,
            succs,
            idom,
            dom_children,
            num_blocks,
        }
    }
}

/// High-performance dominance query engine.
///
/// Precomputes dominator tree discovery/finish timestamps (`tin` and `tout`)
/// in a single linear-time $O(V)$ pass, enabling arbitrary dominance queries
/// in **$O(1)$ time** (2 integer comparisons) instead of $O(\text{depth})$ `idom` chain walks.
#[derive(Clone, Debug)]
pub struct DominanceChecker {
    tin: Vec<u32>,
    tout: Vec<u32>,
}

impl DominanceChecker {
    /// Build a dominance checker from CFG block count and immediate dominators.
    ///
    /// Handles multiple disconnected components and arbitrary root markers (`idom[u] == u`
    /// or `idom[u] == usize::MAX`).
    pub fn new(num_blocks: usize, idom: &[usize]) -> Self {
        if num_blocks == 0 {
            return Self {
                tin: Vec::new(),
                tout: Vec::new(),
            };
        }

        // 1. Count children to build a contiguous adjacency array (0 per-node allocation)
        let mut child_counts = vec![0u32; num_blocks];
        let mut is_root = vec![false; num_blocks];

        for u in 0..num_blocks {
            if u < idom.len() {
                let p = idom[u];
                if p == u || p == usize::MAX || p >= num_blocks {
                    is_root[u] = true;
                } else {
                    child_counts[p] += 1;
                }
            } else {
                is_root[u] = true;
            }
        }

        // 2. Compute prefix sum offsets
        let mut offsets = vec![0u32; num_blocks + 1];
        for i in 0..num_blocks {
            offsets[i + 1] = offsets[i] + child_counts[i];
        }

        let total_edges = offsets[num_blocks] as usize;
        let mut child_storage = vec![0u32; total_edges];
        let mut current_offset = offsets.clone();

        for u in 0..num_blocks {
            if u < idom.len() {
                let p = idom[u];
                if !(p == u || p == usize::MAX || p >= num_blocks) {
                    let pos = current_offset[p] as usize;
                    child_storage[pos] = u as u32;
                    current_offset[p] += 1;
                }
            }
        }

        // 3. Non-recursive DFS timestamping
        let mut tin = vec![0u32; num_blocks];
        let mut tout = vec![0u32; num_blocks];
        let mut timer = 0u32;
        let mut stack = Vec::with_capacity(num_blocks);

        for root in 0..num_blocks {
            if is_root[root] && tin[root] == 0 {
                timer += 1;
                tin[root] = timer;
                let start = offsets[root] as usize;
                let end = offsets[root + 1] as usize;
                stack.push((root, start, end));

                while let Some(&mut (u, ref mut idx, end_idx)) = stack.last_mut() {
                    if *idx < end_idx {
                        let child = child_storage[*idx] as usize;
                        *idx += 1;
                        if tin[child] == 0 {
                            timer += 1;
                            tin[child] = timer;
                            let c_start = offsets[child] as usize;
                            let c_end = offsets[child + 1] as usize;
                            stack.push((child, c_start, c_end));
                        }
                    } else {
                        timer += 1;
                        tout[u] = timer;
                        stack.pop();
                    }
                }
            }
        }

        Self { tin, tout }
    }

    /// Returns `true` if block `a` dominates block `b` (reflexive: `a` dominates `a`).
    #[inline(always)]
    pub fn dominates(&self, a: usize, b: usize) -> bool {
        if a < self.tin.len() && b < self.tin.len() {
            self.tin[a] <= self.tin[b] && self.tout[a] >= self.tout[b]
        } else {
            false
        }
    }

    /// Returns `true` if block `a` strictly dominates block `b` (`a` dominates `b` and `a != b`).
    #[inline(always)]
    pub fn strictly_dominates(&self, a: usize, b: usize) -> bool {
        a != b && self.dominates(a, b)
    }
}

#[cfg(test)]
mod dominator_tests {
    use super::*;

    fn preds_of(succs: &[Vec<usize>]) -> Vec<Vec<usize>> {
        let mut preds = vec![Vec::new(); succs.len()];
        for (b, row) in succs.iter().enumerate() {
            for &s in row {
                preds[s].push(b);
            }
        }
        preds
    }

    fn both(succs: &[Vec<usize>]) -> (Vec<usize>, Vec<usize>) {
        let n = succs.len();
        let s = FlatAdj::from_vecs_usize(succs);
        let p = FlatAdj::from_vecs_usize(&preds_of(succs));
        (
            compute_dominators(n, &p, &s),
            compute_dominators_chk(n, &p, &s),
        )
    }

    #[test]
    fn textbook_shapes() {
        const U: usize = usize::MAX;
        // Diamond with an unreachable block 4 (which branches into the join).
        let (snca, chk) = both(&[vec![1, 2], vec![3], vec![3], vec![], vec![3]]);
        assert_eq!(snca, vec![0, 0, 0, 0, U]);
        assert_eq!(snca, chk);
        // Irreducible loop entered at both 1 and 2.
        let (snca, chk) = both(&[vec![1, 2], vec![2], vec![1, 3], vec![]]);
        assert_eq!(snca, vec![0, 0, 0, 2]);
        assert_eq!(snca, chk);
        // Self loop on the entry, duplicate edges.
        let (snca, chk) = both(&[vec![0, 1, 1], vec![]]);
        assert_eq!(snca, vec![0, 0]);
        assert_eq!(snca, chk);
        // Single block, and the empty CFG.
        assert_eq!(both(&[vec![]]).0, vec![0]);
        assert_eq!(both(&[]).0, Vec::<usize>::new());
    }

    /// The 20001226-1 shape: a chain of N two-way branches whose early
    /// exits all meet at two join blocks.  Also a depth test for the
    /// iterative DFS and path compression.
    #[test]
    fn long_branch_chain_with_shared_exits() {
        let n = 20_000;
        let (gt, lt, ret) = (n, n + 1, n + 2);
        let mut succs = vec![Vec::new(); n + 3];
        for (i, row) in succs.iter_mut().enumerate().take(n) {
            row.push(if i % 2 == 0 { gt } else { lt });
            row.push(if i + 1 < n { i + 1 } else { ret });
        }
        let s = FlatAdj::from_vecs_usize(&succs);
        let p = FlatAdj::from_vecs_usize(&preds_of(&succs));
        let idom = compute_dominators(n + 3, &p, &s);
        for (i, &d) in idom.iter().enumerate().take(n).skip(1) {
            assert_eq!(d, i - 1);
        }
        assert_eq!(idom[gt], 0);
        assert_eq!(idom[lt], 1);
        assert_eq!(idom[ret], n - 1);
    }

    /// Differential test against the CHK oracle on pseudo-random CFGs
    /// (reducible and irreducible, with unreachable blocks, self loops and
    /// duplicate edges).
    #[test]
    fn matches_cooper_harvey_kennedy_on_random_cfgs() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |m: usize| -> usize {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % m as u64) as usize
        };
        for _ in 0..2000 {
            let n = 1 + rnd(40);
            let mut succs = vec![Vec::new(); n];
            for (b, row) in succs.iter_mut().enumerate() {
                let k = rnd(4);
                for _ in 0..k {
                    // Bias toward forward edges so most blocks are reachable.
                    let t = if rnd(3) == 0 {
                        rnd(n)
                    } else {
                        (b + 1 + rnd(3)).min(n - 1)
                    };
                    row.push(t);
                }
            }
            let (snca, chk) = both(&succs);
            assert_eq!(snca, chk, "succs = {succs:?}");
        }
    }

    /// Ground truth that shares no code with either production algorithm: the
    /// textbook set equations `Dom(entry) = {entry}` and
    /// `Dom(n) = {n} ∪ ⋂ Dom(p)` over reachable predecessors, iterated to a
    /// fixed point. The immediate dominator of `n` is its strict dominator with
    /// the largest dominator set, because strict dominators form a chain.
    /// Unreachable blocks map to `usize::MAX`, the convention of `compute_dominators`.
    fn naive_idom(succs: &[Vec<usize>]) -> Vec<usize> {
        const UNREACHABLE: usize = usize::MAX;
        let n = succs.len();
        let preds = preds_of(succs);
        let mut reach = vec![false; n];
        let mut stack = vec![0usize];
        reach[0] = true;
        while let Some(b) = stack.pop() {
            for &s in &succs[b] {
                if !reach[s] {
                    reach[s] = true;
                    stack.push(s);
                }
            }
        }
        // dom[b][d] == true iff d dominates b.
        let mut dom = vec![vec![true; n]; n];
        for (row, &r) in dom.iter_mut().zip(&reach) {
            if !r {
                row.fill(false);
            }
        }
        dom[0].fill(false);
        dom[0][0] = true;
        let mut changed = true;
        while changed {
            changed = false;
            for b in (1..n).filter(|&b| reach[b]) {
                let mut next = vec![true; n];
                for &p in preds[b].iter().filter(|&&p| reach[p]) {
                    for (x, &y) in next.iter_mut().zip(&dom[p]) {
                        *x &= y;
                    }
                }
                next[b] = true;
                if next != dom[b] {
                    dom[b] = next;
                    changed = true;
                }
            }
        }
        let mut idom = vec![UNREACHABLE; n];
        for (b, &r) in reach.iter().enumerate() {
            if !r {
                continue;
            }
            idom[b] = if b == 0 {
                0
            } else {
                (0..n)
                    .filter(|&d| d != b && dom[b][d])
                    .max_by_key(|&d| dom[d].iter().filter(|&&x| x).count())
                    .expect("a reachable non-entry block has the entry as a strict dominator")
            };
        }
        idom
    }

    /// Validates the oracle itself on the textbook shapes before it is trusted.
    #[test]
    fn set_equation_oracle_matches_textbook_shapes() {
        const U: usize = usize::MAX;
        assert_eq!(
            naive_idom(&[vec![1, 2], vec![3], vec![3], vec![], vec![3]]),
            vec![0, 0, 0, 0, U]
        );
        // Irreducible loop entered at both 1 and 2: neither entry dominates the other.
        assert_eq!(
            naive_idom(&[vec![1, 2], vec![2], vec![1, 3], vec![]]),
            vec![0, 0, 0, 2]
        );
        assert_eq!(naive_idom(&[vec![0]]), vec![0]);
    }

    /// Third, independent oracle on random CFGs with back edges, self loops,
    /// unreachable islands and parallel edges. SNCA and CHK can agree with each
    /// other while sharing a convention bug (both consume the same
    /// predecessor/reachability view), so both must also match the set equations.
    #[test]
    fn matches_set_equation_ground_truth_on_random_cfgs() {
        let mut state = 0xD1B5_4A32_D192_ED03u64;
        let mut rnd = |m: usize| -> usize {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % m as u64) as usize
        };
        for _ in 0..1500 {
            let n = 1 + rnd(48);
            let mut succs = vec![Vec::new(); n];
            for (b, row) in succs.iter_mut().enumerate() {
                for _ in 0..rnd(4) {
                    let t = match rnd(4) {
                        0 => rnd(n),
                        1 => b.saturating_sub(rnd(3)),
                        _ => (b + 1 + rnd(4)).min(n - 1),
                    };
                    row.push(t);
                }
            }
            let expected = naive_idom(&succs);
            let (snca, chk) = both(&succs);
            assert_eq!(
                snca, expected,
                "SNCA disagrees with set equations: succs = {succs:?}"
            );
            assert_eq!(
                chk, expected,
                "CHK disagrees with set equations: succs = {succs:?}"
            );
        }
    }
}

#[cfg(test)]
mod dominates_idom_tests {
    use super::dominates_idom;

    /// Diamond: 0 -> {1,2} -> 3.  Only 0 and 3's own chain dominate 3.
    #[test]
    fn diamond_dominance() {
        // idom: 0->0 (root), 1->0, 2->0, 3->0
        let idom = [0usize, 0, 0, 0];
        assert!(dominates_idom(&idom, 0, 3));
        assert!(dominates_idom(&idom, 3, 3));
        assert!(
            !dominates_idom(&idom, 1, 3),
            "a sibling arm does not dominate the join"
        );
        assert!(
            !dominates_idom(&idom, 3, 1),
            "the join does not dominate an arm"
        );
        assert!(!dominates_idom(&idom, 2, 3));
    }

    /// Chain: 0 -> 1 -> 2 -> 3.  Every earlier block dominates every later one.
    #[test]
    fn chain_dominance() {
        let idom = [0usize, 0, 1, 2];
        assert!(dominates_idom(&idom, 1, 3));
        assert!(dominates_idom(&idom, 2, 3));
        assert!(!dominates_idom(&idom, 3, 2));
        assert!(dominates_idom(&idom, 1, 1));
    }

    /// A self-loop header: 0 -> 1 -> 2 -> 1.  The header dominates its body.
    #[test]
    fn loop_header_dominates_body() {
        // idom: 0->0, 1->0, 2->1
        let idom = [0usize, 0, 1];
        assert!(dominates_idom(&idom, 1, 2));
        assert!(
            !dominates_idom(&idom, 2, 1),
            "the body does not dominate the header"
        );
    }

    /// Out-of-range and malformed chains must answer `false`, never hang.
    #[test]
    fn refuses_rather_than_looping() {
        assert!(!dominates_idom(&[], 0, 0), "empty table has no relations");
        assert!(!dominates_idom(&[0], 0, 5), "out-of-range use block");
        // A legitimate relation in a table whose root is odd: idom[2] == 1
        // really does mean "1 dominates 2", so this must answer true.
        assert!(dominates_idom(&[1, 1, 1], 1, 2));
        // A self-referential idom entry is malformed; the walk must terminate
        // and answer false rather than spin.
        assert!(!dominates_idom(&[0, 0, 2], 1, 2));
    }
}

#[cfg(test)]
mod dom_tree_tests {
    use super::{DomTree, dominates_idom};

    /// Deterministic xorshift, so the randomized checks reproduce exactly.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Every block whose idom chain is well formed must reach the entry, which
    /// is the only way `compute_dominators` produces a table. On such tables
    /// the numbering must agree with the chain walk on every pair.
    fn assert_agrees(idom: &[usize]) {
        let tree = DomTree::new(idom);
        let n = idom.len();
        for a in 0..n + 2 {
            for b in 0..n + 2 {
                assert_eq!(
                    tree.dominates(a, b),
                    dominates_idom(idom, a, b),
                    "idom {idom:?}: dominates({a}, {b})"
                );
            }
        }
    }

    /// True when every block of `idom` reaches the entry through its idom
    /// chain, i.e. the table is a dominator tree of a reachable graph.
    fn all_reach_entry(idom: &[usize]) -> bool {
        (0..idom.len()).all(|b| {
            let mut cur = b;
            for _ in 0..=idom.len() {
                if cur == 0 {
                    return true;
                }
                match idom.get(cur) {
                    Some(&next) if next != cur && next < idom.len() => cur = next,
                    _ => return false,
                }
            }
            false
        })
    }

    /// Random dominator-shaped tables with the entry as root: trees of every
    /// shape, including deep and branching ones. Tables with a block whose
    /// chain does not reach the entry are skipped (see the regression below).
    #[test]
    fn random_trees_agree_with_the_chain_walk() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut checked = 0;
        for _ in 0..4000 {
            let n = 1 + rng.below(18);
            let mut idom = vec![0usize; n];
            // Each block hangs from an earlier block, so the table is a tree.
            for (b, slot) in idom.iter_mut().enumerate().skip(1) {
                *slot = rng.below(b);
            }
            if all_reach_entry(&idom) {
                assert_agrees(&idom);
                checked += 1;
            }
        }
        assert!(checked > 3000, "the generator should yield trees");
    }

    /// Malformed input: block 1's idom chain runs 1 -> 7 -> 2 -> ..., and
    /// block 2 is unreachable from the entry, so no real CFG produces it. The
    /// chain walk reads block 2 as a dominator of block 1; the numbering
    /// reports no relation, because neither block is reachable from the
    /// entry. The documented contract is the second answer.
    #[test]
    fn unreachable_blocks_have_no_relation() {
        let idom = [
            0usize,
            7,
            usize::MAX,
            14,
            3,
            14,
            13,
            2,
            9,
            7,
            3,
            7,
            13,
            13,
            14,
        ];
        let tree = DomTree::new(&idom);
        assert!(!tree.dominates(2, 1));
        assert!(!tree.dominates(1, 2));
        assert!(
            !tree.dominates(0, 1),
            "block 1 is unreachable, so nothing dominates it"
        );
    }

    /// The shape that motivated the numbering: a long chain with a sibling
    /// subtree per link. Checked on the full pair set, so a broken interval
    /// shows as a mismatch rather than a slow test.
    #[test]
    fn deep_chains_agree() {
        let depth = 300;
        let mut idom = vec![0usize; depth];
        for b in 2..depth {
            idom[b] = b - 1;
        }
        idom[1] = 0;
        assert_agrees(&idom);
        let tree = DomTree::new(&idom);
        assert!(tree.dominates(0, depth - 1));
        assert!(tree.dominates(depth / 2, depth - 1));
        assert!(!tree.dominates(depth - 1, depth / 2));
    }

    /// Empty tables and a lone entry.
    #[test]
    fn degenerate_tables() {
        assert_agrees(&[]);
        assert_agrees(&[0]);
        assert!(DomTree::new(&[0]).dominates(0, 0));
    }
}

#[cfg(test)]
mod build_cfg_tests {
    use super::{build_cfg, build_label_map};
    use crate::common::types::IrType;
    use crate::ir::reexports::*;

    fn blk(label: u32, term: Terminator) -> BasicBlock {
        BasicBlock {
            label: BlockId(label),
            instructions: Vec::new(),
            terminator: term,
            source_spans: Vec::new(),
            source_inline_ids: Vec::new(),
        }
    }

    fn func(blocks: Vec<BasicBlock>) -> IrFunction {
        let mut f = IrFunction::new("t".to_string(), IrType::I32, Vec::new(), false);
        f.blocks = blocks;
        f
    }

    fn cond(t: u32, f: u32) -> Terminator {
        Terminator::CondBranch {
            cond: Operand::Const(IrConst::I32(0)),
            true_label: BlockId(t),
            false_label: BlockId(f),
        }
    }

    /// The direct CSR construction must preserve the historical contract the
    /// location-alloc verifier depends on: successor rows are deduplicated,
    /// predecessor rows are NOT (a `CondBranch` with both arms on one label
    /// records that predecessor twice), and rows keep source-arm order.
    #[test]
    fn dup_arm_cond_branch_dedups_succ_but_not_pred() {
        let f = func(vec![blk(0, cond(1, 1)), blk(1, Terminator::Return(None))]);
        let lm = build_label_map(&f);
        let (preds, succs) = build_cfg(&f, &lm);
        assert_eq!(succs.row(0), &[1], "successor row is duplicate-free");
        assert_eq!(succs.row(1), &[] as &[u32]);
        assert_eq!(preds.row(1), &[0, 0], "both arms recorded as preds");
        assert_eq!(preds.row(0), &[] as &[u32]);
    }

    /// Diamond + back edge: row contents and order match the arm order of
    /// each terminator, and predecessor rows list sources in block order.
    #[test]
    fn diamond_rows_keep_arm_and_visit_order() {
        let f = func(vec![
            blk(0, cond(2, 1)), // succ row must be [2, 1]: true arm first
            blk(1, Terminator::Branch(BlockId(3))),
            blk(2, Terminator::Branch(BlockId(3))),
            blk(3, cond(0, 3)), // back edge + self loop
        ]);
        let lm = build_label_map(&f);
        let (preds, succs) = build_cfg(&f, &lm);
        assert_eq!(succs.row(0), &[2, 1]);
        assert_eq!(succs.row(1), &[3]);
        assert_eq!(succs.row(2), &[3]);
        assert_eq!(succs.row(3), &[0, 3]);
        assert_eq!(preds.row(0), &[3]);
        assert_eq!(preds.row(1), &[0]);
        assert_eq!(preds.row(2), &[0]);
        assert_eq!(preds.row(3), &[1, 2, 3], "sources in block-visit order");
    }

    /// Switch: the default is pushed first, duplicate case targets collapse
    /// in the successor row but each resolved arm still counts as a pred.
    #[test]
    fn switch_default_first_cases_deduped() {
        let f = func(vec![
            blk(
                0,
                Terminator::Switch {
                    val: Operand::Const(IrConst::I32(0)),
                    cases: vec![(1, BlockId(2)), (2, BlockId(1)), (3, BlockId(2))],
                    default: BlockId(1),
                    ty: IrType::I32,
                },
            ),
            blk(1, Terminator::Return(None)),
            blk(2, Terminator::Unreachable),
        ]);
        let lm = build_label_map(&f);
        let (preds, succs) = build_cfg(&f, &lm);
        assert_eq!(succs.row(0), &[1, 2], "default first, then first new case");
        assert_eq!(preds.row(1), &[0, 0], "default + case 2 both recorded");
        assert_eq!(preds.row(2), &[0, 0], "cases 1 and 3 both recorded");
    }

    /// A branch to a label missing from the map (e.g. a pruned block) is
    /// silently skipped, leaving an empty successor row — never a panic.
    #[test]
    fn unresolved_label_is_skipped() {
        let f = func(vec![blk(0, Terminator::Branch(BlockId(99)))]);
        let lm = build_label_map(&f);
        let (preds, succs) = build_cfg(&f, &lm);
        assert_eq!(succs.row(0), &[] as &[u32]);
        assert_eq!(preds.row(0), &[] as &[u32]);
    }
}

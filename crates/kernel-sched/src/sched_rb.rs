//! Intrusive red-black tree for the per-CPU CFS run queues.
//!
//! Linux-lib/rbtree-shaped (iterative, parent pointers, cached
//! leftmost — `rb_first_cached`), generic over [`SchedNode`]: the
//! kernel implements that trait for its `Thread`
//! (`crates/kernel/src/sched_rq.rs`), this crate owns the algorithms.
//!
//! - Intrusive: RB links live IN the node (embedded-once at spawn).
//!   Enqueue/dequeue/erase NEVER allocate and never recurse — the
//!   class that deadlocked the old BinaryHeap under SCHEDULER (wb19:
//!   clone + heap growth in tick context).
//! - Key: (deadline, vruntime, tid) — the EEVDF extension of CFS's
//!   (vruntime, tid) ordering: earliest granted slice end first, then
//!   weighted fair time, then tid as the total-order tiebreak. Leftmost
//!   = next to dispatch. (Checked against the brief's "(vruntime, tid)":
//!   the vruntime/tid order is present as the second/third key
//!   components; the deadline is primary by design, see
//!   artifacts/sched/CFS-POLICY.md.)
//! - `leftmost` cached and maintained on every structural change; the
//!   dispatcher's peek is O(1) (Linux `rb_first_cached`).
//! - Erase-by-node via parent pointers (O(log n) fixup, no search).
//!
//! All walks are while-loop descents; rotations are O(1) pointer
//! surgery. No recursion anywhere in this file.

use alloc::sync::Arc;
use kernel_sync::spinlock::SpinLock;

/// Intrusive node pointer: a shared handle to a scheduler node.
pub type NodePtr<N> = *const SpinLock<N>;

/// Everything the tree and run queue need from the kernel's task type.
///
/// Split boundary: the kernel implements this for `Thread` (field access,
/// process state, and the scheduler policy formulas all stay kernel-side);
/// this crate only sees the trait. `min_vruntime`/`note_min_vruntime` are
/// associated functions because they operate on a global, not a node.
pub trait SchedNode: Sized {
    /// Intrusive RB links embedded in this node.
    fn links(&self) -> &RbLinks;
    fn links_mut(&mut self) -> &mut RbLinks;

    /// Total-order scheduling key `(deadline, vruntime, tid)`.
    fn key(&self) -> (u64, u64, u64);

    fn vruntime(&self) -> u64;
    fn tid(&self) -> u64;
    fn nice(&self) -> i32;

    /// Packed `(State, on_cpu)` word (see `sched_rq`).
    fn sched_state(&self) -> &core::sync::atomic::AtomicU32;

    /// Strong self-reference held while linked in a run queue
    /// (Linux `get_task_struct` at enqueue).
    fn set_rq_self(&mut self, h: Option<Arc<SpinLock<Self>>>);

    /// Job-control stop flag of the owning process. `try_lock`
    /// semantics: contention reads as not stopped.
    fn is_stopped(&self) -> bool;

    // ---- scheduler policy (kernel-side formulas) ----
    /// Scheduling weight at `nice`.
    fn weight(nice: i32) -> u64;
    /// One EEVDF slice in vruntime units at `nice`.
    fn slice_vruntime(nice: i32) -> u64;
    /// Clamp `vruntime` to at most one slice behind `floor` (Linux
    /// `place_entity` clamp, no wakeup boost), in place.
    fn place_entity(&mut self, floor: u64);
    /// Grant a fresh EEVDF slice deadline if the current one expired.
    fn grant_slice(&mut self);
    /// Global placement floor.
    fn min_vruntime() -> u64;
    /// Raise the global floor to `v` (CAS-max).
    fn note_min_vruntime(v: u64);
}

/// Intrusive RB links, embedded in the kernel's thread. `red`: node color.
///
/// Parent/child slots are stored type-erased (`*const u8`) so the links
/// struct stays non-generic and can be embedded in a concrete task type;
/// the tree casts them back to [`NodePtr`]. Only the owning tree touches
/// them; the kernel reads `in_tree`/`owner` for membership.
pub struct RbLinks {
    pub parent: *const u8,
    pub child: [*const u8; 2], // [left, right]
    pub red: bool,
    pub in_tree: bool,
    /// Owning tree identity (address of the RbTree) while linked, 0
    /// when unlinked. `in_tree` alone is GLOBAL across all per-CPU
    /// trees, so it cannot distinguish membership: purge loops that
    /// call remove() on every CPU's queue must erase only on the
    /// owning tree, or erase() splices this node's links into the
    /// wrong tree and underflows that tree's len (the teardown
    /// capacity-overflow shape: len wraps to 0xffff...).
    pub owner: u64,
}

// SAFETY: raw link pointers are only dereferenced under the owning
// run-queue lock (single-owner exclusion), never concurrently; the
// node itself moves between queues only via lock-protected handoff.
unsafe impl Send for RbLinks {}

impl RbLinks {
    pub const fn new() -> RbLinks {
        RbLinks {
            parent: core::ptr::null(),
            child: [core::ptr::null(); 2],
            red: false,
            in_tree: false,
            owner: 0,
        }
    }
}

#[inline]
unsafe fn lparent<N: SchedNode>(n: NodePtr<N>) -> NodePtr<N> {
    unsafe { links(n).parent as *const SpinLock<N> }
}
#[inline]
unsafe fn lset_parent<N: SchedNode>(n: NodePtr<N>, p: NodePtr<N>) {
    unsafe { links(n).parent = p as *const u8 }
}
#[inline]
unsafe fn lchild<N: SchedNode>(n: NodePtr<N>, i: usize) -> NodePtr<N> {
    unsafe { links(n).child[i] as *const SpinLock<N> }
}
#[inline]
unsafe fn lset_child<N: SchedNode>(n: NodePtr<N>, i: usize, c: NodePtr<N>) {
    unsafe { links(n).child[i] = c as *const u8 }
}

// SAFETY: tree pointers are valid for the tree's lifetime — a node is
// unlinked (in_tree=false) before its task can be freed, and every
// tree access happens under the owning run-queue lock.
#[inline]
unsafe fn links<'a, N: SchedNode + 'a>(t: NodePtr<N>) -> &'a mut RbLinks {
    // SAFETY: SpinLock<N> stores N in an UnsafeCell at offset 0 of its
    // data field; data_ptr() (kernel-sync spinlock) exposes it. Caller
    // holds the owning run-queue lock (tree exclusion contract).
    let tp: *mut N = unsafe { (*t).data_ptr() };
    unsafe { (*tp).links_mut() }
}
#[inline]
unsafe fn task_of<'a, N: SchedNode>(t: NodePtr<N>) -> &'a N {
    let tp: *const N = unsafe { (*t).data_ptr() };
    unsafe { &*tp }
}
#[inline]
unsafe fn is_red<N: SchedNode>(t: NodePtr<N>) -> bool {
    !t.is_null() && unsafe { links(t).red }
}
#[inline]
fn key_less<N: SchedNode>(a: &N, b: &N) -> bool {
    // EEVDF earliest-deadline-first: (deadline, vruntime, tid) -- the
    // CFS (vruntime, tid) key with the granted slice end promoted.
    // Total order: deadline/vruntime are u64, id is unique, so no two
    // entities compare equal (insert stays deterministic).
    a.key() < b.key()
}

pub struct RbTree<N> {
    root: NodePtr<N>,
    leftmost: NodePtr<N>,
    len: usize,
}

// SAFETY: every tree access happens under the owning run-queue lock
// (sole exclusion), so the raw node pointers never race; moving the
// (empty or locked-exclusive) tree between threads is sound.
unsafe impl<N: Send> Send for RbTree<N> {}

impl<N: SchedNode> RbTree<N> {
    pub const fn new() -> RbTree<N> {
        RbTree {
            root: core::ptr::null(),
            leftmost: core::ptr::null(),
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Cached leftmost (minimum) node — O(1), the dispatcher's peek.
    pub fn first(&self) -> Option<NodePtr<N>> {
        if self.leftmost.is_null() {
            None
        } else {
            Some(self.leftmost)
        }
    }

    /// # Safety
    /// `node` must be a live task allocation the caller owns (the
    /// tree stores the raw pointer; the caller keeps the task alive
    /// for exactly as long as it is linked).
    pub unsafe fn insert(&mut self, node: NodePtr<N>) {
        unsafe {
            lset_parent(node, core::ptr::null());
            lset_child(node, 0, core::ptr::null());
            lset_child(node, 1, core::ptr::null());
            let l = links(node);
            l.red = true;
            l.in_tree = true;
        }
        if self.root.is_null() {
            self.root = node;
            unsafe {
                links(node).red = false; // root is always black
            }
            if self.leftmost.is_null() {
                self.leftmost = node;
            }
            self.len += 1;
            return;
        }
        // Iterative descent to the leaf slot (Linux __rb_insert_augmented
        // search phase).
        let mut parent: NodePtr<N> = core::ptr::null();
        let mut cur = self.root;
        while !cur.is_null() {
            parent = cur;
            cur = unsafe { lchild(cur, key_less(task_of(cur), task_of(node)) as usize) };
        }
        unsafe {
            lset_parent(node, parent);
            let dir = key_less(task_of(parent), task_of(node)) as usize;
            lset_child(parent, dir, node);
            // Leftmost maintenance: a new left-spine minimum.
            if dir == 0 && (self.leftmost.is_null() || core::ptr::eq(parent, self.leftmost)) {
                self.leftmost = node;
            }
        }
        self.len += 1;
        self.insert_color(node);
        self.refresh_leftmost_min();
    }

    /// Linux rb_insert_color: walk UP from the inserted node.
    unsafe fn insert_color(&mut self, mut node: NodePtr<N>) {
        while !node.is_null() {
            let parent = unsafe { lparent(node) };
            if parent.is_null() {
                break;
            }
            if !unsafe { is_red(parent) } {
                break; // black parent: invariants hold
            }
            let grand = unsafe { lparent(parent) };
            if grand.is_null() {
                break;
            }
            let parent_is_left = unsafe { core::ptr::eq(lchild(grand, 0), parent) };
            let uncle = unsafe { lchild(grand, if parent_is_left { 1 } else { 0 }) };
            if unsafe { is_red(uncle) } {
                // Recolor: parent+uncle black, grandparent red, continue up.
                unsafe {
                    links(parent).red = false;
                    links(uncle).red = false;
                    links(grand).red = true;
                }
                node = grand;
                continue;
            }
            // Uncle black (Linux __rb_insert_color): if `node` is the
            // inner grandchild, rotate the parent first so the case
            // becomes the outer (LL/RR) form; then rotate the grandparent.
            let is_inner = if parent_is_left {
                unsafe { core::ptr::eq(lchild(parent, 1), node) }
            } else {
                unsafe { core::ptr::eq(lchild(parent, 0), node) }
            };
            if is_inner {
                // Linux: __rb_rotate_left(parent) when parent is a left
                // child (promote its right child = `node`); mirror for
                // the right-child case. Our rotate() promotes
                // child[dir], dir=0 iff left_side.
                self.rotate(parent, !parent_is_left);
            }
            // Terminal rotation (Linux __rb_insert_color): the new
            // subtree root goes black, the grandparent goes red. In the
            // inner case the promoted node IS the new root — coloring
            // `parent` instead would leave it red under a red
            // grandparent-successor (the wb38 shape violation).
            let new_root = self.rotate(grand, parent_is_left);
            unsafe {
                links(new_root).red = false;
                links(grand).red = true;
            }
            break;
        }
        if !self.root.is_null() {
            unsafe {
                links(self.root).red = false;
            }
        }
    }

    /// Rotate `node` toward `left_side` (promote that child). Returns the
    /// new subtree root; fixes the parent link. Linux __rb_rotate_*.
    unsafe fn rotate(&mut self, node: NodePtr<N>, left_side: bool) -> NodePtr<N> {
        let dir = if left_side { 0 } else { 1 };
        let other = 1 - dir;
        unsafe {
            let child = lchild(node, dir);
            let parent = lparent(node);
            lset_child(node, dir, lchild(child, other));
            if !lchild(node, dir).is_null() {
                lset_parent(lchild(node, dir), node);
            }
            lset_child(child, other, node);
            lset_parent(node, child);
            lset_parent(child, parent);
            if !parent.is_null() {
                let pdir = core::ptr::eq(lchild(parent, 1), node) as usize;
                lset_child(parent, pdir, child);
            } else {
                self.root = child;
            }
            child
        }
    }

    /// Erase `node` (must be in this tree). Iterative Linux rb_erase.
    pub fn erase(&mut self, node: NodePtr<N>) {
        if node.is_null() || unsafe { !links(node).in_tree } {
            return;
        }
        unsafe {
            self.erase_inner(node);
            let l = links(node);
            l.in_tree = false;
            l.owner = 0;
            l.parent = core::ptr::null();
            l.child = [core::ptr::null(); 2];
            l.red = false;
        }
        self.len -= 1;
        self.refresh_leftmost_min();
    }

    unsafe fn erase_inner(&mut self, node: NodePtr<N>) {
        // SAFETY: caller verified in_tree under the queue lock.
        unsafe {
            let child: NodePtr<N>;
            let mut parent: NodePtr<N>;
            let color: bool; // true = RED (rebalance needed iff BLACK)
            let left = lchild(node, 0);
            let right = lchild(node, 1);
            if left.is_null() || right.is_null() {
                child = if !left.is_null() { left } else { right };
                parent = lparent(node);
                color = links(node).red;
                if !child.is_null() {
                    lset_parent(child, parent);
                }
                if parent.is_null() {
                    self.root = child;
                } else if core::ptr::eq(lchild(parent, 0), node) {
                    lset_child(parent, 0, child);
                } else {
                    lset_child(parent, 1, child);
                }
            } else {
                // Two children (Linux __rb_erase_augmented): successor
                // takes node's place; fixup starts at succ's old parent,
                // or at succ itself when succ was node's right child.
                let mut succ = right;
                while !lchild(succ, 0).is_null() {
                    succ = lchild(succ, 0);
                }
                parent = lparent(succ);
                child = lchild(succ, 1);
                color = links(succ).red;
                if core::ptr::eq(parent, node) {
                    // succ is node's right child: it inherits node's
                    // parent and left subtree; fixup parent becomes succ.
                    lset_child(succ, 0, left);
                    if !left.is_null() {
                        lset_parent(left, succ);
                    }
                    parent = succ;
                } else {
                    if !child.is_null() {
                        lset_parent(child, parent);
                    }
                    lset_child(parent, 0, child);
                    lset_child(succ, 1, right);
                    if !right.is_null() {
                        lset_parent(right, succ);
                    }
                    lset_child(succ, 0, left);
                    if !left.is_null() {
                        lset_parent(left, succ);
                    }
                }
                let nparent = lparent(node);
                lset_parent(succ, nparent);
                links(succ).red = links(node).red;
                if nparent.is_null() {
                    self.root = succ;
                } else if core::ptr::eq(lchild(nparent, 0), node) {
                    lset_child(nparent, 0, succ);
                } else {
                    lset_child(nparent, 1, succ);
                }
                if color {
                    return;
                }
                self.erase_fixup(parent, child);
                return;
            }
            if color {
                return;
            }
            self.erase_fixup(parent, child);
        }
    }

    /// Linux ____rb_erase_color: `parent`/`child` = parent of the hole and
    /// the (possibly null) replacement child. Iterative climb.
    unsafe fn erase_fixup(&mut self, mut parent: NodePtr<N>, mut child: NodePtr<N>) {
        while !parent.is_null() && (child.is_null() || !unsafe { links(child).red }) {
            let parent_left = unsafe { core::ptr::eq(lchild(parent, 0), child) };
            let sib_dir = if parent_left { 1 } else { 0 };
            let mut sibling = unsafe { lchild(parent, sib_dir) };
            if sibling.is_null() {
                // No sibling: the deficit climbs (Linux's sentinel
                // sibling is the parent itself in this case).
                child = parent;
                parent = unsafe { lparent(parent) };
                continue;
            }
            if unsafe { links(sibling).red } {
                unsafe {
                    links(parent).red = true;
                    links(sibling).red = false;
                }
                self.rotate(parent, !parent_left);
                sibling = unsafe { lchild(parent, sib_dir) };
                if sibling.is_null() {
                    break;
                }
            }
            // Near nephew = sibling's child on the hole's side:
            // hole is the left child (parent_left) → near is child[0].
            let near = unsafe { lchild(sibling, 1 - sib_dir) };
            let far = unsafe { lchild(sibling, sib_dir) };
            let near_red = unsafe { is_red(near) };
            let far_red = unsafe { is_red(far) };
            if !near_red && !far_red {
                unsafe {
                    links(sibling).red = true;
                }
                child = parent;
                parent = unsafe { lparent(parent) };
                continue;
            }
            if !far_red {
                // Near nephew red only: rotate sibling inward first.
                unsafe {
                    if !near.is_null() {
                        links(near).red = false;
                    }
                    links(sibling).red = true;
                }
                self.rotate(sibling, parent_left);
                sibling = unsafe { lchild(parent, sib_dir) };
            }
            // Far nephew red (now): terminal rotation + recolor.
            unsafe {
                links(sibling).red = links(parent).red;
                links(parent).red = false;
                let f2 = lchild(sibling, sib_dir);
                if !f2.is_null() {
                    links(f2).red = false;
                }
            }
            self.rotate(parent, !parent_left);
            child = self.root;
            break;
        }
        if !child.is_null() {
            unsafe {
                links(child).red = false;
            }
        }
    }

    /// Maintain the cached leftmost (Linux rb_first_cached support):
    /// descent is O(log n) worst-case but only runs when the previous
    /// leftmost was just removed or a new minimum inserted.
    fn refresh_leftmost_min(&mut self) {
        let mut n = self.root;
        if n.is_null() {
            self.leftmost = core::ptr::null();
            return;
        }
        while !unsafe { lchild(n, 0) }.is_null() {
            n = unsafe { lchild(n, 0) };
        }
        self.leftmost = n;
    }

    /// Pop the minimum (dispatch). Returns its shared handle.
    pub fn pop_min(&mut self) -> Option<Arc<SpinLock<N>>> {
        let min = self.first()?;
        // SAFETY: the tree holds no Arc; reconstruct a clone from the raw
        // handle pointer without disturbing the strong count
        // (clone + forget nets zero).
        let arc = unsafe {
            let a = Arc::from_raw(min);
            let out = a.clone();
            core::mem::forget(a);
            out
        };
        self.erase(min);
        Some(arc)
    }

    pub fn contains(&self, node: NodePtr<N>) -> bool {
        !node.is_null() && unsafe { links(node).in_tree }
    }

    /// In-order successor of a linked node (TEMP-DIAG/pick-skip helper).
    pub fn next(&self, node: NodePtr<N>) -> Option<NodePtr<N>> {
        if node.is_null() {
            return None;
        }
        unsafe {
            let right = lchild(node, 1);
            if !right.is_null() {
                let mut cur = right;
                while !lchild(cur, 0).is_null() {
                    cur = lchild(cur, 0);
                }
                return Some(cur);
            }
            let mut cur = node;
            loop {
                let parent = lparent(cur);
                if parent.is_null() {
                    return None;
                }
                if core::ptr::eq(lchild(parent, 0), cur) {
                    return Some(parent);
                }
                cur = parent;
            }
        }
    }

    /// TEMP-DIAG: collect all linked nodes (iterative, for thread dump).
    pub fn collect_nodes(&self) -> alloc::vec::Vec<NodePtr<N>> {
        // Cap the preallocation: a corrupt len must not turn a debug
        // snapshot into a capacity-overflow panic (growth is amortized).
        let mut out = alloc::vec::Vec::with_capacity(self.len.min(1024));
        if self.root.is_null() {
            return out;
        }
        let mut stack: [NodePtr<N>; 128] = [core::ptr::null(); 128];
        let mut sp = 0usize;
        let mut cur = self.root;
        while !cur.is_null() || sp > 0 {
            while !cur.is_null() {
                if sp >= stack.len() {
                    return out;
                }
                stack[sp] = cur;
                sp += 1;
                cur = unsafe { lchild(cur, 0) };
            }
            sp -= 1;
            cur = stack[sp];
            out.push(cur);
            cur = unsafe { lchild(cur, 1) };
        }
        out
    }

    /// Diagnostic invariant check (tests + NMI dump): RB properties,
    /// BST order, parent-link consistency, cached-leftmost accuracy,
    /// and node count. Iterative stack walk; never panics on bad trees
    /// (returns false instead) — safe to call on suspect state.
    pub fn debug_validate(&self) -> bool {
        if self.root.is_null() {
            return self.len == 0 && self.leftmost.is_null();
        }
        unsafe {
            if links(self.root).red || !lparent(self.root).is_null() {
                return false;
            }
        }
        let mut count = 0usize;
        let mut min_ptr: NodePtr<N> = core::ptr::null();
        // Stack of (node, lo_key, hi_key, parent) with key bounds as
        // (deadline, vruntime, id) triples — the tree's actual key
        // (key_less); validating against (vruntime, id) alone falsely
        // rejects valid trees once deadlines vary (EEVDF).
        let mut stack: [Option<(NodePtr<N>, (u64, u64, u64), (u64, u64, u64), NodePtr<N>)>; 128] =
            [None; 128];
        let mut sp = 0usize;
        stack[sp] = Some((
            self.root,
            (0, 0, 0),
            (u64::MAX, u64::MAX, u64::MAX),
            core::ptr::null_mut(),
        ));
        sp += 1;
        while sp > 0 {
            sp -= 1;
            let (n, lo, hi, parent) = stack[sp].take().unwrap();
            if n.is_null() {
                return false;
            }
            let (l, red, in_tree) = unsafe {
                let l = links(n);
                (l.child, l.red, l.in_tree)
            };
            if !in_tree || !core::ptr::eq(unsafe { lparent(n) }, parent) {
                return false;
            }
            let key = unsafe { task_of(n) }.key();
            if key <= lo || key >= hi {
                return false;
            }
            if min_ptr.is_null() || key < unsafe { task_of(min_ptr) }.key() {
                min_ptr = n;
            }
            count += 1;
            // Red node must have black children.
            if red
                && (!l[0].is_null() && unsafe { links(l[0] as *const SpinLock<N>).red }
                    || !l[1].is_null() && unsafe { links(l[1] as *const SpinLock<N>).red })
            {
                return false;
            }
            for dir in 0..2 {
                let c = l[dir] as *const SpinLock<N>;
                if c.is_null() {
                    continue;
                }
                if sp >= stack.len() {
                    return false;
                }
                let (clo, chi) = if dir == 0 { (lo, key) } else { (key, hi) };
                stack[sp] = Some((c, clo, chi, n));
                sp += 1;
            }
        }
        count == self.len && core::ptr::eq(min_ptr, self.leftmost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{handle, key_of, node_of, TestNode};
    use alloc::vec::Vec;

    fn assert_min(tree: &RbTree<TestNode>, expected: Option<(u64, u64)>) {
        assert!(tree.debug_validate(), "RB invariants violated");
        let got = tree.first().map(|p| {
            // SAFETY: p is linked, so the queue's self-reference keeps
            // it alive; clone + forget nets zero on the strong count.
            let a = unsafe {
                let a = Arc::from_raw(p);
                let out = a.clone();
                core::mem::forget(a);
                out
            };
            key_of(&a)
        });
        assert_eq!(got, expected, "cached leftmost mismatch");
    }

    #[test]
    fn rb_insert_erase_model_matches_sorted_oracle() {
        // Deterministic LCG: no external entropy, reproducible sequence.
        let mut state = 0x243f6a8885a308d3u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u32
        };

        for round in 0..40 {
            let mut tree = RbTree::<TestNode>::new();
            let mut live: Vec<_> = Vec::new();
            let mut oracle: Vec<(u64, u64)> = Vec::new();
            assert_min(&tree, None);

            for _step in 0..80 {
                if live.is_empty() || next() % 3 != 0 {
                    let id = (next() % 1000) as u64 + 1;
                    if oracle.iter().any(|&(_, oid)| oid == id) {
                        continue;
                    }
                    let vruntime = (next() % 1000) as u64;
                    let h = handle(id, vruntime);
                    unsafe { tree.insert(node_of(&h)) };
                    oracle.push((vruntime, id));
                    oracle.sort_unstable();
                    live.push(h);
                } else {
                    let idx = (next() as usize) % live.len();
                    let h = live.swap_remove(idx);
                    let key = key_of(&h);
                    tree.erase(node_of(&h));
                    oracle.retain(|&k| k != key);
                }
                assert_eq!(tree.len(), oracle.len(), "round {round}: length mismatch");
                assert_min(&tree, oracle.first().copied());
            }

            while let Some((vruntime, id)) = oracle.first().copied() {
                let popped = tree.pop_min().expect("oracle non-empty");
                assert_eq!(key_of(&popped), (vruntime, id), "round {round}: pop order");
                oracle.remove(0);
                assert_eq!(tree.len(), oracle.len());
                assert_min(&tree, oracle.first().copied());
            }
            assert!(tree.is_empty());
            assert_min(&tree, None);
            let _ = live;
        }
    }

    #[test]
    fn rb_erase_immediate_successor_preserves_order() {
        // Build a tree and erase nodes with two children, including the
        // case where the in-order successor is the erased node's right
        // child. Validation after each erase catches splice mistakes.
        let mut tree = RbTree::<TestNode>::new();
        let mut handles = Vec::new();
        for (id, vruntime) in [
            (1, 500),
            (2, 250),
            (3, 750),
            (4, 125),
            (5, 375),
            (6, 625),
            (7, 875),
            (8, 625),
        ] {
            let h = handle(id, vruntime);
            unsafe { tree.insert(node_of(&h)) };
            assert!(tree.debug_validate(), "invalid after insert id={id}");
            handles.push(h);
        }

        // Erase in descending-key order: root-ish and two-child cases hit
        // both successor paths while validation checks every splice.
        let mut expected: Vec<(u64, u64)> = handles.iter().map(key_of).collect();
        expected.sort_unstable();
        let erase_order = [3usize, 0, 6, 1, 7, 2, 5, 4];
        for &idx in &erase_order {
            let h = handles[idx].clone();
            let key = key_of(&h);
            tree.erase(node_of(&h));
            expected.retain(|&k| k != key);
            assert!(tree.debug_validate(), "invalid after erase key={key:?}");
            assert_eq!(tree.len(), expected.len());
            assert_min(&tree, expected.first().copied());
        }
        assert!(tree.is_empty());
    }

    #[test]
    fn rb_repeated_min_erase_keeps_leftmost_current() {
        let mut tree = RbTree::<TestNode>::new();
        let mut handles = Vec::new();
        for id in 1..=64u64 {
            // Descending insertion stresses left-spine/leftmost updates.
            let h = handle(id, 10_000 - id * 10);
            unsafe { tree.insert(node_of(&h)) };
            assert!(tree.debug_validate());
            handles.push(h);
        }
        for expected_id in (1..=64u64).rev() {
            assert_min(&tree, Some((10_000 - expected_id * 10, expected_id)));
            let popped = tree.pop_min().expect("non-empty");
            assert_eq!(popped.lock().id, expected_id);
            assert!(tree.debug_validate());
        }
        assert!(tree.is_empty());
        let _ = handles;
    }

    #[test]
    fn rb_deadline_is_primary_key() {
        // EEVDF: the granted slice end orders before vruntime. `b`
        // has the LARGER vruntime but the earlier deadline, so it
        // must be the leftmost/picked first.
        let mut tree = RbTree::<TestNode>::new();
        let a = handle(1, 100);
        let b = handle(2, 200);
        a.lock().deadline = 300;
        b.lock().deadline = 100;
        unsafe { tree.insert(node_of(&a)) };
        unsafe { tree.insert(node_of(&b)) };
        assert!(tree.debug_validate());
        assert_eq!(tree.pop_min().unwrap().lock().id, 2);
        assert_eq!(tree.pop_min().unwrap().lock().id, 1);
        assert!(tree.is_empty());
    }
}

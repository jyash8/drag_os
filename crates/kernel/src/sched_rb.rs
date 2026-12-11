//! Per-CPU CFS run queue: intrusive red-black tree over `Thread` nodes.
//!
//! Linux-lib/rbtree-shaped (iterative, parent pointers, cached
//! leftmost — `rb_first_cached`), adapted from the standalone rbtree
//! prototype's rotate/recolor mechanics:
//! - Intrusive: RB links live IN the Thread (embedded-once at spawn).
//!   Enqueue/dequeue/erase NEVER allocate and never recurse — the
//!   class that deadlocked the old BinaryHeap under SCHEDULER (wb19:
//!   clone + heap growth in tick context).
//! - Key: (vruntime, tid) — CFS ordering; leftmost = next to dispatch.
//! - `leftmost` cached and maintained on every structural change; the
//!   dispatcher's peek is O(1) (Linux `rb_first_cached`).
//! - Erase-by-node via parent pointers (O(log n) fixup, no search).
//!
//! All walks are while-loop descents; rotations are O(1) pointer
//! surgery. No recursion anywhere in this file.

use alloc::sync::Arc;
use crate::arch::sync::spinlock::SpinLock;
use crate::tasks::Thread;

pub type NodePtr = *const SpinLock<Thread>;

/// Intrusive RB links, embedded in Thread. `red`: node color.
pub struct RbLinks {
    pub parent: NodePtr,
    pub child: [NodePtr; 2], // [left, right]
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
// Thread itself moves between queues only via lock-protected handoff.
unsafe impl Send for RbLinks {}

impl RbLinks {
    pub const fn new() -> RbLinks {
        RbLinks {
            parent: core::ptr::null_mut(),
            child: [core::ptr::null_mut(); 2],
            red: false,
            in_tree: false,
            owner: 0,
        }
    }
}

// SAFETY: tree pointers are valid for the tree's lifetime — a node is
// unlinked (in_tree=false) before its Thread can be freed, and every
// tree access happens under the owning run-queue lock.
#[inline]
unsafe fn links<'a>(t: NodePtr) -> &'a mut RbLinks {
    // SAFETY: SpinLock<Thread> stores Thread in an UnsafeCell at offset 0
    // of its data field; data_ptr() (arch::sync::spinlock) exposes it.
    // Caller holds the owning run-queue lock (tree exclusion contract).
    let tp: *mut Thread = unsafe { (*t).data_ptr() };
    unsafe { &mut (*tp).rb }
}
#[inline]
unsafe fn thread_of<'a>(t: NodePtr) -> &'a Thread {
    let tp: *const Thread = unsafe { (*t).data_ptr() };
    unsafe { &*tp }
}
#[inline]
unsafe fn is_red(t: NodePtr) -> bool {
    !t.is_null() && unsafe { links(t).red }
}
#[inline]
fn key_less(a: &Thread, b: &Thread) -> bool {
    // EEVDF earliest-deadline-first: (deadline, vruntime, tid).
    (a.sched_deadline, a.vruntime, a.id) < (b.sched_deadline, b.vruntime, b.id)
}

pub struct RbTree {
    root: NodePtr,
    leftmost: NodePtr,
    len: usize,
}

// SAFETY: every tree access happens under the owning run-queue lock
// (sole exclusion), so the raw node pointers never race; moving the
// (empty or locked-exclusive) tree between threads is sound.
unsafe impl Send for RbTree {}

impl RbTree {
    pub const fn new() -> RbTree {
        RbTree {
            root: core::ptr::null_mut(),
            leftmost: core::ptr::null_mut(),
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
    pub fn first(&self) -> Option<NodePtr> {
        if self.leftmost.is_null() {
            None
        } else {
            Some(self.leftmost)
        }
    }

    /// # Safety
    /// `node` must be a live Thread allocation the caller owns (the
    /// tree stores the raw pointer; the caller keeps the Thread alive
    /// for exactly as long as it is linked).
    pub unsafe fn insert(&mut self, node: NodePtr) {
        unsafe {
            let l = links(node);
            l.parent = core::ptr::null_mut();
            l.child = [core::ptr::null_mut(); 2];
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
        let mut parent: NodePtr = core::ptr::null_mut();
        let mut cur = self.root;
        while !cur.is_null() {
            parent = cur;
            cur = unsafe { links(cur).child[key_less(unsafe { thread_of(cur) }, unsafe { thread_of(node) }) as usize] };
        }
        unsafe {
            links(node).parent = parent;
            let dir = key_less(unsafe { thread_of(parent) }, unsafe { thread_of(node) }) as usize;
            links(parent).child[dir] = node;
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
    unsafe fn insert_color(&mut self, mut node: NodePtr) {
        while !node.is_null() {
            let parent = unsafe { links(node).parent };
            if parent.is_null() {
                break;
            }
            if !unsafe { is_red(parent) } {
                break; // black parent: invariants hold
            }
            let grand = unsafe { links(parent).parent };
            if grand.is_null() {
                break;
            }
            let parent_is_left = unsafe { core::ptr::eq(links(grand).child[0], parent) };
            let uncle = unsafe { links(grand).child[if parent_is_left { 1 } else { 0 }] };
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
                unsafe { core::ptr::eq(links(parent).child[1], node) }
            } else {
                unsafe { core::ptr::eq(links(parent).child[0], node) }
            };
            if is_inner {
                // Linux: __rb_rotate_left(parent) when parent is a left
                // child (promote its right child = `node`); mirror for
                // the right-child case. Our rotate() promotes
                // child[dir], dir=0 iff left_side.
                node = self.rotate(parent, !parent_is_left);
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
    unsafe fn rotate(&mut self, node: NodePtr, left_side: bool) -> NodePtr {
        let dir = if left_side { 0 } else { 1 };
        let other = 1 - dir;
        unsafe {
            let child = links(node).child[dir];
            let parent = links(node).parent;
            links(node).child[dir] = links(child).child[other];
            if !links(node).child[dir].is_null() {
                links(links(node).child[dir]).parent = node;
            }
            links(child).child[other] = node;
            links(node).parent = child;
            links(child).parent = parent;
            if !parent.is_null() {
                let pdir = core::ptr::eq(links(parent).child[1], node) as usize;
                links(parent).child[pdir] = child;
            } else {
                self.root = child;
            }
            child
        }
    }

    /// Erase `node` (must be in this tree). Iterative Linux rb_erase.
    pub fn erase(&mut self, node: NodePtr) {
        if node.is_null() || unsafe { !links(node).in_tree } {
            return;
        }
        unsafe {
            self.erase_inner(node);
            let l = links(node);
            l.in_tree = false;
            l.owner = 0;
            l.parent = core::ptr::null_mut();
            l.child = [core::ptr::null_mut(); 2];
            l.red = false;
        }
        self.len -= 1;
        self.refresh_leftmost_min();
    }

    unsafe fn erase_inner(&mut self, node: NodePtr) {
        // SAFETY: caller verified in_tree under the queue lock.
        unsafe {
            let mut child: NodePtr;
            let mut parent: NodePtr;
            let mut color: bool; // true = RED (rebalance needed iff BLACK)
            let left = links(node).child[0];
            let right = links(node).child[1];
            if left.is_null() || right.is_null() {
                child = if !left.is_null() { left } else { right };
                parent = links(node).parent;
                color = links(node).red;
                if !child.is_null() {
                    links(child).parent = parent;
                }
                if parent.is_null() {
                    self.root = child;
                } else if core::ptr::eq(links(parent).child[0], node) {
                    links(parent).child[0] = child;
                } else {
                    links(parent).child[1] = child;
                }
            } else {
                // Two children (Linux __rb_erase_augmented): successor
                // takes node's place; fixup starts at succ's old parent,
                // or at succ itself when succ was node's right child.
                let mut succ = right;
                while !links(succ).child[0].is_null() {
                    succ = links(succ).child[0];
                }
                parent = links(succ).parent;
                child = links(succ).child[1];
                color = links(succ).red;
                if core::ptr::eq(parent, node) {
                    // succ is node's right child: it inherits node's
                    // parent and left subtree; fixup parent becomes succ.
                    links(succ).child[0] = left;
                    if !left.is_null() {
                        links(left).parent = succ;
                    }
                    parent = succ;
                } else {
                    if !child.is_null() {
                        links(child).parent = parent;
                    }
                    links(parent).child[0] = child;
                    links(succ).child[1] = right;
                    if !right.is_null() {
                        links(right).parent = succ;
                    }
                    links(succ).child[0] = left;
                    if !left.is_null() {
                        links(left).parent = succ;
                    }
                }
                let nparent = links(node).parent;
                links(succ).parent = nparent;
                links(succ).red = links(node).red;
                if nparent.is_null() {
                    self.root = succ;
                } else if core::ptr::eq(links(nparent).child[0], node) {
                    links(nparent).child[0] = succ;
                } else {
                    links(nparent).child[1] = succ;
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
    unsafe fn erase_fixup(&mut self, mut parent: NodePtr, mut child: NodePtr) {
        while !parent.is_null() && (child.is_null() || !unsafe { links(child).red }) {
            let parent_left = unsafe { core::ptr::eq(links(parent).child[0], child) };
            let sib_dir = if parent_left { 1 } else { 0 };
            let mut sibling = unsafe { links(parent).child[sib_dir] };
            if sibling.is_null() {
                // No sibling: the deficit climbs (Linux's sentinel
                // sibling is the parent itself in this case).
                child = parent;
                parent = unsafe { links(parent).parent };
                continue;
            }
            if unsafe { links(sibling).red } {
                unsafe {
                    links(parent).red = true;
                    links(sibling).red = false;
                }
                self.rotate(parent, !parent_left);
                sibling = unsafe { links(parent).child[sib_dir] };
                if sibling.is_null() {
                    break;
                }
            }
            // Near nephew = sibling's child on the hole's side:
            // hole is the left child (parent_left) → near is child[0].
            let near = unsafe { links(sibling).child[1 - sib_dir] };
            let far = unsafe { links(sibling).child[sib_dir] };
            let near_red = unsafe { is_red(near) };
            let far_red = unsafe { is_red(far) };
            if !near_red && !far_red {
                unsafe {
                    links(sibling).red = true;
                }
                child = parent;
                parent = unsafe { links(parent).parent };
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
                sibling = unsafe { links(parent).child[sib_dir] };
            }
            // Far nephew red (now): terminal rotation + recolor.
            unsafe {
                links(sibling).red = links(parent).red;
                links(parent).red = false;
                let f2 = links(sibling).child[sib_dir];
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
            self.leftmost = core::ptr::null_mut();
            return;
        }
        while !unsafe { links(n).child[0] }.is_null() {
            n = unsafe { links(n).child[0] };
        }
        self.leftmost = n;
    }

    /// Pop the minimum (dispatch). Returns its Thread Arc.
    pub fn pop_min(&mut self) -> Option<crate::tasks::ThreadHandle> {
        let min = self.first()?;
        // SAFETY: the tree holds no Arc; reconstruct a clone from the raw
        // handle pointer without disturbing the strong count
        // (clone + forget nets zero), mirroring tasks::fault_mm_arc.
        let arc = unsafe {
            let a = Arc::from_raw(min);
            let out = a.clone();
            core::mem::forget(a);
            out
        };
        self.erase(min);
        Some(arc)
    }

    pub fn contains(&self, node: NodePtr) -> bool {
        !node.is_null() && unsafe { links(node).in_tree }
    }

    /// In-order successor of a linked node (TEMP-DIAG/pick-skip helper).
    pub fn next(&self, node: NodePtr) -> Option<NodePtr> {
        if node.is_null() {
            return None;
        }
        unsafe {
            let right = links(node).child[1];
            if !right.is_null() {
                let mut cur = right;
                while !links(cur).child[0].is_null() {
                    cur = links(cur).child[0];
                }
                return Some(cur);
            }
            let mut cur = node;
            loop {
                let parent = links(cur).parent;
                if parent.is_null() {
                    return None;
                }
                if core::ptr::eq(links(parent).child[0], cur) {
                    return Some(parent);
                }
                cur = parent;
            }
        }
    }

    /// TEMP-DIAG: collect all linked nodes (iterative, for thread dump).
    pub fn collect_nodes(&self) -> alloc::vec::Vec<NodePtr> {
        // Cap the preallocation: a corrupt len must not turn a debug
        // snapshot into a capacity-overflow panic (growth is amortized).
        let mut out = alloc::vec::Vec::with_capacity(self.len.min(1024));
        if self.root.is_null() {
            return out;
        }
        let mut stack: [NodePtr; 128] = [core::ptr::null_mut(); 128];
        let mut sp = 0usize;
        let mut cur = self.root;
        while !cur.is_null() || sp > 0 {
            while !cur.is_null() {
                if sp >= stack.len() {
                    return out;
                }
                stack[sp] = cur;
                sp += 1;
                cur = unsafe { links(cur).child[0] };
            }
            sp -= 1;
            cur = stack[sp];
            out.push(cur);
            cur = unsafe { links(cur).child[1] };
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::sync::spinlock::SpinLock;
    use crate::tasks::{thread_handle, Process, ThreadHandle};
    use alloc::{sync::Arc, vec::Vec};
    use shared::memory::address::PhysAddr;

    fn handle(id: u64, vruntime: u64) -> ThreadHandle {
        let proc = Arc::new(SpinLock::new(Process::new(id, 0, PhysAddr(0x1000), 128)));
        {
            let mut p = proc.lock();
            p.namespaces.pidns.register(p.pid);
        }
        let mut t = Thread::new(id, proc, 0, 0, 0, 128, 0);
        t.vruntime = vruntime;
        thread_handle(t)
    }

    fn key_of(h: &ThreadHandle) -> (u64, u64) {
        let g = h.lock();
        (g.vruntime, g.id)
    }

    fn node_of(h: &ThreadHandle) -> NodePtr {
        Arc::as_ptr(h)
    }

    fn assert_min(tree: &RbTree, expected: Option<(u64, u64)>) {
        assert!(tree.debug_validate(), "RB invariants violated");
        let got = tree.first().map(|p| {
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

    #[test_case]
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
            let mut tree = RbTree::new();
            let mut live: Vec<ThreadHandle> = Vec::new();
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

    #[test_case]
    fn rb_erase_immediate_successor_preserves_order() {
        // Build a tree and erase nodes with two children, including the
        // case where the in-order successor is the erased node's right
        // child. Validation after each erase catches splice mistakes.
        let mut tree = RbTree::new();
        let mut handles: Vec<ThreadHandle> = Vec::new();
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

    #[test_case]
    fn rb_repeated_min_erase_keeps_leftmost_current() {
        let mut tree = RbTree::new();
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
}

impl RbTree {
    /// Diagnostic invariant check (tests + NMI dump): RB properties,
    /// BST order, parent-link consistency, cached-leftmost accuracy,
    /// and node count. Iterative stack walk; never panics on bad trees
    /// (returns false instead) — safe to call on suspect state.
    pub fn debug_validate(&self) -> bool {
        if self.root.is_null() {
            return self.len == 0 && self.leftmost.is_null();
        }
        unsafe {
            if links(self.root).red || !links(self.root).parent.is_null() {
                return false;
            }
        }
        let mut count = 0usize;
        let mut min_ptr: NodePtr = core::ptr::null();
        // Stack of (node, lo_key, hi_key, parent) with key bounds as
        // (deadline, vruntime, id) triples — the tree's actual key
        // (key_less); validating against (vruntime, id) alone falsely
        // rejects valid trees once deadlines vary (EEVDF).
        let mut stack: [Option<(NodePtr, (u64, u64, u64), (u64, u64, u64), NodePtr)>; 128] =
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
            if !in_tree || !core::ptr::eq(unsafe { links(n).parent }, parent) {
                return false;
            }
            let key = {
                let t = unsafe { thread_of(n) };
                (t.sched_deadline, t.vruntime, t.id)
            };
            if key <= lo || key >= hi {
                return false;
            }
            if min_ptr.is_null() || key < {
                let t = unsafe { thread_of(min_ptr) };
                (t.sched_deadline, t.vruntime, t.id)
            } {
                min_ptr = n;
            }
            count += 1;
            // Red node must have black children.
            if red && (!l[0].is_null() && unsafe { links(l[0]).red }
                || !l[1].is_null() && unsafe { links(l[1]).red })
            {
                return false;
            }
            for dir in 0..2 {
                let c = l[dir];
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

// Second test module (deadline-ordered keys): was a duplicate
// `mod tests`, which broke host `cargo test` compilation outright.
#[cfg(test)]
mod tests_deadline {
    use super::*;
    use alloc::sync::Arc;
    fn handle(id: u64, vruntime: u64) -> ThreadHandle {
        let proc = Arc::new(SpinLock::new(crate::tasks::Process::new(id, 0, shared::memory::address::PhysAddr(0x1000), 128)));
        {
            let mut p = proc.lock();
            p.namespaces.pidns.register(p.pid);
        }
        let mut t = Thread::new(id, proc, 0, 0, 0, 128, 0);
        t.vruntime = vruntime;
        crate::tasks::thread_handle(t)
    }
    fn key_of(h: &ThreadHandle) -> (u64, u64) { let g = h.lock(); (g.vruntime, g.id) }
    fn node_of(h: &ThreadHandle) -> NodePtr { Arc::as_ptr(h) }

    #[test_case]
    fn model_matches_oracle() {
        let mut state = 0x243f6a8885a308d3u64;
        let mut next = move || { state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (state >> 33) as u32 };
        for round in 0..40u32 {
            let mut tree = RbTree::new();
            let mut live: Vec<ThreadHandle> = Vec::new();
            let mut oracle: Vec<(u64, u64)> = Vec::new();
            let mut history: Vec<String> = Vec::new();
            for step in 0..80 {
                if live.is_empty() || next() % 3 != 0 {
                    let id = (next() % 1000) as u64 + 1;
                    if oracle.iter().any(|&(_, oid)| oid == id) { continue; }
                    let vruntime = (next() % 1000) as u64;
                    let h = handle(id, vruntime);
                    unsafe { tree.insert(node_of(&h)) };
                    history.push(format!("I({vruntime},{id})"));
                    oracle.push((vruntime, id)); oracle.sort_unstable(); live.push(h);
                    if !tree.debug_validate() { panic!("round {round} step {step}: invalid after INSERT vr={vruntime} id={id} history={history:?}"); }
                } else {
                    let idx = (next() as usize) % live.len();
                    let h = live.swap_remove(idx);
                    let key = key_of(&h);
                    tree.erase(node_of(&h));
                    history.push(format!("E({},{})", key.0, key.1));
                    oracle.retain(|&k| k != key);
                    if !tree.debug_validate() { panic!("round {round} step {step}: invalid after ERASE key={key:?} history={history:?}"); }
                }
                assert_eq!(tree.len(), oracle.len(), "round {round}: len");
                let expect = oracle.first().copied();
                let got = tree.first().map(|p| { let a = unsafe { let a = Arc::from_raw(p); let o = a.clone(); std::mem::forget(a); o }; key_of(&a) });
                assert_eq!(got, expect, "round {round}: leftmost");
            }
            while let Some(k) = oracle.first().copied() {
                if round == 0 {
                    eprintln!("pre-pop {k:?} valid={} shape={}", tree.debug_validate(), tree.dump_shape());
                }
                let popped = tree.pop_min().expect("non-empty");
                assert_eq!(key_of(&popped), k);
                oracle.remove(0);
                if !tree.debug_validate() {
                    panic!("drain invalid after popping {k:?} round={round} shape={}", tree.dump_shape());
                }
            }
            assert!(tree.is_empty());
        }
    }

    #[test_case]
    fn erase_two_children_successor_cases() {
        let mut tree = RbTree::new();
        let mut handles: Vec<ThreadHandle> = Vec::new();
        for (id, vr) in [(1,500),(2,250),(3,750),(4,125),(5,375),(6,625),(7,875),(8,625)] {
            let h = handle(id, vr);
            unsafe { tree.insert(node_of(&h)) };
            assert!(tree.debug_validate(), "after insert {id}");
            handles.push(h);
        }
        let mut expected: Vec<(u64,u64)> = handles.iter().map(key_of).collect();
        expected.sort_unstable();
        for &idx in &[3usize,0,6,1,7,2,5,4] {
            let h = handles[idx].clone();
            let key = key_of(&h);
            tree.erase(node_of(&h));
            expected.retain(|&k| k != key);
            assert!(tree.debug_validate(), "after erase {key:?}");
            assert_eq!(tree.len(), expected.len());
        }
        assert!(tree.is_empty());
    }
}


//! `fs-core` — the pure, host-testable core of DragOS's filesystem,
//! mount, and namespace logic.
//!
//! # Why a separate crate
//!
//! The kernel's `fs` module mixes pure path/mount/id-map *arithmetic* with
//! kernel-internal types (`vfs::FileNode`, `SpinLock`, `current_thread`).
//! That mix has two costs, both of which this crate removes:
//!
//!   1. **No host-side testing.** The pure logic can only be exercised by a
//!      full QEMU boot, so a regression in mount-table repointing or path
//!      canonicalization is expensive to catch.
//!   2. **No formal-model surface.** `AGENTS.md` §10 demands determinism and a
//!      traceable execution trail; the invariants of path resolution and
//!      mount matching are exactly the kind of thing a Verus model should pin.
//!      A model needs a small, dependency-free piece of code to state
//!      invariants about.
//!
//! This crate is `no_std`, alloc-only, and depends on nothing. The kernel
//! delegates its pure operations here and keeps the vfs/ABI glue in the
//! `kernel` crate.
//!
//! # What lives here
//!
//! - [`path`] — canonical path resolution (`/`, `.`, `..`, `//`).
//! - [`mount`] — mount-table "longest prefix wins" matching.
//! - [`idmap`] — user/group namespace id maps (uid_map/gid_map extents).
//! - [`pidns`] — pid namespace translation.
#![no_std]

extern crate alloc;

pub mod idmap;
pub mod mount;
pub mod path;
pub mod pidns;

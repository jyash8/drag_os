# DragOS vs Linux — Memory Management / Faults Differences

> Companion to `docs/linux-vs-dragos-compatibility.md`. Covers `mmap`, `mprotect`,
> `madvise`, `mremap`, page faults, and COW semantics.

## CRITICAL / HIGH

### MM-H1. File-backed `mmap` does not go through `sys_mmap`
`sys_mmap` (`crates/kernel/src/arch/x86_64/syscalls/mem.rs` 3–58) returns `EINVAL` unless
`MAP_ANONYMOUS` or `MAP_DEVICE` is set — **`MAP_FILE` is rejected**.

File-backed mmap is handled by a *separate* dispatch arm in `mod.rs` (~line 572–693)
that:
1. translates hostmem-window offsets via `virtgpu::hostmem_translate`,
2. resolves dumb-buffer/guest-backed ranges via `resolve_dumb_mmap`,
3. resolves PRIME `dma-buf` fds via the process fd table → `VNode::DmaBuf`,
4. otherwise falls back to `memory::filemmap::mmap_file`.

Linux: `sys_mmap` (fs/mmap.c) handles anonymous, file-backed, shared, private,
MAP_FIXED, MAP_POPULATE, MAP_NONBLOCK etc. in one path, with the file being opened
and its `mmap` file-ops invoked.

**Impact:** file-backed mmap via `mmap(fd, MAP_SHARED|MAP_FILE, ...)` still works
through the dedicated arm (which is how virtio-gpu dumb buffers are mmap'd), but any
code path that goes through the generic `sys_mmap` with `MAP_FILE` gets `EINVAL`. More
importantly: **there is no `MAP_SHARED` vs `MAP_PRIVATE` copy-on-write distinction at
the `mmap` layer** — the file-backed path records a VMA but the demand-fault path
(space.rs via filemmap) handles pages differently from Linux's shared/private split.

### MM-H2. `mprotect` lacks COW/copy semantics
`sys_mprotect` (mem.rs) calls `mapper.update_prot_4k` + `invlpg` per page but does not
perform copy-on-write for `MAP_PRIVATE` shared pages becoming writable. Linux's
`mprotect` handles `PROT_WRITE` on shared/private mappings, faults COW pages, and may
reject combinations. DragOS unconditionally sets the protection.

**Impact:** programs that `mprotect(PROT_WRITE)` a shared/private mapping expecting COW
behavior may write to shared physical frames — silent cross-process corruption.

### MM-M1. `madvise` limited
`sys_madvise` (mem.rs 28) is dispatched but the file does not define `sys_madvise` body
in the excerpt reviewed — need to verify coverage of `MADV_DONTNEED`/`MADV_FREE`/`MADV_WILLNEED`.
Linux uses these for cache management and transparent huge page promotion; missing or
no-op madvise can cause suboptimal memory pressure behavior in browsers, DBs.

### MM-M2. Page-fault path differs from Linux
User page faults (`interrupts.rs` 374) go through `filemmap::dispatch_demand_fault` for
file-backed pages and `space.rs` demand-fault for anonymous pages. Linux's
`mm/fault.c::handle_mm_fault` walks the VMA, does `handle_pte_fault`, does COW on
shared writable faults, handles stack growth, NUMA, and `VM_FAULT_SIGBUS`/`VM_FAULT_SIGSEGV`
distinction precisely. DragOS signals SIGSEGV on all user faults (correct death codes,
but no `SIGBUS` distinction, no stack-growth heuristics).

### MM-M3. Anonymous mmap always uses demand-zero, no `MAP_HUGETLB`/`MAP_STACK`/`MAP_GROWSDOWN`
The VMA kind is always `Anonymous`; `MAP_STACK`, `MAP_GROWSDOWN`, `MAP_HUGETLB` ignored.
No huge-page support. No automatic stack extension below a guard page — if the stack
grows past its initial VMA it faults SIGSEGV rather than growing.

### MM-M4. No automatic stack growth
`prepare_user_stack` (`elf/loader.rs` 400–406) registers a fixed 8MB stack VMA at
`0x00007FFFFFFFF000`. If user code grows the stack past this region, the access
faults as SIGSEGV instead of growing the mapping. Linux grows the stack on demand
below a guard page (`expand_stack` in `mm/mmap.c`).

**Severity: MEDIUM** — deep recursion or large stack allocations crash instead of
expanding; programs using `alloca()` heavily or with big stack frames may fault.

### MM-M5. `madvise` body not fully verified
`sys_madvise` is dispatched (syscall 28) but coverage of `MADV_DONTNEED`/`MADV_FREE`/
`MADV_WILLNEED`/`MADV_HUGEPAGE` is not confirmed. Linux uses these for cache
management, transparent huge page promotion, and memory-pressure hints; missing or
no-op madvise causes suboptimal behavior in browsers, databases, and allocators.

**Severity: MEDIUM** — browsers and memory-intensive allocators call madvise;
no-op behavior is harmless but suboptimal under memory pressure.

## Verified-correct

- **Demand paging**: anonymous pages are zero-filled on demand (`map_demand_range`), not pre-allocated.
- **`mremap`** (syscall 25): implemented; can move/resize VMAs.
- **`mlock`/`mlockall`/`munlock`/`mlock2`**: implemented (syscalls 149/150/151/325).
- **`munmap`** (11): implemented; frees VMAs and pages.
- **`brk`** (12): implemented.
- **Page fault → SIGSEGV with correct death code** (139 = 128+11): verified via the arch/x86 page-fault handler with swapgs on entry/exit.
- **Memory barriers** around page-table updates consistent with x86 (TLB shootdown via `invlpg`, cross-core shootdown not yet implemented — see HANDOFF task 1).

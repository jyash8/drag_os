//! Runtime device-resource (devres) helpers plus C list primitives used by
//! upstream drivers (`devm_kcalloc`, `devm_gen_pool_create`,
//! `devm_arch_phys_wc_add`, `list_del`).
//!
//! Resources are keyed by the owning `struct device *`. They are released in
//! reverse registration order by [`devm_release_all`] (called when a driver
//! probe fails or a device is removed). `devm_drm_dev_alloc` records its
//! driver container here too, so the container is freed with the device.

use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void};

use crate::linuxkpi::genalloc::{GenPool, gen_pool_create, gen_pool_destroy};
use crate::sync::spinlock::SpinLock;

const EINVAL: c_int = 22;
const ENOMEM: c_int = 12;

enum DevresKind {
    Mem(*mut u8),
    GenPool(*mut GenPool),
    WcRegion { base: usize, size: usize },
}

struct DevresEntry {
    dev: usize,
    kind: DevresKind,
}

// SAFETY: entries are only accessed under `DEVRES` (a leaf spinlock); the
// raw pointer payloads are owned resources released by `devm_release_all`.
unsafe impl Send for DevresEntry {}

static DEVRES: SpinLock<Vec<DevresEntry>> = SpinLock::named("KPI_DEVRES", Vec::new());

/// Register an owned heap allocation for `dev`.
pub fn record_mem(dev: *mut c_void, ptr: *mut u8) {
    if dev.is_null() || ptr.is_null() {
        return;
    }
    DEVRES.lock().push(DevresEntry {
        dev: dev as usize,
        kind: DevresKind::Mem(ptr),
    });
}

fn release_kind(kind: DevresKind) {
    match kind {
        DevresKind::Mem(ptr) => {
            // SAFETY: allocated by `kcalloc`/`kzalloc` and owned by devres.
            unsafe { ::linuxkpi::kfree(ptr) }
        }
        DevresKind::GenPool(pool) => {
            if !pool.is_null() {
                // SAFETY: created by `gen_pool_create`, exclusively owned.
                unsafe { gen_pool_destroy(pool) }
            }
        }
        DevresKind::WcRegion { .. } => {}
    }
}

/// Release every resource bound to `dev`, newest first.
pub fn devm_release_all(dev: *mut c_void) {
    if dev.is_null() {
        return;
    }
    let key = dev as usize;
    let mut released: Vec<DevresKind> = Vec::new();
    {
        let mut table = DEVRES.lock();
        let mut i = table.len();
        while i > 0 {
            i -= 1;
            if table[i].dev == key {
                let entry = table.remove(i);
                released.push(entry.kind);
            }
        }
    }
    for kind in released {
        release_kind(kind);
    }
}

/// Number of live WC ranges (diagnostic/test helper).
pub fn wc_region_count() -> usize {
    DEVRES
        .lock()
        .iter()
        .filter(|e| matches!(e.kind, DevresKind::WcRegion { .. }))
        .count()
}

/// `void *devm_kcalloc(dev, n, size, flags)` — zeroed memory owned by `dev`.
#[unsafe(no_mangle)]
pub extern "C" fn devm_kcalloc(
    dev: *mut c_void,
    n: usize,
    size: usize,
    flags: u32,
) -> *mut c_void {
    if dev.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: delegates to the LinuxKPI kcalloc implementation.
    let ptr = unsafe { ::linuxkpi::kcalloc(n, size, flags) };
    if ptr.is_null() {
        return core::ptr::null_mut();
    }
    record_mem(dev, ptr);
    ptr as *mut c_void
}

/// `struct gen_pool *devm_gen_pool_create(dev, order, nid, name)` — pool
/// destroyed together with `dev`. On failure returns `ERR_PTR(-errno)`.
#[unsafe(no_mangle)]
pub extern "C" fn devm_gen_pool_create(
    dev: *mut c_void,
    min_alloc_order: c_int,
    nid: c_int,
    _name: *const c_char,
) -> *mut GenPool {
    if dev.is_null() || !(0..=31).contains(&min_alloc_order) {
        return (-EINVAL as isize) as *mut GenPool;
    }
    // SAFETY: gen_pool_create only allocates a new pool object.
    let pool = unsafe { gen_pool_create(min_alloc_order, nid) };
    if pool.is_null() {
        return (-ENOMEM as isize) as *mut GenPool;
    }
    DEVRES.lock().push(DevresEntry {
        dev: dev as usize,
        kind: DevresKind::GenPool(pool),
    });
    pool
}

/// `int devm_arch_phys_wc_add(dev, base, size)` — register a write-combining
/// physical range owned by `dev`.
///
/// DragOS has no MTRR/PAT programming interface yet, so the range is tracked
/// and released through devres; the mapping itself stays uncached (`ioremap`
/// contract). Returns 0 on success or `-EINVAL` for bad arguments.
#[unsafe(no_mangle)]
pub extern "C" fn devm_arch_phys_wc_add(
    dev: *mut c_void,
    base: usize,
    size: usize,
) -> c_int {
    if dev.is_null() || size == 0 || base.checked_add(size).is_none() {
        return -EINVAL;
    }
    DEVRES.lock().push(DevresEntry {
        dev: dev as usize,
        kind: DevresKind::WcRegion { base, size },
    });
    crate::dprintln!("[kpi-devres] wc range {:#x}+{:#x}", base, size);
    0
}

#[repr(C)]
struct ListHead {
    next: *mut ListHead,
    prev: *mut ListHead,
}

/// `void list_del(struct list_head *entry)` — unlink a doubly-linked node.
#[unsafe(no_mangle)]
pub extern "C" fn list_del(entry: *mut c_void) {
    if entry.is_null() {
        return;
    }
    let entry = entry as *mut ListHead;
    // SAFETY: caller passes a live list node. An unlinked/zeroed node is
    // repaired to a self-loop instead of dereferencing null neighbours.
    unsafe {
        let next = (*entry).next;
        let prev = (*entry).prev;
        if next.is_null() || prev.is_null() {
            (*entry).next = entry;
            (*entry).prev = entry;
            return;
        }
        (*prev).next = next;
        (*next).prev = prev;
        (*entry).next = entry;
        (*entry).prev = entry;
    }
}

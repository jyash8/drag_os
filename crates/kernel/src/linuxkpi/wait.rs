//! Kernel-side definition for `include/linux/wait.h`:
//! `init_waitqueue_head` over the header's skeleton layout
//! (`wait_queue_head_t` = one `list_head`, no lock field yet — see
//! wait.h). The declared surface today is the struct plus this
//! initializer only: no `wake_up`/`wait_event` is declared, so no
//! caller can wait on a head yet (compile-time loud, never fake).
//! Initialisation is therefore exactly `INIT_LIST_HEAD` semantics
//! (list.h): the head self-links as an empty list. Real parking
//! needs a header lock/waiter growth plus a `PendingBlock` variant
//! (parent-owned `tasks/wait.rs`/`smp.rs`) — future work, not
//! claimed here. See the KPI prep draft for the full reasoning.

/// Mirror of `struct list_head` (list.h), field-for-field.
#[repr(C)]
pub struct ListHead {
    pub next: *mut ListHead,
    pub prev: *mut ListHead,
}

/// Mirror of `wait_queue_head_t` (wait.h), field-for-field.
#[repr(C)]
pub struct WaitQueueHead {
    pub head: ListHead,
}

const _: () = {
    assert!(core::mem::size_of::<ListHead>() == 16);
    assert!(core::mem::align_of::<ListHead>() == 8);
    assert!(core::mem::offset_of!(ListHead, next) == 0);
    assert!(core::mem::offset_of!(ListHead, prev) == 8);
    assert!(core::mem::size_of::<WaitQueueHead>() == 16);
    assert!(core::mem::align_of::<WaitQueueHead>() == 8);
    assert!(core::mem::offset_of!(WaitQueueHead, head) == 0);
};

/// `void init_waitqueue_head(wait_queue_head_t *queue)` (wait.h) —
/// initialise `queue` as an empty wait queue (self-linked head).
/// Panics on NULL (void return: no error channel — the same pinned
/// convention as `pci_unregister_driver`/`unregister_netdev`).
///
/// # Safety (caller contract, per the header)
/// `queue` must address a live `wait_queue_head_t` the caller
/// exclusively owns for the call (initialisation is not safe to race
/// with concurrent use, as in Linux).
#[unsafe(no_mangle)]
pub extern "C" fn init_waitqueue_head(queue: *mut WaitQueueHead) {
    if queue.is_null() {
        panic!("linuxkpi: init_waitqueue_head(NULL)");
    }
    // SAFETY: per the caller contract above, `queue` is live and
    // exclusively owned for this call; `WaitQueueHead.head` is at
    // offset 0 (asserted above), so `queue as *mut ListHead` is the
    // address of the head field. `addr_of_mut!` field writes avoid
    // forming a reference to the caller's struct.
    unsafe {
        let head = queue as *mut ListHead;
        core::ptr::addr_of_mut!((*queue).head.next).write(head);
        core::ptr::addr_of_mut!((*queue).head.prev).write(head);
    }
}

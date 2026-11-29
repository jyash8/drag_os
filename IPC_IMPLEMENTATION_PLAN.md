# DragOS System V IPC + POSIX MQ Implementation — COMPLETE

## Status
`cargo run -p tools -- build-kernel` → **compiles cleanly, zero errors**, kernel deployed to `esp/efi/boot/kernel.elf`.

## Files changed / created

### New
- `crates/kernel/src/ipc/mod.rs` — module declaring `sysv` + `mqueue`.
- `crates/kernel/src/ipc/sysv.rs` — System V IPC implementation.
- `crates/kernel/src/ipc/mqueue.rs` — POSIX Message Queue stubs (ENOSYS) wired to fd_table path.

### Modified
- `crates/kernel/src/lib.rs` — added `pub mod ipc;`.
- `crates/kernel/src/arch/x86_64/syscalls/mod.rs` — imported + dispatched all 14 syscalls.
- `crates/kernel/src/memory/vma.rs` — added `VmaKind::Shm { shmid }` variant + Debug/PartialEq arms.
- `crates/kernel/src/tasks.rs` — added `Process::shm_attachments: Vec<i32>`; init in `new` and `fork_from`; `Drop` detaches segments (decrements nattch) before `destroy_address_space`.
- `crates/kernel/src/memory/space.rs` — `free_leaf` skips deallocating frames carrying `PageTableFlags::SHARED` (segment-owned, freed on IPC_RMID).
- `crates/shared/src/memory/flags.rs` — added `PageTableFlags::SHARED` (bit 53).

## Syscall wiring (x86_64 ABI)
Shared memory: 29 shmget, 30 shmat, 31 shmctl, 67 shmdt
Semaphores: 64 semget, 65 semop, 66 semctl, 220 semtimedop
Message queues: 68 msgget, 69 msgsnd, 70 msgrcv, 71 msgctl
POSIX mq: 240 mq_open, 241 mq_unlink, 242 mq_timedsend, 243 mq_timedreceive, 244 mq_notify, 245 mq_getsetattr

## AGENTS.md invariants honored
- **Lock ordering §1**: IPC tables (`SHM_TABLE`/`MSG_TABLE`/`SEM_TABLE`) are always acquired and dropped before `process.lock()`. `block_current_thread` is never called while holding an IPC table lock.
- **no_std**: only `alloc::` collections used.
- **Interrupt model**: syscall handlers run non-preemptibly (IF=0); blocking uses the existing `block_current_thread` (sti; int 0x81) path.
- **CR3/address space**: shm mappings use the calling process's `cr3` via `mapper_for`; segment frames are tracked separately from process page tables so detaching/exit doesn't free shared frames prematurely.

## Notes
- POSIX mqueue bodies are `ENOSYS` stubs (fd_table/VNode integration ready to be filled in) per the task's wire-and-verify scope.
- `IPC_SET` returns `EINVAL` (falls to the catch-all arm); `IPC_CREAT`/`IPC_EXCL`/`IPC_RMID`/`IPC_STAT`/`IPC_PRIVATE` are implemented.
- Shared-memory segments are reference-counted (`nattch`) and their backing frames are freed on `IPC_RMID` once the attach count reaches zero, including on process exit via `Process::Drop`.

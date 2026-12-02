# DragOS vs Linux — Virtio / PCI Transport Differences

> Companion to `docs/linux-vs-dragos-compatibility.md`.

## Verified-correct

- **Ring layout** matches Linux split-ring exactly:
  - `VirtqDesc` = `{addr: u64, len: u32, flags: u16, next: u16}` = 16 bytes = `struct vring_desc`.
  - Avail ring = `4 + 2*size` bytes (flags + idx + ring) = `struct vring_avail`.
  - Used ring = `4 + 8*size` bytes (flags + idx + `{id,len}` elems) = `struct vring_used`.
- **Memory barriers** correct:
  - `push_at`/`post_buffer` do `fence(Ordering::Release)` between writing the descriptor + avail slot and incrementing `avail_idx` (matches `virtio_wmb()` in `virtqueue_add_split`).
  - `try_pop_used`/`consume_used_until` do `fence(Ordering::Acquire)` after reading `used_idx` (matches `virtio_rmb()`).
- **Feature negotiation** correct (`crates/kernel/src/drivers/virtio/gpu.rs` 640–736):
  - Reads device feature select 0 and 1; requires `VIRTIO_F_VERSION_1`.
  - Negotiates `VIRTIO_GPU_F_VIRGL | RESOURCE_BLOB | EDID | BLOB_ALIGNMENT` via the unit-tested `negotiate()` (masks to what the device actually offers — no over-claiming).
  - Proper `STATUS_FEATURES_OK` handshake; enables queues before `STATUS_DRIVER_OK`.
- **The `wait()` id==0 assertion** is correct by design: it is only used by the legacy synchronous net/block path which always uses head 0; the GPU path uses `wait_for`+`consume_used_until` which handles arbitrary descriptor heads.

## Divergence

### VIRTIO-M1. Polling vs interrupt-driven completion
`wait()`/`wait_for()` spin up to 100M iterations rather than using used-ring notifications/interrupts like Linux's `virtqueue_get_buf` + worker. This is a CPU-burn/performance issue (can starve other work during long GPU submits) and compounds the synchronous `submit_3d` with interrupts masked (see DRM section). Not a correctness bug in the ring itself.

## Verdict
The virtio transport is largely faithful to Linux — no ring-layout, barrier, or feature-negotiation bug. The real weakness is the CPU-spin completion model coupled with synchronous submit.

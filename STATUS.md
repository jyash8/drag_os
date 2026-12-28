# STATUS — DragOS (living snapshot, ≤50 lines; detail in docs/TODO.md)

## Current State
- **Browser sandbox:** `chromium_fedora_probe` PASS (13.92s, full sandbox); `firefox_sandbox` launches the full process tree and gets HTTP/2 200 with 0 seccomp violations (screenshot/exit still exceeds 60s wait).
- **Verified earlier:** demand-paged `execve`, IRQ-safe `SpinLock`s, unified `pid`/`tid`, `LOCKDEP COUNT = 0`, all network/sandbox probes passing.
- **mywima workflow:** PASS (`fm_mini`, `edit_mini`, `foot`; `FM_MAPPED`, `EDIT_MAPPED`, `WORKFLOW_DONE=1`). `demand_probe` and `swap_probe` PASS. `tools build-fs` runs the full `scripts/build-fs.sh` staging path.
- **LinuxKPI DRM + storage (2026-12-28):** runtime devres/DRM shims replace inline header shims; `oracle-vboxvideo` builds and live-links all 9 upstream objects (87/87 archive symbols resolved, 0 missing) and registers `80ee:beef`. Multi-disk registry, MBR/GPT/backup-GPT/extended partitions, `/dev` block nodes, `BLKGETSIZE64`/`BLKSSZGET`, and `/dev`/`PARTUUID=`/`UUID=` mounts are guest-verified: `disk_probe` PASS (`DISK_PASS`, `DISK_RC=0`); `vfat_probe`, `ext4_rw`, `usb_storage_probe` PASS. Details: `docs/linuxkpi-drm-and-storage.md`.
- **ext4 durability:** mount-time JBD2 replay applies committed uncheckpointed journal tx; idle deferred writeback drains dirty MAP_SHARED pages. Logs: `artifacts/ext4work/`.
- **OOM + swap:** `oom_stress_probe`, `swap_probe`, `oom_swap_probe` PASS. Swap over a preallocated ext4 swap file works through `swapon`/`swapoff`, `MADV_PAGEOUT`, swap-in faults, fork, unmap/exit teardown, and allocation-failure reclaim.
- **Power:** S3 suspend/resume and C1/C2/C3 idle verified (`eventfd_basic` PASS, SMP=4).
- **Verus:** Landlock (16/0), cgroup (15/0), demand exec (13/0), OOM (29/0) verified; pins green (`verify-verus-pins.sh` 80/80, `verify-drm-pins.sh` 58/59 + macro-absent).
- **Host unit tests:** `cargo test -p kernel-host-test` passes (20 Landlock + 10 cgroup).

## Not done / open
1. Monitor `space.rs:1933` SAME-CPU REENTRY (diagnostic armed, 0 hits this session).
2. Firefox RDD sandbox fd `-1`: kernel SCM_RIGHTS verified working; root cause is Firefox-side (ff159) or QEMU network timeout.
3. Sandboxed `mywima_chromium` without `--no-sandbox` passed manually; test change was reverted.
4. `vboxvideo` runtime probe/modesetting is not hardware-tested (QEMU has no `80ee:beef`).
5. Laptop drivers and 3D acceleration remain future work (Intel VMD/ECAM, r8169 glue, iwlwifi, SOF, i2c-designware, battery/backlight/thermal/lid, VMSVGA/i915/nouveau).

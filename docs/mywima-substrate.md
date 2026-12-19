# mywima substrate findings (2026-12-17, extended 2026-12-18)

Thirteen kernel/build facts the mywima compositor depends on, verified by
reading the current tree. Line references are to this tree; no runtime claim
is made unless the code comment it rests on is cited.

## 1. ext4 fast symlinks are strictly shorter than 60 bytes

- Read path: `crates/kernel/src/fs/ext4/mod.rs:1688-1699` (guard at `:1695`).
- Overwrite path: `mod.rs:2157-2166`.
- Create path: `mod.rs:2730-2747` (`if target_path.len() < 60` at `:2734`).

ext4 stores a symlink target inline in the inode's 60-byte `i_block` array only
when the target is strictly shorter than 60 bytes. At exactly 60 the symlink is
a *slow* symlink: `i_block` holds block pointers (here, an extent header), not
the target string. The reader must therefore use `< 60`; a `<= 60` comparison
interprets block-pointer bytes as a path and resolves a garbage name. The
comment records the observed symptom: fontconfig logging "partial character"
for every `/etc/fonts/conf.d` entry whose target is exactly 60 bytes. The
inline-data branch just below (`:1701-1711`) is a different case and keeps
`file_size <= 60`, because inline data legitimately fills the whole body.

## 2. DRM master is per open file, not per pid

- Fields: `crates/kernel/src/drivers/drm/types.rs:540-548` (`master_pid`,
  `master_file`), initialized `:596-597`.
- Dispatch: `crates/kernel/src/drivers/drm/mod.rs:1127-1128` passes the
  caller's `file_id` to `handle_set_master` / `handle_drop_master`.
- Check: `mod.rs:4714-4722` `is_current_master` compares `master_file` to the
  caller's `file_id`; `mod.rs:4777-4809` SET_MASTER; `mod.rs:4811-4839`
  DROP_MASTER; `mod.rs:2119-2122` ALLOW_MODESET gate returns EPERM.
- Identity: `VNode::DrmDevice { minor, file_id }`
  (`crates/kernel/src/fs/vfs.rs:499`) with a fresh id minted per open
  (`crates/kernel/src/fs/mod.rs:634,637`, `next_drm_file_id()`).

`file_id` belongs to the open file description, so it survives fd passing
(seatd -> compositor via SCM_RIGHTS), dup and fork: the receiver is master
because it holds the same open file. A pid-based record instead attributes
master to whichever process called SET_MASTER, so the compositor's
ALLOW_MODESET commits are rejected EPERM. `master_pid` is kept only for
exit-time VT-restore attribution and is refreshed on a SET_MASTER no-op
(`mod.rs:4791-4797`); permission decisions must use `master_file`.

## 3. DEBUGCON prints are interrupt-atomic

- `crates/kernel/src/debugcon.rs:42-85`; interrupts are masked for the whole
  print at `:52-58` (`pushfq; cli`, `sti` restored at `:82-84`), same-CPU
  nesting bypasses the spin at `:59-70`, lock/write/release at `:71-84`.

The port lock is a leaf only in the sense that its holder takes nothing else.
A holder printing from thread context can be interrupted by a handler that
takes another lock, while a CPU holding that lock prints: an AB-BA cycle. With
IF=0 the holder always makes progress on its own CPU, so the cycle cannot form.
The comment at `:44-51` records the observed SPIN DEADLOCK on `CPUS[1]` between
the tick's print and `wake_midpark_cpus` on the initiating CPU. Same-CPU
nesting writes through rather than spinning, because a blocking lock there is
self-deadlock.

## 4. `wake_midpark_cpus` probes the Thread lock with `try_lock` only

- `crates/kernel/src/tasks/wait.rs:604-633`; `try_lock` at `:619`, rationale
  `:610-618`.

The wake path walks `CPUS[k]` slots and clears `pending_block` on mid-park
current threads. The Thread lock must be probed, never blocked on: the current
thread may be the caller itself (a wake path that already holds its own Thread
lock, or an IRQ-driven wake interrupting a thread that holds it across a
park), and a blocking lock there is same-CPU reentry on a non-reentrant
SpinLock. A try_lock miss is safe: clearing `pending_block` is an optimization;
the park branch's register-then-recheck resumes on the changed wake sequence
anyway.

## 5. epoll wait must rescan when a nested epoll fd is watched

- `crates/kernel/src/arch/x86_64/syscalls/epoll.rs:217-232`
  (`is_nested_epoll_fd` and rationale), sticky flags `:1101-1105`, generation
  gate `:1115-1123` (`activity_gen == last_scan_gen && !has_timerfd &&
  !has_nested_epoll` skips the scan), per-scan recomputation `:1148-1149`.

`FD_ACTIVITY_GEN` is bumped only by DragOS wake paths. A nested epoll
instance's readability changes inside the inner instance (libinput queueing
DEVICE_ADDED) without any such bump. So a watched epoll fd must force a full
readiness rescan on every park wake, exactly like a timerfd (whose readiness
is clock-derived), and the flag is sticky. Without it, one empty scan records
`last_scan_gen` and the waiter re-parks forever: the inner fd is readable to
`poll`, but the compositor callback is never called and there is no input.

## 6. The KMS in-fence is waited before an atomic commit applies

- Collect: `crates/kernel/src/drivers/drm/mod.rs:2217-2220`; IN_FENCE_FD
  parsing (the `-1` "no fence" sentinel is skipped) `:2289-2300`.
- Wait site: `mod.rs:2436-2450` -- before the state commit, 5 s bounded wait,
  failure returns EBUSY, the fd is deliberately not closed.
- Waiter: `crates/kernel/src/drivers/drm/virtgpu_submit.rs:474-487`
  (`wait_in_fence_fd`: sync_file fence, syncobj point 0, eventfd; else
  EINVAL), parking in bounded slices `:329-344`.

The 3D draws that fill a scanout buffer travel the render context, while the
scanout/flush travels the control queue: they are independent, so the host can
process the flush before the draws complete and present a stale (black)
buffer. Waiting the plane in-fence before the commit takes effect orders the
two. Accepting the fd and dropping it made that ordering invisible and
unfixable from userspace. A failed wait is EBUSY (userspace retries), never a
silent proceed; the kernel does not close the fd because it never consumed it
-- the compositor owns and closes it.

## 7. Image staging: fonts and `conf.default`, and the symlink whitespace guard

- Staging: `scripts/build-fs.sh:254-268` -- fonts copied to
  `/usr/share/fonts`, `/usr/share/fontconfig/conf.default` staged at
  `:260-264`, `.uuid` files at `:265-268`.
- disk.img sync: `build-fs.sh:2482-2506` (fonts and `conf.default` written
  with debugfs) and the second font block `:3116-3137`.
- Generic symlink reconciliation: `build-fs.sh:3497-3525`; whitespace checks
  on path and target separately at `:3510-3515`.

Staging into `$STAGING` is not enough. The `/etc/fonts/conf.d` entries are
symlinks into `/usr/share/fontconfig/conf.default`, and the disk-image sync
only copies what it names explicitly, so fonts and `conf.default` must be
written to `disk.img` or every conf.d entry dangles and the guest boots with
no usable fonts (fontconfig falls back, and foot's metrics degrade to
`num_rows=0`, so its window is never mapped). The reconciliation batch is
space-delimited (`rm /%s` / `symlink /%s %s`), so it must reject whitespace in
the *path* and in the *target* with two separate tests; a combined check that
is always true lets a space-containing target be split into wrong debugfs
arguments. `STATUS.md:17-19` records that both the missing font sync and the
always-true whitespace check were fixed in this script.

## 8. Console login is the session gate

- Staging: `scripts/build-fs.sh:980-982` installs `userspace/login/20-login.toml`
  as `/etc/draginit/20-login.toml` and deletes `20-mywima`/`25-foot`; `:1029`,
  `:1072` suppress the fallback foot/firefox units; the disk.img sync removes
  the stale units at `:2519-2526`.
- Auth and drop: `userspace/login/login.c:125-166` (shadow hash, locked hashes
  fail closed `:139-143`, exact `crypt(3)` compare), `:249-264` (initgroups,
  fail-closed `setgroups`, then `setgid` before `setuid`).
- Session: `login.c:275-277` execs `/usr/bin/start-session`;
  `userspace/login/start-session.sh:71` starts `mywima --kms`, `:111` foot.

The compositor now runs as the authenticated account, not a fixed uid-1000
daemon. Supplementary groups must go before the uid change: a leftover group 0
still reads `/etc/shadow` (root:root 0640, comment `login.c:249-252`), and
`setgid` after `setuid` fails. The image sync only writes files, so a stale
`25-foot.toml` would start foot with no session (`build-fs.sh:2519-2521`).

## 9. Tty dispatch wakes readers on every action

- `crates/kernel/src/tty/mod.rs:712-737`; the signal arm is `:713-728`,
  `wake_keyboard_waiters()` runs unconditionally at `:729-736`.

A canonical line becomes readable only when Enter moves it into `Tty::queue`;
until then the reader is parked on the keyboard wait queue. Waking only for
`Action::Signal` left login parked after "root\n" was delivered, so the USB
keyboard's Enter looked dead -- the COM1 path had its own extra wake via
`service_com1_wakeups` (`:732-734`). Readers re-check their queue, so a
spurious wake is harmless.

## 10. A tty write repaints its VT

- `crates/kernel/src/fs/vfs.rs:947-953`: `Vt::write_str` fills the cell
  buffer, then `WRITER.lock().flush_vt(target)` paints it after the VT lock is
  released. The line-discipline echo path does the same at `tty/mod.rs:411`.

`write(2)` to a `TtyDevice` only mutates cells; painting is `flush_vt`'s job.
Without the flush, login's prompt sat in the buffer, invisible, until some
unrelated kernel print happened to flush the VT.

## 11. TOSTOP gates background tty writes

- `crates/kernel/src/arch/x86_64/syscalls/mod.rs:423-463`; `TOSTOP` is
  `c_oflag` bit 0x100 (`:453`), checked first at `:454-456`; only then is the
  foreground pgrp compared (`:457-460`) and SIGTTOU applied (`:461`).
- Applied by the `TtyDevice` write arm, `vfs.rs:900-908`, which returns
  `Ok(0)` when denied.

Linux's n_tty job_control stops a background writer only on a TOSTOP terminal;
a process with no controlling terminal is allowed (`mod.rs:447-449`).
Stopping unconditionally silently dropped login's prompt: login runs in a
background process group of `/dev/tty0` and its write returned `Ok(0)`, so the
login screen never appeared (`mod.rs:427-431`).

## 12. `check_create_dir` anchors the parent at "/"

- `crates/kernel/src/arch/x86_64/syscalls/fsio.rs:896-936`; the parent is
  stripped of its leading `/` at `:902-906` and re-prefixed with `/` before
  lookup at `:907-914`.
- Callers: O_CREAT open paths `:1395-1398` and `:1045-1047` (any failure
  becomes EACCES), `mkdir` `:4251-4254`.

`lookup_checked` resolves a relative path against the cwd, so the stripped
parent must be re-anchored. After login `chdir`s to the account's home
(`login.c:238-239`), `run/user/0` resolved to `/root/run/user/0` and
`open(O_CREAT)` of the Wayland socket failed EACCES; the comment records that
exact observation (`fsio.rs:907-911`).

## 13. XHCI interrupt-IN: clear EHB, gate recovery on the DCI, re-arm

- ERDP write: `crates/kernel/src/drivers/usb/xhci.rs:724-734`; EHB (bit 3) is
  OR-ed in at `:733` because ERDP is 64-byte aligned (`:730-731`).
- Recovery of a consumed transfer error: `drain_events` `:753-783` (isoc DCI
  match `:763-776`, interrupt ring `:777-783`), `route_async_event` `:854-870`
  (gate `ep_id == 2*(addr&0xF)+1` at `:864-865`, then `recover_ep` +
  `refill_int_ring`), re-arm `:884-899` (normal TRB and doorbell `:895-897`).

EHB stays set unless software writes it back as 1, and while it is set the
controller raises no further interrupt (QEMU's `xhci_intr_raise` refuses),
making MSI-X effectively one-shot after the first event: later drains fall
back to idle-loop polling, which a busy compositor starves, mimicking a dead
keyboard (`:725-731`). A bad completion is consumed by whoever routes it, so
the endpoint must be recovered and re-armed in the same pass or it stays
halted with an empty ring forever; the DCI gate keeps an isoc error from
SET_DEQ-ing the interrupt ring (`:856-869`).

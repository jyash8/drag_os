#!/usr/bin/env bash
# Verify constants hand-copied into the standalone Verus models against the
# kernel sides they name (audit finding C1: every Verus model is a disconnected
# hand copy, so "constants currently match" was a manual audit result, not a
# guarantee -- these pins turn it back into a check).
#
# Checked, per constant, kernel value vs the value in crates/kernel-spec/src/:
#   signals: SIG*/SA_* in kernel-arch/src/abi.rs (plus USER/KERNEL_CODE_SELECTOR
#            evaluated from kernel-arch/src/gdt.rs, e.g. `32 | 3`, plus
#            KERNEL_PTR_OK_MIN vs the `kernel_ptr_ok` threshold in tasks.rs)
#            vs signals.rs, including the hard-coded numbers in
#            `sig_default_nonfatal`.
#   seccomp: SECCOMP_RET_* + ACTION/DATA masks in syscalls/seccomp.rs vs the
#            literals in seccomp.rs `from_ret` / `action_bits_known`, plus the
#            filter data size (DATA_LEN) and BPF scratch slots (SCRATCH_SLOTS).
#   as_share: AS_SHARE_SLOTS in memory/space.rs vs as_share.rs.
#   shootdown: the 48-bit PCID generation mask (GEN48) in smp.rs vs
#            shootdown.rs.
#   pipe_model: PIPE_BUF / default capacity / PIPE_MAX_SIZE in fs/vfs.rs vs
#            pipe_model.rs.
#   msgq_wake: MSGMNB (default queue bytes) in kernel-ipc/sysv.rs vs
#            msgq_wake.rs.
#   epoll:   EPOLL* consts + the `depth >= 4` literal in syscalls/epoll.rs
#            vs epoll.rs (DEPTH_LIMIT).
#   sysv_ipc: IPC_CREAT/EXCL/NOWAIT (octal) in ipc/sysv.rs vs sysv_ipc.rs.
#   buddy: MAX_ORDER in memory/frame.rs vs buddy.rs max_order().
#   sockets: bind backlog default + the listen clamp bounds in
#            syscalls/net.rs vs sockets.rs (`backlog: 16`, `clamp(1, 128)`).
#   flock_range: PTRACE_GET_SYSCALL_INFO payload lengths (op 1 -> 80,
#            op 2 -> 33, other -> 24) in syscalls/misc.rs vs payload_len().
#   predicates: dirent header lengths (dirent64 HEADER_LEN=19, legacy 18) in
#            fs/dirent.rs vs dirent64_reclen()/legacy_reclen().
#
# Constants that exist only on one side are reported as notes, not drift:
# verus SIGQUIT (no named const in abi.rs) and kernel SA_* flags (no copy in
# the model yet; if one is added it is pinned from then on).
#
# Usage:  scripts/verify-verus-pins.sh [tree-root]
#         VERUS_PINS_ROOT=<dir> scripts/verify-verus-pins.sh
# Exit:   0 all pinned constants match, 1 drift/missing pin, 2 could not run.
set -uo pipefail

ROOT="${1:-${VERUS_PINS_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}}"
[ -d "$ROOT" ] || { echo "tree root not found: $ROOT" >&2; exit 2; }
command -v python3 >/dev/null || { echo "python3 required" >&2; exit 2; }

python3 - "$ROOT" <<'PYEOF'
import os, re, sys

root = sys.argv[1]
failures, notes = [], []
checked = 0

def read(rel):
    path = os.path.join(root, rel)
    if not os.path.isfile(path):
        print(f"missing {rel} (under {root})", file=sys.stderr); sys.exit(2)
    return open(path).read()

def num(tok):
    return int(tok.replace("_", ""), 0)

def fmt(v):
    return f"{v:#x}" if isinstance(v, int) else str(v)

def check(label, where, got, want):
    """One pinned constant. `got` is the verus-side value, `want` kernel-side."""
    global checked
    checked += 1
    if got is None:
        failures.append(f"{label}: missing/unparseable in {where} (kernel value {fmt(want)})")
    elif got != want:
        failures.append(f"{label}: verus value {fmt(got)} != kernel value {fmt(want)} ({where})")

# ---- signals: abi.rs vs verus/signals.rs -----------------------------------
abi = read("crates/kernel-arch/src/abi.rs")
vsig = read("crates/kernel-spec/src/signals.rs")

def const_map(src, pat=r"pub const (\w+):\s*\w+\s*=\s*(0x[0-9a-fA-F_]+|[0-9][0-9_]*)\s*;"):
    return {n: num(v) for n, v in re.findall(pat, src)}

kabi, vabi = const_map(abi), const_map(vsig)

# Named SIG*/SA_* copies in the model must equal the kernel consts.
for name, vval in sorted(vabi.items()):
    if name.startswith(("SIG", "SA_")):
        if name in kabi:
            check(name, "crates/kernel-spec/src/signals.rs vs abi.rs", vval, kabi[name])
        else:
            notes.append(f"{name}: verus-only value {vval} has no abi.rs const; unpinned")

# The presently modelled signals must stay modelled -- silently deleting one
# would otherwise shrink the intersection above and pass vacuously.
for name in ("SIGINT", "SIGKILL", "SIGTERM", "SIGSTOP",
             "SIGTSTP", "SIGCONT", "SIGTTIN", "SIGTTOU"):
    if name not in vabi:
        failures.append(f"{name}: expected pinned copy missing from verus/signals.rs")
        checked += 1
    if name not in kabi:
        notes.append(f"{name}: no abi.rs const to pin against")

# Kernel SA_* flags: pin any copy the model gains; absence is a note.
modelled_sa = [n for n in vabi if n.startswith("SA_")]
for name in sorted(kabi):
    if name.startswith("SA_") and name not in modelled_sa:
        notes.append(f"{name}: kernel SA_* flag not copied into verus/signals.rs; nothing to pin")

# sig_default_nonfatal hard-codes numbers, with the names in trailing comments
# (SIGCHLD, SIGURG, SIGWINCH, SIGIO, SIGSTOP, SIGTSTP, SIGCONT, SIGTTIN,
# SIGTTOU). Compare the number set against abi.rs values for those names.
m = re.search(r"sig_default_nonfatal\(sig: u64\) -> bool \{(.*?)\}", vsig, re.S)
if not m:
    failures.append("sig_default_nonfatal: function not found in verus/signals.rs")
else:
    body = re.sub(r"//[^\n]*", "", m.group(1))
    got = {num(t) for t in re.findall(r"sig == ([0-9]+)", body)}
    names = ("SIGCHLD", "SIGURG", "SIGWINCH", "SIGIO",
             "SIGSTOP", "SIGTSTP", "SIGCONT", "SIGTTIN", "SIGTTOU")
    missing = [n for n in names if n not in kabi]
    if missing:
        failures.append(f"sig_default_nonfatal: no abi.rs value for {', '.join(missing)}")
    else:
        want = {kabi[n] for n in names}
        checked += 1
        if got != want:
            failures.append(
                f"sig_default_nonfatal numbers: verus {sorted(got)} != abi.rs "
                f"{sorted(want)} for {', '.join(names)}")

# Selectors: kernel writes expressions like `32 | 3`; evaluate the OR of ints.
gdt = read("crates/kernel-arch/src/gdt.rs")
for name in ("USER_CODE_SELECTOR", "KERNEL_CODE_SELECTOR"):
    km = re.search(rf"pub const {name}:\s*u16\s*=\s*([^;]+);", gdt)
    if not km:
        failures.append(f"{name}: kernel const not found in gdt.rs"); continue
    kval = 0
    for tok in km.group(1).split("|"):
        kval |= num(tok.strip())
    vval = vabi.get(name)
    check(name, "crates/kernel-spec/src/signals.rs vs gdt.rs", vval, kval)

# KERNEL_PTR_OK_MIN: verus copy vs the `kernel_ptr_ok` threshold in tasks.rs
# (`p >= 0xffff_8000_0000_0000`, the HHDM base).
ktasks = read("crates/kernel/src/tasks.rs")
km = re.search(r"fn kernel_ptr_ok\(p: u64\) -> bool \{\s*p >= (0x[0-9a-fA-F_]+)", ktasks)
if not km:
    failures.append("KERNEL_PTR_OK_MIN: kernel_ptr_ok threshold not found in tasks.rs")
else:
    check("KERNEL_PTR_OK_MIN", "crates/kernel-spec/src/signals.rs vs tasks.rs (kernel_ptr_ok)",
          vabi.get("KERNEL_PTR_OK_MIN"), num(km.group(1)))

# ---- seccomp: syscalls/seccomp.rs vs verus/seccomp.rs ----------------------
ksec_src = read("crates/kernel/src/syscalls/seccomp.rs")
vsec = read("crates/kernel-spec/src/seccomp.rs")
ksec = const_map(ksec_src, r"pub\(crate\) const (\w+):\s*u32\s*=\s*(0x[0-9a-fA-F_]+)\s*;")

# from_ret branches: `action == 0x... { // SECCOMP_RET_X`
branch = {n: num(v) for v, n in re.findall(
    r"action == (0x[0-9a-fA-F_]+)\s*\{\s*//\s*(SECCOMP_RET_\w+)", vsec)}
ret_names = ("SECCOMP_RET_ALLOW", "SECCOMP_RET_ERRNO", "SECCOMP_RET_TRAP",
             "SECCOMP_RET_KILL_PROCESS", "SECCOMP_RET_KILL_THREAD",
             "SECCOMP_RET_LOG", "SECCOMP_RET_USER_NOTIF")
for name in ret_names:
    if name not in ksec:
        failures.append(f"{name}: kernel const not found in syscalls/seccomp.rs"); continue
    check(f"seccomp {name} (from_ret branch)",
          "crates/kernel-spec/src/seccomp.rs vs syscalls/seccomp.rs",
          branch.get(name), ksec[name])

# Masks applied to the raw return value in from_ret.
for label, pat, kname in (
        ("SECCOMP_RET_ACTION_MASK", r"let action = ret & (0x[0-9a-fA-F_]+)", "SECCOMP_RET_ACTION_MASK"),
        ("SECCOMP_RET_DATA_MASK", r"let data = ret & (0x[0-9a-fA-F_]+)", "SECCOMP_RET_DATA_MASK")):
    mm = re.search(pat, vsec)
    check(f"seccomp {label}", "crates/kernel-spec/src/seccomp.rs vs syscalls/seccomp.rs",
          num(mm.group(1)) if mm else None, ksec.get(kname, 0))

# action_bits_known must list exactly the known action values.
m = re.search(r"spec fn action_bits_known\(bits: u32\) -> bool \{(.*?)\}", vsec, re.S)
if not m:
    failures.append("seccomp action_bits_known: function not found in verus/seccomp.rs")
else:
    got = {num(t) for t in re.findall(r"0x[0-9a-fA-F_]+", m.group(1))}
    want = {ksec[n] for n in ret_names if n in ksec}
    checked += 1
    if got != want:
        failures.append(
            f"seccomp action_bits_known set: verus {[hex(x) for x in sorted(got)]} "
            f"!= kernel {[hex(x) for x in sorted(want)]}")

# Filter data size and BPF scratch slots (SECCOMP_DATA_LEN / BPF_MEM words).
km = re.search(r"\[u8; (\d+)\]", ksec_src)
vm = re.search(r"DATA_LEN: int = (\d+);", vsec)
check("seccomp DATA_LEN",
      "crates/kernel-spec/src/seccomp.rs vs syscalls/seccomp.rs",
      int(vm.group(1)) if vm else None, int(km.group(1)) if km else None)
km = re.search(r"let mut mem: \[u32; (\d+)\]", ksec_src)
vm = re.search(r"SCRATCH_SLOTS: int = (\d+);", vsec)
check("seccomp SCRATCH_SLOTS",
      "crates/kernel-spec/src/seccomp.rs vs syscalls/seccomp.rs",
      int(vm.group(1)) if vm else None, int(km.group(1)) if km else None)

# ---- as_share: AS_SHARE_SLOTS vs memory/space.rs ---------------------------
vash = read("crates/kernel-spec/src/as_share.rs")
kasp = read("crates/kernel/src/memory/space.rs")
km = re.search(r"const AS_SHARE_SLOTS: usize = (\d+);", kasp)
vm = re.search(r"AS_SHARE_SLOTS: int = (\d+);", vash)
check("AS_SHARE_SLOTS",
      "crates/kernel-spec/src/as_share.rs vs memory/space.rs",
      int(vm.group(1)) if vm else None, int(km.group(1)) if km else None)

# ---- shootdown: 48-bit PCID generation mask vs smp.rs ----------------------
ksmp = read("crates/kernel/src/smp.rs")
vsho = read("crates/kernel-spec/src/shootdown.rs")
km = re.search(r"tgen & (0x[0-9a-fA-F_]+)", ksmp)
vm = re.search(r"pub const GEN48: u64 = (0x[0-9a-fA-F_]+);", vsho)
check("shootdown GEN48 (PCID generation mask)",
      "crates/kernel-spec/src/shootdown.rs vs smp.rs",
      num(vm.group(1)) if vm else None, num(km.group(1)) if km else None)

# ---- pipe_model: PIPE_BUF / default capacity / max size vs fs/vfs.rs -------
kvfs = read("crates/kernel/src/fs/vfs.rs")
vpipe = read("crates/kernel-spec/src/pipe_model.rs")

def spec_const_int(src, name):
    m = re.search(rf"{name}: int = (\d+);", src)
    return int(m.group(1)) if m else None

km = re.search(r"pub const PIPE_BUF: usize = (\d+);", kvfs)
check("pipe PIPE_BUF", "crates/kernel-spec/src/pipe_model.rs vs fs/vfs.rs",
      spec_const_int(vpipe, "PIPE_BUF"), int(km.group(1)) if km else None)
km = re.search(r"capacity: (\d+),", kvfs)
check("pipe default capacity", "crates/kernel-spec/src/pipe_model.rs vs fs/vfs.rs",
      spec_const_int(vpipe, "PIPE_DEFAULT_CAP"), int(km.group(1)) if km else None)
km = re.search(r"pub const PIPE_MAX_SIZE: usize = 1 << (\d+);", kvfs)
check("pipe PIPE_MAX_SIZE", "crates/kernel-spec/src/pipe_model.rs vs fs/vfs.rs",
      spec_const_int(vpipe, "PIPE_MAX_SIZE"), (1 << int(km.group(1))) if km else None)

# ---- msgq_wake: MSGMNB vs ipc/sysv.rs --------------------------------------
vsysv = read("crates/kernel-ipc/src/sysv.rs")
vmsgq = read("crates/kernel-spec/src/msgq_wake.rs")
km = re.search(r"qbytes: (\d+),", vsysv)
vm = re.search(r"MSGMNB: int = (\d+);", vmsgq)
check("MSGMNB", "crates/kernel-spec/src/msgq_wake.rs vs kernel-ipc/sysv.rs",
      int(vm.group(1)) if vm else None, int(km.group(1)) if km else None)

# ---- epoll: syscalls/epoll.rs EPOLL* + depth literal vs verus/epoll.rs -----
kep_src = read("crates/kernel/src/syscalls/epoll.rs")
kep = const_map(kep_src)
vep = const_map(read("crates/kernel-spec/src/epoll.rs"))
for name in ("EPOLLIN", "EPOLLOUT", "EPOLLERR", "EPOLLHUP", "EPOLLRDHUP"):
    if name in kep:
        check(name, "crates/kernel-spec/src/epoll.rs vs syscalls/epoll.rs",
              vep.get(name), kep[name])
    else:
        failures.append(f"{name}: kernel const not found in syscalls/epoll.rs")
dm = re.search(r"depth >= (\d+)", kep_src)
if dm:
    check("DEPTH_LIMIT", "crates/kernel-spec/src/epoll.rs vs syscalls/epoll.rs (depth literal)",
          vep.get("DEPTH_LIMIT"), int(dm.group(1)))
else:
    failures.append("DEPTH_LIMIT: kernel depth literal not found in syscalls/epoll.rs")

# ---- sysv_ipc: ipc/sysv.rs IPC_* (octal) vs verus/sysv_ipc.rs -------------
def octal_const_map(src):
    return {n: int(v, 8) for n, v in
            re.findall(r"pub const (\w+):\s*\w+\s*=\s*(0o[0-7]+)\s*;", src)}

ksys = octal_const_map(read("crates/kernel-ipc/src/sysv.rs"))
vsys = octal_const_map(read("crates/kernel-spec/src/sysv_ipc.rs"))
for name in ("IPC_CREAT", "IPC_EXCL", "IPC_NOWAIT"):
    if name in ksys:
        check(name, "crates/kernel-spec/src/sysv_ipc.rs vs ipc/sysv.rs",
              vsys.get(name), ksys[name])
    else:
        failures.append(f"{name}: kernel const not found in ipc/sysv.rs")

# ---- virtqueue: MAX_INFLIGHT/MAX_CHAIN spec literals -----------------------
kvq = read("crates/kernel/src/drivers/virtio/mod.rs")
vvq = read("crates/kernel-spec/src/virtqueue.rs")

def spec_int(src, fname):
    m = re.search(rf"spec fn {fname}\(\) -> int \{{\s*(\d+)", src)
    return int(m.group(1)) if m else None

def kernel_const(src, name):
    m = re.search(rf"const {name}: \w+ = (\d+);", src)
    return int(m.group(1)) if m else None

check("MAX_INFLIGHT", "crates/kernel-spec/src/virtqueue.rs vs drivers/virtio/mod.rs",
      spec_int(vvq, "max_inflight"), kernel_const(kvq, "MAX_INFLIGHT"))
check("MAX_CHAIN", "crates/kernel-spec/src/virtqueue.rs vs drivers/virtio/mod.rs",
      spec_int(vvq, "max_chain"), kernel_const(kvq, "MAX_CHAIN"))

# ---- slab: BLOCK_SIZES class table ------------------------------------------
kslab = read("crates/kernel/src/memory/slab.rs")
vslab = read("crates/kernel-spec/src/slab.rs")
km = re.search(r"BLOCK_SIZES: &\[usize\] = &\[(.*?)\];", kslab, re.S)
want_sizes = [int(x) for x in re.findall(r"\d+", km.group(1))] if km else []
vm = re.search(r"spec fn class_capacity\(cls: int\) -> int \{(.*?)\n\}", vslab, re.S)
got_sizes = [int(x) for x in re.findall(r"^\s+(\d+)\s*$", vm.group(1), re.M)] if vm else []
if got_sizes and got_sizes[-1] == 0:
    got_sizes = got_sizes[:-1]  # class_capacity out-of-range guard (else -> 0)
checked += 1
if got_sizes != want_sizes:
    failures.append(
        f"slab BLOCK_SIZES: verus {got_sizes} != kernel {want_sizes} "
        f"(crates/kernel-spec/src/slab.rs vs memory/slab.rs)")

# ---- buddy: MAX_ORDER -------------------------------------------------------
kframe = read("crates/kernel/src/memory/frame.rs")
vbuddy = read("crates/kernel-spec/src/buddy.rs")
km = re.search(r"pub const MAX_ORDER: usize = (\d+);", kframe)
vm = re.search(r"pub open spec fn max_order\(\) -> int \{\s*(\d+)\s*\}", vbuddy)
check("buddy MAX_ORDER",
      "crates/kernel-spec/src/buddy.rs vs memory/frame.rs",
      int(vm.group(1)) if vm else None, int(km.group(1)) if km else None)

# ---- demand_fault: PAGE_SIZE (snap divisor / file_off multiplier) ------------
kalloc = read("crates/shared/src/memory/allocator.rs")
vdf = read("crates/kernel-spec/src/demand_fault.rs")
km = re.search(r"snap_page\(cr2: int, vma_start: int\) -> int \{\s*\(cr2 - vma_start\) / (\d+)", vdf)
check("demand_fault PAGE_SIZE (snap_page divisor)",
      "crates/kernel-spec/src/demand_fault.rs vs shared/memory/allocator.rs",
      int(km.group(1)) if km else None, kernel_const(kalloc, "PAGE_SIZE"))

# ---- sockets: bind backlog default + listen clamp vs syscalls/net.rs ------
knet = read("crates/kernel/src/syscalls/net.rs")
vsock = read("crates/kernel-spec/src/sockets.rs")
km = re.search(r"backlog: (\d+),", knet)
vm = re.search(r"backlog: (\d+),", vsock)
check("sockets bind backlog",
      "crates/kernel-spec/src/sockets.rs vs syscalls/net.rs",
      int(vm.group(1)) if vm else None, int(km.group(1)) if km else None)
km = re.search(r"backlog\.clamp\((\d+), (\d+)\)", knet)
vm = re.search(r"clamp_backlog\(req: int\) -> int \{(.*?)\n\}", vsock, re.S)
vbody = vm.group(1) if vm else ""
vmin = re.search(r"req < (\d+)", vbody)
vmax = re.search(r"req > (\d+)", vbody)
check("sockets listen backlog min",
      "crates/kernel-spec/src/sockets.rs vs syscalls/net.rs",
      int(vmin.group(1)) if vmin else None, int(km.group(1)) if km else None)
check("sockets listen backlog max",
      "crates/kernel-spec/src/sockets.rs vs syscalls/net.rs",
      int(vmax.group(1)) if vmax else None, int(km.group(2)) if km else None)

# ---- flock_range: PTRACE_GET_SYSCALL_INFO payload lengths vs misc.rs ------
vmisc = read("crates/kernel/src/syscalls/misc.rs")
vfl = read("crates/kernel-spec/src/flock_range.rs")
km = re.search(r"1 => (\d+),\s*2 => (\d+),\s*_ => (\d+)", vmisc)
kvals = (int(km.group(1)), int(km.group(2)), int(km.group(3))) if km else (None, None, None)
vm = re.search(r"payload_len\(op: int\) -> int \{(.*?)\n\}", vfl, re.S)
vbody = vm.group(1) if vm else ""
vpairs = {int(a): int(b) for a, b in re.findall(r"op == (\d+) \{\s*(\d+)", vbody)}
velse = re.search(r"\} else \{\s*(\d+)", vbody)
check("flock_range ptrace entry payload",
      "crates/kernel-spec/src/flock_range.rs vs syscalls/misc.rs",
      vpairs.get(1), kvals[0])
check("flock_range ptrace exit payload",
      "crates/kernel-spec/src/flock_range.rs vs syscalls/misc.rs",
      vpairs.get(2), kvals[1])
check("flock_range ptrace common payload",
      "crates/kernel-spec/src/flock_range.rs vs syscalls/misc.rs",
      int(velse.group(1)) if velse else None, kvals[2])

# ---- predicates: dirent header lengths vs fs/dirent.rs --------------------
kdirent = read("crates/kernel/src/fs/dirent.rs")
vpred = read("crates/kernel-spec/src/predicates.rs")
km = re.search(r"HEADER_LEN: usize = (\d+);", kdirent)
vm = re.search(r"dirent64_reclen\(name_len: int\) -> int \{\s*\(\((\d+) \+", vpred)
check("predicates dirent64 header",
      "crates/kernel-spec/src/predicates.rs vs fs/dirent.rs",
      int(vm.group(1)) if vm else None, int(km.group(1)) if km else None)
km = re.search(r"needed = (\d+) \+ name_len \+ 1;", kdirent)
vm = re.search(r"legacy_reclen\(name_len: int\) -> int \{\s*\(\((\d+) \+", vpred)
check("predicates legacy dirent header",
      "crates/kernel-spec/src/predicates.rs vs fs/dirent.rs",
      int(vm.group(1)) if vm else None, int(km.group(1)) if km else None)

# ---- mqueue limits: kernel-ipc/mqueue.rs vs verus/mqueue.rs ----------------
kmq = read("crates/kernel-ipc/src/mqueue.rs")
vmq = read("crates/kernel-spec/src/mqueue.rs")
kmap = const_map(kmq)
# The model declares them as `pub spec const NAME: int = N;`
vmap = {n: num(v) for n, v in re.findall(
    r"pub spec const (\w+):\s*\w+\s*=\s*(0x[0-9a-fA-F_]+|[0-9][0-9_]*)\s*;", vmq)}
for name in ("MQ_MSG_MAX", "MQ_MSGSIZE_MAX"):
    if name in kmap:
        check(name, "crates/kernel-spec/src/mqueue.rs vs kernel-ipc/mqueue.rs",
              vmap.get(name), kmap[name])
    else:
        failures.append(f"{name}: missing from kernel-ipc/src/mqueue.rs")
        checked += 1

# ---- landlock: crates/kernel/src/syscalls/landlock.rs vs verus/landlock.rs ---
kll = read("crates/kernel/src/syscalls/landlock.rs")
vll = read("crates/kernel-spec/src/landlock.rs")
vll_map = {n: num(v) for n, v in re.findall(
    r"pub const (\w+):\s*\w+\s*=\s*(0x[0-9a-fA-F_]+|[0-9][0-9_]*)\s*;", vll)}

# Kernel writes LANDLOCK_ACCESS_FS_* as `1 << N`; resolve the shift.
for m in re.finditer(
    r"pub const (LANDLOCK_ACCESS_FS_\w+):\s*u64\s*=\s*1 << (\d+)\s*;", kll):
    name = m.group(1)
    want = 1 << int(m.group(2))
    check(name, "crates/kernel-spec/src/landlock.rs vs syscalls/landlock.rs",
          vll_map.get(name), want)

# LANDLOCK_ABI_VERSION (plain literal on both sides).
km = re.search(r"pub const LANDLOCK_ABI_VERSION:\s*u64\s*=\s*(\d+)\s*;", kll)
check("LANDLOCK_ABI_VERSION",
      "crates/kernel-spec/src/landlock.rs vs syscalls/landlock.rs",
      vll_map.get("LANDLOCK_ABI_VERSION"),
      int(km.group(1)) if km else None)

# LANDLOCK_ACCESS_FS_MASK_V1: kernel `(1u64 << 13) - 1` = 8191 = 0x1fff.
check("LANDLOCK_ACCESS_FS_MASK_V1",
      "crates/kernel-spec/src/landlock.rs vs syscalls/landlock.rs",
      vll_map.get("LANDLOCK_ACCESS_FS_MASK_V1"),
      (1 << 13) - 1)

# ---- cgroup: crates/kernel/src/fs/cgroup.rs vs verus/cgroup.rs ---
kcg = read("crates/kernel/src/fs/cgroup.rs")
vcg = read("crates/kernel-spec/src/cgroup.rs")
vcg_map = {n: num(v) for n, v in re.findall(
    r"pub const (\w+):\s*\w+\s*=\s*(0x[0-9a-fA-F_]+|[0-9][0-9_]*)\s*;", vcg)}

# Kernel writes controller bits as `1 << N`; resolve the shift.
for m in re.finditer(
    r"pub const (CONTROLLER_\w+):\s*u32\s*=\s*1 << (\d+)\s*;", kcg):
    name = m.group(1)
    want = 1 << int(m.group(2))
    check(name, "crates/kernel-spec/src/cgroup.rs vs fs/cgroup.rs",
          vcg_map.get(name), want)

# CONTROLLERS_ALL is the OR of all controller bits = 31.
check("CONTROLLERS_ALL",
      "crates/kernel-spec/src/cgroup.rs vs fs/cgroup.rs",
      vcg_map.get("CONTROLLERS_ALL"),
      31)

# ---- oom: crates/kernel/src/memory/oom.rs vs verus/oom.rs ----------------
kom = read("crates/kernel/src/memory/oom.rs")
vom = read("crates/kernel-spec/src/oom.rs")
vom_map = {n: num(v) for n, v in re.findall(
    r"pub spec const (\w+):\s*\w+\s*=\s*(0x[0-9a-fA-F_]+|-?[0-9][0-9_]*)\s*;", vom)}
for name in ("OOM_SCORE_ADJ_MIN", "OOM_SCORE_ADJ_MAX",
             "OOM_ADJ_DISABLE", "OOM_ADJ_MIN", "OOM_ADJ_MAX"):
    km = re.search(rf"pub const {name}:\s*i16\s*=\s*(-?\d+)\s*;", kom)
    check(name, "crates/kernel-spec/src/oom.rs vs memory/oom.rs",
          vom_map.get(name),
          int(km.group(1)) if km else None)

# ---- report ------------------------------------------------------------------
print(f"verus-pins: checked={checked}  mismatched={len(failures)}  notes={len(notes)}")
for n in notes:
    print(f"  note: {n}")
if failures:
    print("\nDRIFT (verus copy != kernel const):")
    for f in failures:
        print(f"  {f}")
    sys.exit(1)
print("verus-pins: all pinned constants match kernel values")
PYEOF

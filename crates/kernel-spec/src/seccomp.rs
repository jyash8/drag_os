use vstd::prelude::*;

verus! {

// Seccomp filter stack model — fail-closed semantics.
//
// This is the Verus model of the DragOS seccomp stack:
//   * crates/kernel/src/arch/x86_64/syscalls/seccomp.rs (`SeccompFilter::evaluate`,
//     `SeccompAction::from_ret`, `install` validation)
//   * the dispatcher loop in crates/kernel/src/arch/x86_64/syscalls/mod.rs:525-625
//     ("Evaluate all installed seccomp filters before dispatching. Fail-closed:
//     any non-ALLOW result short-circuits the syscall.")
//   * USER_NOTIF delegation to a listener supervisor and install-time
//     validation are NOT modelled here (audit I1 scope): `filter_action`
//     abstracts each filter's per-nr verdict. What IS modelled: the
//     from_ret action mapping (incl. LOG→Allow and USER_NOTIF as a
//     non-Allow, non-kill kind 6), the stack short-circuit, the
//     seccomp_data byte-load semantics (`le_load` below, mirroring kernel
//     `load_abs`), and -- in the last section -- the cBPF interpreter's
//     instruction sequencing (`step`/`run`), with the S1-S5 obligations
//     written up in artifacts/verus/CBPF-SEQ.md.
//   * the stack itself: `Process::seccomp: Vec<Arc<SeccompFilter>>`
//     (crates/kernel/src/tasks.rs:355).
//
// Properties proven here (plan Task V.3):
//   1. `non_allow_blocks` — if any filter returns non-ALLOW, the syscall
//      does not proceed (the dispatcher short-circuits on the first
//      non-ALLOW result).
//   2. `unknown_kills` — unknown action bits kill: `from_ret` maps them to
//      KillProcess, so they are non-ALLOW and block the syscall.
//   3. `proceed` — the syscall proceeds iff every filter returns Allow.

// ── Action ──────────────────────────────────────────────────────────────────

/// One evaluated action. `kind` is the action class:
///   0 = ALLOW (also LOG — kernel maps LOG to Allow: no log sink exists),
///   1 = ERRNO, 2 = TRAP, 3 = KILL_PROCESS, 4 = KILL_THREAD,
///   5 = UNKNOWN (conservative fallback for filters that do not cover a
///   syscall number), 6 = USER_NOTIF (delegates to the listener
///   supervisor — non-Allow at the stack, but NOT a kill).
pub struct Action {
    pub kind: u32,
    /// Payload: the errno data for ERRNO.
    pub data: u32,
}

spec fn is_allow(a: Action) -> bool {
    a.kind == 0
}

/// A kill action: KILL_PROCESS, KILL_THREAD, or the UNKNOWN kind 5 — the
/// dispatcher treats all of them as kill (`SeccompAction::from_ret` maps
/// unknown action bits to `KillProcess`).
spec fn is_kill(a: Action) -> bool {
    a.kind == 3 || a.kind == 4 || a.kind == 5
}

spec fn is_unknown(a: Action) -> bool {
    a.kind == 5
}

/// `SeccompAction::from_ret`: any unrecognized action bits → kill.
pub open spec fn from_ret(ret: u32) -> Action {
    let action = ret & 0xffff_0000;
    let data = ret & 0x0000_ffff;
    if action == 0x7fff_0000 {
        // SECCOMP_RET_ALLOW
        Action { kind: 0, data: 0 }
    } else if action == 0x0005_0000 {
        // SECCOMP_RET_ERRNO
        Action { kind: 1, data }
    } else if action == 0x0003_0000 {
        // SECCOMP_RET_TRAP
        Action { kind: 2, data: 0 }
    } else if action == 0x8000_0000 {
        // SECCOMP_RET_KILL_PROCESS
        Action { kind: 3, data: 0 }
    } else if action == 0x0000_0000 {
        // SECCOMP_RET_KILL_THREAD
        Action { kind: 4, data: 0 }
    } else if action == 0x7ff0_0000 {
        // SECCOMP_RET_LOG (kernel: Allow — no log sink plumbed)
        Action { kind: 0, data: 0 }
    } else if action == 0x7fc0_0000 {
        // SECCOMP_RET_USER_NOTIF (kernel: delegate to listener)
        Action { kind: 6, data: 0 }
    } else {
        // Unknown action bits: fail closed (kernel maps to KillProcess).
        Action { kind: 5, data: 0 }
    }
}

/// Whether the action bits of a raw return value are one of the known
/// actions.
spec fn action_bits_known(bits: u32) -> bool {
    bits == 0x7fff_0000 || bits == 0x0005_0000 || bits == 0x0003_0000
        || bits == 0x8000_0000 || bits == 0x0000_0000
        || bits == 0x7ff0_0000 || bits == 0x7fc0_0000
}

spec fn is_user_notif(a: Action) -> bool {
    a.kind == 6
}

// USER_NOTIF short-circuits the filter chain (the supervisor decides
// the syscall's fate) but is not a kill.
proof fn from_ret_user_notif(ret: u32)
    requires ret & 0xffff_0000 == 0x7fc0_0000
    ensures is_user_notif(from_ret(ret)) && !is_allow(from_ret(ret)) && !is_kill(from_ret(ret))
{
    assert(is_user_notif(from_ret(ret)));
}

// ── seccomp_data loads (kernel `load_abs`) ──────────────────────────────────

/// Little-endian byte assembly of a `seccomp_data` load: `n` bytes at
/// `off`, mirroring the kernel interpreter's load loop
/// (`v |= data[off+i] << 8*i`). Install validation rejects loads that
/// would cross the 64-byte struct, hence the bounds precondition.
pub open spec fn le_load(data: Seq<u8>, off: int, n: int) -> u32
    decreases n
{
    if n <= 0 || off < 0 || off >= data.len() {
        0
    } else {
        (data[off] as u32) | (le_load(data, off + 1, n - 1) << 8)
    }
}

spec fn pow256(n: int) -> int
    decreases n
{
    if n <= 0 {
        1
    } else {
        256 * pow256(n - 1)
    }
}

/// An `n`-byte LE load is `< 256^n` — the kernel's u32 accumulator
/// cannot overflow for W/H/B loads (n ≤ 4), and B/H loads zero-extend
/// exactly as the interpreter's size masking does.
proof fn le_load_bound(data: Seq<u8>, off: int, n: int)
    requires 0 <= off, 0 <= n, n <= 4, off + n <= data.len()
    ensures (le_load(data, off, n) as int) < pow256(n)
    decreases n
{
    if n == 0 {
        assert(le_load(data, off, n) == 0);
    } else {
        le_load_bound(data, off + 1, n - 1);
        let rest = le_load(data, off + 1, n - 1);
        let b = data[off] as u32;
        assert(le_load(data, off, n) == b | (rest << 8));
        assert(((b | (rest << 8)) as int) <= (b as int) + (rest as int) * 256) by (bit_vector);
        assert(pow256(n) == 256 * pow256(n - 1));
        assert((data[off] as int) < 256);
        assert((rest as int) * 256 < pow256(n));
    }
}

// ── Filter stack ────────────────────────────────────────────────────────────

/// A filter, modeled as the action it returns per syscall number.
struct Filter {
    actions: Seq<Action>,
}

/// A filter's action for syscall number `nr`. A filter that does not cover
/// `nr` returns the UNKNOWN action (fail-closed conservative fallback).
spec fn filter_action(f: Filter, nr: u32) -> Action {
    if (nr as int) < f.actions.len() {
        f.actions[nr as int]
    } else {
        Action { kind: 5, data: 0 }
    }
}

/// The dispatcher's stack evaluation, from index `i`: the syscall proceeds
/// only when every filter from `i` on returns Allow — the dispatcher loop
/// `for filter in p.seccomp.iter()` continues to the next filter only on
/// `Allow`; the first non-ALLOW result short-circuits.
spec fn proceed(filters: Seq<Filter>, nr: u32, i: int) -> bool
    decreases filters.len() - i
{
    if i >= filters.len() {
        true
    } else {
        is_allow(filter_action(filters[i], nr)) && proceed(filters, nr, i + 1)
    }
}

/// The dispatcher's stack evaluation: the syscall proceeds for `nr`.
spec fn proceeds(filters: Seq<Filter>, nr: u32) -> bool {
    proceed(filters, nr, 0)
}

// ── Properties ──────────────────────────────────────────────────────────────

// `from_ret` maps unknown action bits to kill.
proof fn from_ret_unknown_kills(ret: u32)
    requires !action_bits_known(ret & 0xffff_0000)
    ensures is_kill(from_ret(ret))
{
    assert(is_kill(from_ret(ret)));
}

/// Whether some filter at index >= `k` returns non-ALLOW.
spec fn exists_non_allow_from(filters: Seq<Filter>, nr: u32, k: int) -> bool
    decreases filters.len() - k
{
    if k >= filters.len() {
        false
    } else {
        !is_allow(filter_action(filters[k], nr)) || exists_non_allow_from(filters, nr, k + 1)
    }
}

// If filter `i` returns non-ALLOW, then some filter at index >= `k` does.
proof fn non_allow_at_implies_exists(filters: Seq<Filter>, nr: u32, k: int, i: int)
    requires 0 <= k <= i < filters.len(), !is_allow(filter_action(filters[i], nr))
    ensures exists_non_allow_from(filters, nr, k)
    decreases i - k
{
    if k == i {
        // exists_non_allow_from(filters, nr, k) = !allow(f_k) || ...
        assert(exists_non_allow_from(filters, nr, k));
    } else {
        if !is_allow(filter_action(filters[k], nr)) {
            assert(exists_non_allow_from(filters, nr, k));
        } else {
            non_allow_at_implies_exists(filters, nr, k + 1, i);
            assert(exists_non_allow_from(filters, nr, k + 1));
            assert(exists_non_allow_from(filters, nr, k));
        }
    }
}

// If some filter at index >= `k` is non-ALLOW, the dispatcher's evaluation
// from `k` is false — `proceed(k)` requires every filter from `k` on to be
// Allow.
proof fn exists_non_allow_from_blocks(filters: Seq<Filter>, nr: u32, k: int)
    requires exists_non_allow_from(filters, nr, k)
    ensures !proceed(filters, nr, k)
    decreases filters.len() - k
{
    if !is_allow(filter_action(filters[k], nr)) {
        // proceed(k) = is_allow(f_k) && proceed(k+1) → false
        assert(!proceed(filters, nr, k));
    } else {
        assert(exists_non_allow_from(filters, nr, k + 1));
        exists_non_allow_from_blocks(filters, nr, k + 1);
        assert(!proceed(filters, nr, k + 1));
        assert(!proceed(filters, nr, k));
    }
}

// Plan property (Task V.3): if any filter returns non-ALLOW, the syscall
// does not proceed.
proof fn non_allow_blocks(filters: Seq<Filter>, nr: u32, i: int)
    requires 0 <= i < filters.len(), !is_allow(filter_action(filters[i], nr))
    ensures !proceeds(filters, nr)
{
    non_allow_at_implies_exists(filters, nr, 0, i);
    assert(exists_non_allow_from(filters, nr, 0));
    exists_non_allow_from_blocks(filters, nr, 0);
    assert(!proceed(filters, nr, 0));
}

// Plan property (Task V.3): unknown actions kill.
proof fn unknown_kills(filters: Seq<Filter>, nr: u32, i: int)
    requires 0 <= i < filters.len(), is_unknown(filter_action(filters[i], nr))
    ensures is_kill(filter_action(filters[i], nr)) && !proceeds(filters, nr)
{
    assert(!is_allow(filter_action(filters[i], nr)));
    non_allow_blocks(filters, nr, i);
    // The unknown kind is in `is_kill`.
    assert(is_kill(filter_action(filters[i], nr)));
}

// ════════════════════════════════════════════════════════════════════════════
// cBPF interpreter sequencing
//
// The kernel `SeccompFilter::evaluate` loop (crates/kernel/src/syscalls/
// seccomp.rs:494-620), modelled as a small-step machine:
//   * `Insn` mirrors `struct sock_filter` (code/jt/jf/k).
//   * `Machine` holds A, X and the 16-slot scratch array.
//   * `step` executes one instruction at `pc`: next state, a final action
//     (BPF_RET) or `Kill` (the kernel's fail-closed KillProcess).
//   * `run` iterates with a step budget, recording the fetched pcs.
//
// Obligations (write-up: artifacts/verus/CBPF-SEQ.md):
//   S1 fetch bound     -- `step` guards pc against insn_cnt before its
//                         only read of `insns`; `step_next_ok` proves the
//                         next pc is a forward step inside [0, len];
//                         `run_pcs_in_bounds` lifts it to the whole run.
//   S2 scratch bound   -- `scratch_index_bounds` (the kernel's `% 16`) plus
//                         `step_next_ok`/`machine_wf` (16 slots preserved).
//   S3 data window     -- `load_abs_within`.
//   S4 termination     -- `run_fuel_irrelevant` (fuel beyond len - pc is
//                         irrelevant: pc strictly increases), plus
//                         `run_zero_fail_closed`/`run_off_end_fail_closed`.
//   S5 fail closed     -- one lemma per kernel `return KillProcess` site.
// ════════════════════════════════════════════════════════════════════════════

/// `sizeof(struct seccomp_data)` on x86-64: kernel `let mut data = [0u8; 64]`
/// (seccomp.rs:498) and the `> 64` load bound (:643, :719).
pub spec const DATA_LEN: int = 64;

/// Scratch slots: kernel `let mut mem: [u32; 16] = [0; 16]` (:508), always
/// indexed `insn.k as usize % 16` (:532, :552, :558, :561).
pub spec const SCRATCH_SLOTS: int = 16;

// Instruction classes (:18-23).
pub spec const BPF_LD: u16 = 0x00;
pub spec const BPF_LDX: u16 = 0x01;
pub spec const BPF_ST: u16 = 0x02;
pub spec const BPF_STX: u16 = 0x03;
pub spec const BPF_ALU: u16 = 0x04;
pub spec const BPF_JMP: u16 = 0x05;
pub spec const BPF_RET: u16 = 0x06;
pub spec const BPF_MISC: u16 = 0x07;
pub spec const BPF_CLASS_MASK: u16 = 0x07;

// Load sizes (:27-29) and addressing modes (:32-37).
pub spec const BPF_W: u16 = 0x00;
pub spec const BPF_H: u16 = 0x08;
pub spec const BPF_B: u16 = 0x10;
pub spec const BPF_IMM: u16 = 0x00;
pub spec const BPF_ABS: u16 = 0x20;
pub spec const BPF_MEM: u16 = 0x60;

// ALU ops (:40-49).
pub spec const BPF_ADD: u16 = 0x00;
pub spec const BPF_SUB: u16 = 0x10;
pub spec const BPF_MUL: u16 = 0x20;
pub spec const BPF_DIV: u16 = 0x30;
pub spec const BPF_OR: u16 = 0x40;
pub spec const BPF_AND: u16 = 0x50;
pub spec const BPF_XOR: u16 = 0x60;
pub spec const BPF_LSH: u16 = 0x70;
pub spec const BPF_RSH: u16 = 0x80;
pub spec const BPF_NEG: u16 = 0x90;

// Jump ops (:52-56).
pub spec const BPF_JA: u16 = 0x00;
pub spec const BPF_JEQ: u16 = 0x10;
pub spec const BPF_JGT: u16 = 0x20;
pub spec const BPF_JGE: u16 = 0x30;
pub spec const BPF_JSET: u16 = 0x40;

// Misc ops (:62-63).
pub spec const BPF_TAX: u16 = 0x00;
pub spec const BPF_TXA: u16 = 0x80;

/// `struct sock_filter` (:139-146): one cBPF instruction.
pub struct Insn {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

/// Filter length in instructions (the kernel's `instructions.len()`).
pub open spec fn insn_cnt(insns: Seq<Insn>) -> int {
    insns.len() as int
}

/// Interpreter registers (:506-508): A, X and the scratch array.
pub struct Machine {
    pub a: u32,
    pub x: u32,
    pub mem: Seq<u32>,
}

pub open spec fn init_machine() -> Machine {
    Machine { a: 0, x: 0, mem: Seq::new(SCRATCH_SLOTS as nat, |i: int| 0u32) }
}

/// The scratch array has exactly `SCRATCH_SLOTS` slots.
pub open spec fn machine_wf(m: Machine) -> bool {
    m.mem.len() == SCRATCH_SLOTS
}

pub open spec fn with_a(m: Machine, v: u32) -> Machine {
    Machine { a: v, x: m.x, mem: m.mem }
}

pub open spec fn with_x(m: Machine, v: u32) -> Machine {
    Machine { a: m.a, x: v, mem: m.mem }
}

/// One `step`'s outcome, mirroring the kernel's `match class` arms.
pub enum Outcome {
    /// Continue at `pc` with machine `st`: pc+1 for non-jumps (:514), or
    /// pc+1+jt/jf for jumps (:597-600).
    Next { pc: int, st: Machine },
    /// `BPF_RET` returned this action (:606).
    Done(Action),
    /// Fail closed: the kernel `return SeccompAction::KillProcess`.
    Kill,
}

/// The kernel's fail-closed action, `SeccompAction::KillProcess`, in the
/// `Action` encoding of this file (kind 3; seccomp.rs:524-615, :619).
pub open spec fn kill_process() -> Action {
    Action { kind: 3, data: 0 }
}

// ── S2: scratch indexing ────────────────────────────────────────────────────

/// Kernel scratch index: `insn.k as usize % 16`.
pub open spec fn scratch_index(k: u32) -> int {
    (k as int) % SCRATCH_SLOTS
}

// S2: every scratch access is in bounds, for every u32 k (install only
// rejects k >= 16 for ST/STX; LD/LDX MEM accept any k and rely on `% 16`).
proof fn scratch_index_bounds(k: u32)
    ensures 0 <= scratch_index(k) < SCRATCH_SLOTS
{
    assert(0 <= k as int);
    assert(0 <= (k as int) % SCRATCH_SLOTS < SCRATCH_SLOTS) by (nonlinear_arith);
}

// ── S3: seccomp_data window ────────────────────────────────────────────────

/// `load_abs` (:717-727): bounded little-endian load from seccomp_data.
/// `None` is the kernel's out-of-window load.
pub open spec fn load_abs(data: Seq<u8>, off: u32, n: int) -> Option<u32> {
    if (off as int) + n > data.len() {
        None
    } else {
        Some(le_load(data, off as int, n))
    }
}

// S3: an ABS load that executes reads only inside the seccomp_data struct.
proof fn load_abs_within(data: Seq<u8>, off: u32, n: int)
    requires data.len() == DATA_LEN, 0 <= n <= 4
    ensures
        matches!(load_abs(data, off, n), Option::Some(_)) ==> (off as int) + n <= data.len(),
        (off as int) + n <= data.len() ==> matches!(load_abs(data, off, n), Option::Some(_)),
{
}

// S3 corollary: a successful ABS load's value fits `n` bytes (the existing
// `le_load_bound` gives the arithmetic; `load_abs` only wraps it).
proof fn load_abs_value_bound(data: Seq<u8>, off: u32, n: int)
    requires data.len() == DATA_LEN, 0 <= n <= 4, matches!(load_abs(data, off, n), Option::Some(_))
    ensures (load_abs(data, off, n).unwrap() as int) < pow256(n)
{
    load_abs_within(data, off, n);
    assert(load_abs(data, off, n) == Option::Some(le_load(data, off as int, n)));
    le_load_bound(data, off as int, n);
}

// ── Instruction semantics ──────────────────────────────────────────────────

/// Byte count for a LD/LDX size modifier (:520-525, :540-545);
/// `None` = invalid size, the kernel's first kill arm.
pub open spec fn size_bytes(size: u16) -> Option<int> {
    if size == BPF_W {
        Some(4)
    } else if size == BPF_H {
        Some(2)
    } else if size == BPF_B {
        Some(1)
    } else {
        None
    }
}

/// LD/LDX value source (:526-534, :546-554); `None` = kill.
pub open spec fn ld_val(data: Seq<u8>, m: Machine, insn: Insn, n: int) -> Option<u32> {
    let mode = insn.code & 0xe0;
    if mode == BPF_IMM {
        Some(insn.k)
    } else if mode == BPF_ABS {
        load_abs(data, insn.k, n)
    } else if mode == BPF_MEM {
        Some(m.mem[scratch_index(insn.k)])
    } else {
        None
    }
}

/// ALU result (:563-585); `None` = kill (div-by-zero :572, unknown op :583).
/// In Verus spec code `+ - *` on machine ints are mathematical, so the
/// wrapping result is the truncating `as u32` cast -- matching the kernel's
/// `wrapping_*` methods.
pub open spec fn alu_value(op: u16, src: u16, a: u32, x: u32, k: u32) -> Option<u32> {
    let val = if src == 0 { k } else { x };
    if op == BPF_ADD {
        Some((a + val) as u32)
    } else if op == BPF_SUB {
        Some((a - val) as u32)
    } else if op == BPF_MUL {
        Some((a * val) as u32)
    } else if op == BPF_DIV {
        if val == 0 {
            None
        } else {
            Some(a / val)
        }
    } else if op == BPF_OR {
        Some(a | val)
    } else if op == BPF_AND {
        Some(a & val)
    } else if op == BPF_XOR {
        Some(a ^ val)
    } else if op == BPF_LSH {
        Some(a << (val % 32))
    } else if op == BPF_RSH {
        Some(a >> (val % 32))
    } else if op == BPF_NEG {
        Some((0u32 - a) as u32)
    } else {
        None
    }
}

/// Jump condition (:588-595); `None` = unknown opcode, a kill.
pub open spec fn jump_cond(op: u16, a: u32, k: u32) -> Option<bool> {
    if op == BPF_JA {
        Some(true)
    } else if op == BPF_JEQ {
        Some(a == k)
    } else if op == BPF_JGT {
        Some(a > k)
    } else if op == BPF_JGE {
        Some(a >= k)
    } else if op == BPF_JSET {
        Some((a & k) != 0)
    } else {
        None
    }
}

/// Kernel jump target: pc was already incremented (:514), then jt/jf is
/// added (:597-600). NOTE the kernel uses jt/jf for BPF_JA as well (classic
/// cBPF adds k; install validation checks JA with k, :669).
pub open spec fn jump_target(pc: int, insn: Insn, cond: bool) -> int {
    pc + 1 + (if cond { insn.jt as int } else { insn.jf as int })
}

/// One instruction of `evaluate` (:510-616). The guard is the fetch bound
/// (S1): `insns[pc]` is read only when `0 <= pc < insn_cnt(insns)`, and
/// `run` calls this under the same guard.
pub open spec fn step(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine) -> Outcome {
    if pc < 0 || pc >= insn_cnt(insns) {
        Outcome::Kill
    } else {
        step_at(insns, data, pc, m)
    }
}

/// `step`'s in-bounds body: the kernel's `match class` arms.
pub open spec fn step_at(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine) -> Outcome {
    let insn = insns[pc];
    let class = insn.code & BPF_CLASS_MASK;
    if class == BPF_LD || class == BPF_LDX {
        match size_bytes(insn.code & 0x18) {
            Option::None => Outcome::Kill,
            Option::Some(n) => match ld_val(data, m, insn, n) {
                Option::None => Outcome::Kill,
                Option::Some(v) => Outcome::Next {
                    pc: pc + 1,
                    st: if class == BPF_LD { with_a(m, v) } else { with_x(m, v) },
                },
            },
        }
    } else if class == BPF_ST || class == BPF_STX {
        Outcome::Next {
            pc: pc + 1,
            st: Machine {
                a: m.a,
                x: m.x,
                mem: m.mem.update(scratch_index(insn.k), if class == BPF_ST { m.a } else { m.x }),
            },
        }
    } else if class == BPF_ALU {
        match alu_value(insn.code & 0xf0, insn.code & 0x08, m.a, m.x, insn.k) {
            Option::None => Outcome::Kill,
            Option::Some(v) => Outcome::Next { pc: pc + 1, st: with_a(m, v) },
        }
    } else if class == BPF_JMP {
        match jump_cond(insn.code & 0xf0, m.a, insn.k) {
            Option::None => Outcome::Kill,
            Option::Some(cond) => {
                let target = jump_target(pc, insn, cond);
                if target >= insn_cnt(insns) {
                    Outcome::Kill
                } else {
                    Outcome::Next { pc: target, st: m }
                }
            },
        }
    } else if class == BPF_RET {
        Outcome::Done(from_ret(insn.k))
    } else if class == BPF_MISC {
        let op = insn.code & 0xf0;
        if op == BPF_TAX {
            Outcome::Next { pc: pc + 1, st: with_x(m, m.a) }
        } else if op == BPF_TXA {
            Outcome::Next { pc: pc + 1, st: with_a(m, m.x) }
        } else {
            Outcome::Kill
        }
    } else {
        Outcome::Kill
    }
}

// ── Run loop ───────────────────────────────────────────────────────────────

/// Prepend to the pc trace.
pub open spec fn cons_pc(pc: int, rest: Seq<int>) -> Seq<int> {
    seq![pc].add(rest)
}

/// Tail of a pc trace (vstd's Seq has no `tail` method).
pub open spec fn pc_tail(s: Seq<int>) -> Seq<int> {
    s.subrange(1, s.len() as int)
}

proof fn cons_pc_facts(pc: int, rest: Seq<int>)
    ensures
        cons_pc(pc, rest).len() == rest.len() + 1,
        cons_pc(pc, rest)[0] == pc,
        pc_tail(cons_pc(pc, rest)) == rest,
{
    let c = cons_pc(pc, rest);
    assert(c.len() == rest.len() + 1);
    assert(c[0] == pc);
    assert(pc_tail(c) == rest) by {
        assert(pc_tail(c).len() == rest.len());
        assert forall|i: int| 0 <= i < rest.len() implies #[trigger] pc_tail(c)[i] == rest[i] by {
            assert(pc_tail(c)[i] == c[i + 1]);
        }
        assert(pc_tail(c) =~= rest);
    }
}

/// Every element of `s` lies in `[lo, hi)`.
pub open spec fn all_in_range(s: Seq<int>, lo: int, hi: int) -> bool
    decreases s.len()
{
    if s.len() == 0 {
        true
    } else {
        lo <= s[0] < hi && all_in_range(pc_tail(s), lo, hi)
    }
}

proof fn all_in_range_cons(pc: int, rest: Seq<int>, lo: int, hi: int)
    ensures all_in_range(cons_pc(pc, rest), lo, hi) == (lo <= pc < hi && all_in_range(rest, lo, hi))
{
    cons_pc_facts(pc, rest);
}

proof fn all_in_range_empty(lo: int, hi: int)
    ensures all_in_range(Seq::<int>::empty(), lo, hi)
{
}

proof fn all_in_range_single(pc: int, lo: int, hi: int)
    requires lo <= pc < hi
    ensures all_in_range(seq![pc], lo, hi)
{
    assert(seq![pc].len() == 1);
    assert(seq![pc][0] == pc);
    assert(pc_tail(seq![pc]).len() == 0);
    assert(all_in_range(pc_tail(seq![pc]), lo, hi));
    assert(all_in_range(seq![pc], lo, hi));
}

/// Interpreter result plus the ghost trace of fetched pcs.
pub struct Exec {
    pub action: Action,
    pub pcs: Seq<int>,
}

/// The kernel's `while pc < instructions.len()` loop (:511-617) with a step
/// budget (one unit per executed instruction), the fell-off-end kill (:619)
/// and a fail-closed exhaustion.
pub open spec fn run(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine, fuel: nat) -> Exec
    decreases fuel
{
    if fuel == 0 {
        Exec { action: kill_process(), pcs: Seq::empty() }
    } else if pc < 0 || pc >= insn_cnt(insns) {
        Exec { action: kill_process(), pcs: Seq::empty() }
    } else {
        match step(insns, data, pc, m) {
            Outcome::Next { pc: pc2, st: m2 } => {
                let e = run(insns, data, pc2, m2, (fuel - 1) as nat);
                Exec { action: e.action, pcs: cons_pc(pc, e.pcs) }
            },
            Outcome::Done(a) => Exec { action: a, pcs: seq![pc] },
            Outcome::Kill => Exec { action: kill_process(), pcs: seq![pc] },
        }
    }
}

// ── S1/S2: pc and scratch invariants across one step ───────────────────────

/// The invariant a `Next` outcome carries: pc strictly advances without
/// passing the filter, and the machine keeps 16 scratch slots.
pub open spec fn next_ok(o: Outcome, pc: int, len: int) -> bool {
    match o {
        Outcome::Next { pc: pc2, st } => pc < pc2 <= len && machine_wf(st),
        _ => true,
    }
}

proof fn step_next_ok(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine)
    requires 0 <= pc < insn_cnt(insns), machine_wf(m)
    ensures next_ok(step(insns, data, pc, m), pc, insn_cnt(insns))
{
    let insn = insns[pc];
    let class = insn.code & BPF_CLASS_MASK;
    if class == BPF_LD || class == BPF_LDX {
        match size_bytes(insn.code & 0x18) {
            Option::None => {},
            Option::Some(n) => match ld_val(data, m, insn, n) {
                Option::None => {},
                Option::Some(v) => {
                    assert(pc < pc + 1 <= insn_cnt(insns));
                },
            },
        }
    } else if class == BPF_ST || class == BPF_STX {
        assert(m.mem.update(scratch_index(insn.k), m.a).len() == SCRATCH_SLOTS);
    } else if class == BPF_ALU {
        match alu_value(insn.code & 0xf0, insn.code & 0x08, m.a, m.x, insn.k) {
            Option::None => {},
            Option::Some(v) => {
                assert(pc < pc + 1 <= insn_cnt(insns));
            },
        }
    } else if class == BPF_JMP {
        match jump_cond(insn.code & 0xf0, m.a, insn.k) {
            Option::None => {},
            Option::Some(cond) => {
                let target = jump_target(pc, insn, cond);
                if target >= insn_cnt(insns) {
                } else {
                    assert(insn.jt as int >= 0 && insn.jf as int >= 0);
                    assert(pc < target);
                }
            },
        }
    } else if class == BPF_RET {
    } else if class == BPF_MISC {
        let op = insn.code & 0xf0;
        if op == BPF_TAX {
            assert(pc < pc + 1 <= insn_cnt(insns));
        } else if op == BPF_TXA {
            assert(pc < pc + 1 <= insn_cnt(insns));
        }
    }
}

// S1: every fetched pc is a valid index into the filter.
proof fn run_pcs_in_bounds(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine, fuel: nat)
    requires 0 <= pc <= insn_cnt(insns), machine_wf(m)
    ensures all_in_range(run(insns, data, pc, m, fuel).pcs, 0, insn_cnt(insns))
    decreases fuel
{
    if fuel == 0 {
        assert(run(insns, data, pc, m, fuel).pcs.len() == 0);
        assert(run(insns, data, pc, m, fuel).pcs =~= Seq::<int>::empty());
        all_in_range_empty(0, insn_cnt(insns));
    } else if pc >= insn_cnt(insns) {
        assert(run(insns, data, pc, m, fuel).pcs.len() == 0);
        assert(run(insns, data, pc, m, fuel).pcs =~= Seq::<int>::empty());
        all_in_range_empty(0, insn_cnt(insns));
    } else {
        let o = step(insns, data, pc, m);
        step_next_ok(insns, data, pc, m);
        match o {
            Outcome::Done(a) => {
                assert(run(insns, data, pc, m, fuel).pcs == seq![pc]);
                all_in_range_single(pc, 0, insn_cnt(insns));
            },
            Outcome::Kill => {
                assert(run(insns, data, pc, m, fuel).pcs == seq![pc]);
                all_in_range_single(pc, 0, insn_cnt(insns));
            },
            Outcome::Next { pc: pc2, st: m2 } => {
                assert(next_ok(o, pc, insn_cnt(insns)));
                assert(pc < pc2 <= insn_cnt(insns));
                assert(machine_wf(m2));
                run_pcs_in_bounds(insns, data, pc2, m2, (fuel - 1) as nat);
                all_in_range_cons(pc, run(insns, data, pc2, m2, (fuel - 1) as nat).pcs, 0, insn_cnt(insns));
                assert(all_in_range(cons_pc(pc, run(insns, data, pc2, m2, (fuel - 1) as nat).pcs), 0, insn_cnt(insns)));
                assert(run(insns, data, pc, m, fuel).pcs
                    == cons_pc(pc, run(insns, data, pc2, m2, (fuel - 1) as nat).pcs));
            },
        }
    }
}

// S4 aux: the trace has at most `fuel` entries (one fetch per budget unit).
proof fn run_pcs_len_le_fuel(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine, fuel: nat)
    ensures run(insns, data, pc, m, fuel).pcs.len() <= fuel
    decreases fuel
{
    if fuel == 0 {
    } else if pc < 0 || pc >= insn_cnt(insns) {
        assert(run(insns, data, pc, m, fuel).pcs.len() == 0);
    } else {
        match step(insns, data, pc, m) {
            Outcome::Done(a) => {
                assert(run(insns, data, pc, m, fuel).pcs.len() == 1);
            },
            Outcome::Kill => {
                assert(run(insns, data, pc, m, fuel).pcs.len() == 1);
            },
            Outcome::Next { pc: pc2, st: m2 } => {
                run_pcs_len_le_fuel(insns, data, pc2, m2, (fuel - 1) as nat);
                assert(run(insns, data, pc, m, fuel).pcs
                    == cons_pc(pc, run(insns, data, pc2, m2, (fuel - 1) as nat).pcs));
                cons_pc_facts(pc, run(insns, data, pc2, m2, (fuel - 1) as nat).pcs);
            },
        }
    }
}

// ── S4: termination / budget irrelevance ───────────────────────────────────

// S4: once the budget covers the remaining filter (`fuel >= len - pc`), it
// never matters. Forward-only jumps make pc strictly increase
// (`step_next_ok`), so the run ends within `len - pc` instructions.
proof fn run_fuel_irrelevant(
    insns: Seq<Insn>,
    data: Seq<u8>,
    pc: int,
    m: Machine,
    f1: nat,
    f2: nat,
)
    requires
        0 <= pc <= insn_cnt(insns),
        machine_wf(m),
        f1 >= insn_cnt(insns) - pc,
        f2 >= insn_cnt(insns) - pc,
    ensures
        run(insns, data, pc, m, f1).action == run(insns, data, pc, m, f2).action,
        run(insns, data, pc, m, f1).pcs == run(insns, data, pc, m, f2).pcs,
    decreases (insn_cnt(insns) - pc) as nat
{
    if pc >= insn_cnt(insns) {
        assert(run(insns, data, pc, m, f1).action == kill_process());
        assert(run(insns, data, pc, m, f2).action == kill_process());
        assert(run(insns, data, pc, m, f1).pcs.len() == 0);
        assert(run(insns, data, pc, m, f2).pcs.len() == 0);
    } else {
        assert(f1 >= 1 && f2 >= 1);
        let o = step(insns, data, pc, m);
        step_next_ok(insns, data, pc, m);
        match o {
            Outcome::Done(a) => {
                assert(run(insns, data, pc, m, f1).action == a);
                assert(run(insns, data, pc, m, f2).action == a);
                assert(run(insns, data, pc, m, f1).pcs == seq![pc]);
                assert(run(insns, data, pc, m, f2).pcs == seq![pc]);
            },
            Outcome::Kill => {
                assert(run(insns, data, pc, m, f1).action == kill_process());
                assert(run(insns, data, pc, m, f2).action == kill_process());
                assert(run(insns, data, pc, m, f1).pcs == seq![pc]);
                assert(run(insns, data, pc, m, f2).pcs == seq![pc]);
            },
            Outcome::Next { pc: pc2, st: m2 } => {
                assert(next_ok(o, pc, insn_cnt(insns)));
                assert(pc < pc2 <= insn_cnt(insns));
                assert(machine_wf(m2));
                assert((f1 - 1) as nat >= insn_cnt(insns) - pc2);
                assert((f2 - 1) as nat >= insn_cnt(insns) - pc2);
                run_fuel_irrelevant(insns, data, pc2, m2, (f1 - 1) as nat, (f2 - 1) as nat);
                assert(run(insns, data, pc, m, f1).action
                    == run(insns, data, pc2, m2, (f1 - 1) as nat).action);
                assert(run(insns, data, pc, m, f2).action
                    == run(insns, data, pc2, m2, (f2 - 1) as nat).action);
                assert(run(insns, data, pc, m, f1).pcs
                    == cons_pc(pc, run(insns, data, pc2, m2, (f1 - 1) as nat).pcs));
                assert(run(insns, data, pc, m, f2).pcs
                    == cons_pc(pc, run(insns, data, pc2, m2, (f2 - 1) as nat).pcs));
            },
        }
    }
}

// ── S5: fail-closed paths (one per kernel `return KillProcess`) ────────────

proof fn kill_process_is_kill()
    ensures is_kill(kill_process())
{
}

// S5 (budget): a step budget of zero returns the fail-closed kill.
proof fn run_zero_fail_closed(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine)
    ensures is_kill(run(insns, data, pc, m, 0).action)
{
    assert(run(insns, data, pc, m, 0).action == kill_process());
}

// S5 (fell off end, :619): a pc outside the filter returns kill.
proof fn run_off_end_fail_closed(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine, fuel: nat)
    requires pc < 0 || pc >= insn_cnt(insns)
    ensures is_kill(run(insns, data, pc, m, fuel).action)
{
    if fuel == 0 {
        assert(run(insns, data, pc, m, fuel).action == kill_process());
    } else {
        assert(run(insns, data, pc, m, fuel).action == kill_process());
    }
}

// S5 (step kill): a `Kill` outcome surfaces as the fail-closed action.
proof fn run_kill_fail_closed(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine, fuel: nat)
    requires
        fuel > 0,
        0 <= pc < insn_cnt(insns),
        step(insns, data, pc, m) == Outcome::Kill,
    ensures is_kill(run(insns, data, pc, m, fuel).action)
{
    assert(run(insns, data, pc, m, fuel).action == kill_process());
}

// S5 (:524, :544): LD/LDX with an invalid size modifier.
proof fn step_bad_size_kills(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine)
    requires
        0 <= pc < insn_cnt(insns),
        (insns[pc].code & BPF_CLASS_MASK) == BPF_LD || (insns[pc].code & BPF_CLASS_MASK) == BPF_LDX,
        size_bytes(insns[pc].code & 0x18) == Option::None,
    ensures step(insns, data, pc, m) == Outcome::Kill
{
}

// S5 (:533, :554): LD/LDX with an invalid addressing mode.
proof fn step_bad_mode_kills(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine, n: int)
    requires
        0 <= pc < insn_cnt(insns),
        (insns[pc].code & BPF_CLASS_MASK) == BPF_LD || (insns[pc].code & BPF_CLASS_MASK) == BPF_LDX,
        size_bytes(insns[pc].code & 0x18) == Option::Some(n),
        (insns[pc].code & 0xe0) != BPF_IMM,
        (insns[pc].code & 0xe0) != BPF_ABS,
        (insns[pc].code & 0xe0) != BPF_MEM,
    ensures step(insns, data, pc, m) == Outcome::Kill
{
}

// S5 (:530, :550): ABS load outside the seccomp_data window.
proof fn step_abs_oob_kills(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine, n: int)
    requires
        0 <= pc < insn_cnt(insns),
        (insns[pc].code & BPF_CLASS_MASK) == BPF_LD || (insns[pc].code & BPF_CLASS_MASK) == BPF_LDX,
        size_bytes(insns[pc].code & 0x18) == Option::Some(n),
        (insns[pc].code & 0xe0) == BPF_ABS,
        (insns[pc].k as int) + n > data.len(),
    ensures step(insns, data, pc, m) == Outcome::Kill
{
    assert(load_abs(data, insns[pc].k, n) == Option::None);
}

// S5 (:572): division by zero.
proof fn step_div_zero_kills(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine)
    requires
        0 <= pc < insn_cnt(insns),
        (insns[pc].code & BPF_CLASS_MASK) == BPF_ALU,
        (insns[pc].code & 0xf0) == BPF_DIV,
        (insns[pc].code & 0x08) == 0,
        insns[pc].k == 0,
    ensures step(insns, data, pc, m) == Outcome::Kill
{
}

// S5 (:583): unknown ALU op.
proof fn step_bad_alu_kills(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine)
    requires
        0 <= pc < insn_cnt(insns),
        (insns[pc].code & BPF_CLASS_MASK) == BPF_ALU,
        alu_value(insns[pc].code & 0xf0, insns[pc].code & 0x08, m.a, m.x, insns[pc].k)
            == Option::None,
    ensures step(insns, data, pc, m) == Outcome::Kill
{
}

// S5 (:594): unknown jump op.
proof fn step_bad_jmp_kills(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine)
    requires
        0 <= pc < insn_cnt(insns),
        (insns[pc].code & BPF_CLASS_MASK) == BPF_JMP,
        jump_cond(insns[pc].code & 0xf0, m.a, insns[pc].k) == Option::None,
    ensures step(insns, data, pc, m) == Outcome::Kill
{
}

// S5 (:601-602): jump target past the filter.
proof fn step_jump_oob_kills(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine, cond: bool)
    requires
        0 <= pc < insn_cnt(insns),
        (insns[pc].code & BPF_CLASS_MASK) == BPF_JMP,
        jump_cond(insns[pc].code & 0xf0, m.a, insns[pc].k) == Option::Some(cond),
        jump_target(pc, insns[pc], cond) >= insn_cnt(insns),
    ensures step(insns, data, pc, m) == Outcome::Kill
{
}

// S5 (:612): unknown MISC op.
proof fn step_bad_misc_kills(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine)
    requires
        0 <= pc < insn_cnt(insns),
        (insns[pc].code & BPF_CLASS_MASK) == BPF_MISC,
        (insns[pc].code & 0xf0) != BPF_TAX,
        (insns[pc].code & 0xf0) != BPF_TXA,
    ensures step(insns, data, pc, m) == Outcome::Kill
{
}

// S5 (RET side): a RET with unknown action bits returns a kill action.
// `from_ret` is the model above; the existing `from_ret_unknown_kills`
// covers it, restated here for the interpreter's Done arm.
proof fn step_ret_unknown_kills(insns: Seq<Insn>, data: Seq<u8>, pc: int, m: Machine)
    requires
        0 <= pc < insn_cnt(insns),
        (insns[pc].code & BPF_CLASS_MASK) == BPF_RET,
        !action_bits_known(insns[pc].k & 0xffff_0000),
    ensures is_kill(match step(insns, data, pc, m) { Outcome::Done(a) => a, _ => kill_process() })
{
    from_ret_unknown_kills(insns[pc].k);
    assert(step(insns, data, pc, m) == Outcome::Done(from_ret(insns[pc].k)));
}

// ── Action-mapping witnesses (the interpreter's RET arm) ──────────────────

// The initial machine has 16 scratch slots.
proof fn init_machine_wf()
    ensures machine_wf(init_machine())
{
}

// SECCOMP_RET_LOG maps to Allow (no kernel log sink is plumbed).
proof fn from_ret_log_allows()
    ensures is_allow(from_ret(0x7ff0_0000))
{
    assert(from_ret(0x7ff0_0000).kind == 0) by (compute);
}

// SECCOMP_RET_USER_NOTIF maps to the USER_NOTIF kind: non-Allow, non-kill.
proof fn from_ret_user_notif_kind()
    ensures is_user_notif(from_ret(0x7fc0_0000))
{
    assert(from_ret(0x7fc0_0000).kind == 6) by (compute);
}

// Unknown action bits map to the UNKNOWN kind, which `is_kill` treats as a kill.
proof fn from_ret_unknown_kind()
    ensures is_kill(from_ret(0xdead_beef))
{
    assert(from_ret(0xdead_beef).kind == 5) by (compute);
}

} // verus!

// Standalone-file entry point so `verus seccomp.vrs` can verify the file.
fn main() {}

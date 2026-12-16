//! Formal verification of two pure kernel computations.
//!
//! Standalone abstract models (AGENTS.md §13: hand-copied models, not
//! compiled or linked against the kernel binary) of:
//! 1. flock range resolution (`flock_range`,
//!    `crates/kernel/src/arch/x86_64/syscalls/fsio.rs:453-475`): resolve
//!    `l_whence`/`l_start`/`l_len` against a cursor/size base to an
//!    inclusive `[start, end]` byte range, `Err(EINVAL)` being modelled
//!    as `None`.
//! 2. `PTRACE_GET_SYSCALL_INFO` payload lengths
//!    (`crates/kernel/src/arch/x86_64/syscalls/misc.rs:1463-1512`; the
//!    return-value match proper is at :1508-1512): entry op `1` returns
//!    `80`, exit op `2` returns `33`, every other op returns `24`.
//!
//! Scope limits / abstractions:
//! - `flock_range`: positions are abstract `int`s and the kernel's
//!   `u64::MAX` to-EOF end is abstracted as `maxr()` (called MAXR in
//!   comments below; a spec fn, not a `const`, per `locks.rs`). `maxr()`
//!   is the same concrete ceiling `locks.rs` uses for range locks, and
//!   the theorems quantify over points with `start <= maxr()`. A sum
//!   above `maxr()` is treated as the kernel's `checked_add` failure
//!   (`None`/`EINVAL`): the abstract ceiling plays the role of
//!   `u64::MAX` for the end addition. The model does not bound
//!   `base`/`l_start`/`l_len` to the kernel's `i64` range (the parsed
//!   `FlockReq` fields `l_start`/`l_len` are `i64`, fsio.rs:362-363, and
//!   cursor/size reach `flock_range` as `i64`); with those concrete
//!   `i64` bounds the end `checked_add` at fsio.rs:471 is in fact
//!   unreachable (a checked `i64` start is `<= i64::MAX` and
//!   `l_len - 1 <= i64::MAX - 1` as `u64`, so the sum is
//!   `<= u64::MAX - 2`). The `> maxr()` end branch is retained to mirror
//!   the kernel's checked-add shape in the abstract int model, not as a
//!   claim that it fires for concrete `i64` requests at this ceiling.
//!   Likewise the start `checked_add` (fsio.rs:460) is modelled by the
//!   `start < 0 || start > maxr()` guard, keeping the kernel's order:
//!   invalid resolved start is rejected before `l_len` is examined.
//! - Not modelled for flock: `FlockReq` parsing from the user pointer,
//!   how cursor/size are obtained, lock-table insertion and conflicts,
//!   blocking waits, and `F_GETLK` result reporting.
//! - `payload_len`: `op` is the kernel's `syscall_info_op: u8`
//!   (`crates/kernel/src/tasks.rs:912`, set to `1` on syscall entry and
//!   `2` on exit at `syscalls/mod.rs:457,463`), modelled as an abstract
//!   `int` so the fallback arm quantifies over every non-`1`/`2` value.
//!   Not modelled: the 88-byte user-range validation, ptrace target /
//!   permission checks, the struct writes themselves, syscall argument
//!   and return contents, and the `is_error` predicate
//!   (`-4095..0` contains the return value, misc.rs:1501-1502) — only
//!   the returned lengths and the fixed layout offsets are modelled.

use vstd::prelude::*;

verus! {

// ---------------------------------------------------------------------------
// 1. flock range resolution (fsio.rs:453-475)
// ---------------------------------------------------------------------------

/// Abstract EOF / arithmetic ceiling, standing in for the kernel's
/// `u64::MAX` inclusive end (fsio.rs:466) and for its `checked_add`
/// overflow boundary (fsio.rs:460,471). Same concrete value as
/// `locks.rs::maxr()`: any fixed bound above the ordinary byte
/// positions the theorems quantify over works.
pub open spec fn maxr() -> int {
    1_000_000_000_000
}

/// Whence-selected base (fsio.rs:454-459): `0` SEEK_SET bases at `0`,
/// `1` SEEK_CUR at the file cursor, `2` SEEK_END at the file size, and
/// any other `l_whence` is `EINVAL` (`None` here).
pub open spec fn flock_base(whence: int, cursor: int, size: int) -> Option<int> {
    if whence == 0 {
        Some(0)
    } else if whence == 1 {
        Some(cursor)
    } else if whence == 2 {
        Some(size)
    } else {
        None
    }
}

/// `flock_range` body given a resolved `base`, mirroring the kernel's
/// guard order (fsio.rs:460-474) in abstract `int` arithmetic:
/// - invalid resolved start (`start < 0`, or the modelled `checked_add`
///   overflow `start > maxr()`) -> `None`;
/// - `l_len == 0` -> to-EOF range `(start, maxr())`, i.e. `(start,
///   u64::MAX)` in the kernel;
/// - `l_len < 0` -> `None`;
/// - end `start + l_len - 1` beyond MAXR (modelled `checked_add`
///   overflow) -> `None`;
/// - otherwise `(start, start + l_len - 1)`, an inclusive range.
pub open spec fn flock_range_from_base(base: int, l_start: int, l_len: int) -> Option<(int, int)> {
    let start = base + l_start;
    if start < 0 || start > maxr() {
        None
    } else if l_len == 0 {
        Some((start, maxr()))
    } else if l_len < 0 {
        None
    } else if start + l_len - 1 > maxr() {
        None
    } else {
        Some((start, start + l_len - 1))
    }
}

/// Full `flock_range` model: invalid whence -> `None` (fsio.rs:458),
/// otherwise the from-base computation (fsio.rs:460-474).
pub open spec fn flock_range_model(
    whence: int, cursor: int, size: int, l_start: int, l_len: int,
) -> Option<(int, int)> {
    match flock_base(whence, cursor, size) {
        None => None,
        Some(base) => flock_range_from_base(base, l_start, l_len),
    }
}

/// INVARIANT: whence selection is exactly SEEK_SET -> 0, SEEK_CUR ->
/// cursor, SEEK_END -> size (fsio.rs:455-457), for every cursor/size.
pub proof fn flock_base_whence_selection(cursor: int, size: int)
    ensures
        flock_base(0, cursor, size) == Some(0),
        flock_base(1, cursor, size) == Some(cursor),
        flock_base(2, cursor, size) == Some(size),
{
    assert(flock_base(0, cursor, size) == Some(0));
    assert(flock_base(1, cursor, size) == Some(cursor));
    assert(flock_base(2, cursor, size) == Some(size));
}

/// INVARIANT: a whence outside `{0, 1, 2}` is rejected (`EINVAL`) at
/// every `l_start`/`l_len` — the kernel returns before the start/len
/// arithmetic is reached (fsio.rs:458).
pub proof fn flock_invalid_whence_none(
    whence: int, cursor: int, size: int, l_start: int, l_len: int,
)
    requires
        whence != 0 && whence != 1 && whence != 2,
    ensures
        flock_base(whence, cursor, size) == None,
        flock_range_model(whence, cursor, size, l_start, l_len) == None,
{
    assert(flock_base(whence, cursor, size) == None);
    assert(flock_range_model(whence, cursor, size, l_start, l_len) == None);
}

/// INVARIANT: an invalid resolved start is rejected before `l_len` is
/// examined — both a negative start (`start < 0`, fsio.rs:461-463) and
/// the modelled start-overflow case (`start > maxr()`, the `checked_add`
/// at fsio.rs:460) yield `None` for every `l_len`, including `0`.
pub proof fn flock_from_base_invalid_start_none(
    base: int, l_start: int, l_len: int, cursor: int, size: int,
)
    requires
        base + l_start < 0 || base + l_start > maxr(),
    ensures
        flock_range_from_base(base, l_start, l_len) == None,
        (base == 0 && l_start < 0)
            ==> flock_range_model(0, cursor, size, l_start, l_len) == None,
        (base == 0 && l_start > maxr())
            ==> flock_range_model(0, cursor, size, l_start, l_len) == None,
{
    assert(flock_range_from_base(base, l_start, l_len) == None);
    assert((base == 0 && l_start < 0)
        ==> flock_range_model(0, cursor, size, l_start, l_len) == None);
    assert((base == 0 && l_start > maxr())
        ==> flock_range_model(0, cursor, size, l_start, l_len) == None);
}

/// INVARIANT: with a valid resolved start, a negative `l_len` is
/// rejected (`EINVAL`, fsio.rs:468-470). (The `l_len == 0` to-EOF arm
/// is tested first in the kernel, but the two signs are disjoint.)
pub proof fn flock_from_base_negative_len_none(
    base: int, l_start: int, l_len: int, cursor: int, size: int,
)
    requires
        0 <= base + l_start && base + l_start <= maxr(),
        l_len < 0,
    ensures
        flock_range_from_base(base, l_start, l_len) == None,
        (base == 0 && 0 <= l_start && l_start <= maxr())
            ==> flock_range_model(0, cursor, size, l_start, l_len) == None,
{
    assert(flock_range_from_base(base, l_start, l_len) == None);
    assert((base == 0 && 0 <= l_start && l_start <= maxr())
        ==> flock_range_model(0, cursor, size, l_start, l_len) == None);
}

/// INVARIANT: with a valid resolved start and `l_len > 0`, an end
/// `start + l_len - 1` beyond MAXR is the modelled `checked_add`
/// overflow of fsio.rs:471 and is rejected. (See the header on why
/// this branch is abstract-model shape rather than a reachable
/// concrete-`i64` case.)
pub proof fn flock_from_base_end_overflow_none(
    base: int, l_start: int, l_len: int, cursor: int, size: int,
)
    requires
        0 <= base + l_start && base + l_start <= maxr(),
        l_len > 0,
        base + l_start + l_len - 1 > maxr(),
    ensures
        flock_range_from_base(base, l_start, l_len) == None,
        (base == 0 && 0 <= l_start && l_start <= maxr() && l_len > 0
            && l_start + l_len - 1 > maxr())
            ==> flock_range_model(0, cursor, size, l_start, l_len) == None,
{
    assert(flock_range_from_base(base, l_start, l_len) == None);
    assert((base == 0 && 0 <= l_start && l_start <= maxr() && l_len > 0
            && l_start + l_len - 1 > maxr())
        ==> flock_range_model(0, cursor, size, l_start, l_len) == None);
}

/// INVARIANT (SEEK_SET, positive length): base `0`, `l_start >= 0`,
/// `l_len > 0` and no end overflow resolve to
/// `(l_start, l_start + l_len - 1)` (fsio.rs:454-474). The `l_len == 1`
/// special case is the single-byte range `(l_start, l_start)`.
pub proof fn flock_seek_set_positive_len(cursor: int, size: int, l_start: int, l_len: int)
    requires
        0 <= l_start,
        l_len > 0,
        l_start + l_len - 1 <= maxr(),
    ensures
        flock_range_model(0, cursor, size, l_start, l_len)
            == Some((l_start, l_start + l_len - 1)),
        (l_len == 1) ==> flock_range_model(0, cursor, size, l_start, l_len)
            == Some((l_start, l_start)),
{
    assert(flock_range_model(0, cursor, size, l_start, l_len)
        == Some((l_start, l_start + l_len - 1)));
    assert((l_len == 1) ==> flock_range_model(0, cursor, size, l_start, l_len)
        == Some((l_start, l_start)));
}

/// INVARIANT (SEEK_SET, zero length): `l_len == 0` locks to EOF, i.e.
/// `(l_start, maxr())` modelling `(l_start, u64::MAX)` (fsio.rs:465-467),
/// for every cursor/size (the whence-0 base ignores both).
pub proof fn flock_seek_set_zero_len_to_eof(cursor: int, size: int, l_start: int)
    requires
        0 <= l_start && l_start <= maxr(),
    ensures
        flock_range_model(0, cursor, size, l_start, 0) == Some((l_start, maxr())),
{
    assert(flock_range_model(0, cursor, size, l_start, 0) == Some((l_start, maxr())));
}

/// INVARIANT (SEEK_CUR / SEEK_END): base is the cursor (whence `1`)
/// resp. the file size (whence `2`) (fsio.rs:456-457); a non-negative
/// resolved start with `l_len > 0` and no end overflow resolves to
/// `(base + l_start, base + l_start + l_len - 1)`, and with
/// `l_len == 0` to the to-EOF range `(base + l_start, maxr())`.
pub proof fn flock_seek_cur_and_end_positive_len(
    cursor: int, size: int, l_start: int, l_len: int,
)
    ensures
        (0 <= cursor + l_start && l_len > 0
            && cursor + l_start + l_len - 1 <= maxr())
            ==> flock_range_model(1, cursor, size, l_start, l_len)
                == Some((cursor + l_start, cursor + l_start + l_len - 1)),
        (0 <= size + l_start && l_len > 0
            && size + l_start + l_len - 1 <= maxr())
            ==> flock_range_model(2, cursor, size, l_start, l_len)
                == Some((size + l_start, size + l_start + l_len - 1)),
        (0 <= cursor + l_start && cursor + l_start <= maxr())
            ==> flock_range_model(1, cursor, size, l_start, 0)
                == Some((cursor + l_start, maxr())),
        (0 <= size + l_start && size + l_start <= maxr())
            ==> flock_range_model(2, cursor, size, l_start, 0)
                == Some((size + l_start, maxr())),
{
    assert((0 <= cursor + l_start && l_len > 0
            && cursor + l_start + l_len - 1 <= maxr())
            ==> flock_range_model(1, cursor, size, l_start, l_len)
                == Some((cursor + l_start, cursor + l_start + l_len - 1)));
    assert((0 <= size + l_start && l_len > 0
            && size + l_start + l_len - 1 <= maxr())
            ==> flock_range_model(2, cursor, size, l_start, l_len)
                == Some((size + l_start, size + l_start + l_len - 1)));
    assert((0 <= cursor + l_start && cursor + l_start <= maxr())
            ==> flock_range_model(1, cursor, size, l_start, 0)
                == Some((cursor + l_start, maxr())));
    assert((0 <= size + l_start && size + l_start <= maxr())
            ==> flock_range_model(2, cursor, size, l_start, 0)
                == Some((size + l_start, maxr())));
}

/// INVARIANT (from-base soundness): every accepted range
/// `Some((s, e))` satisfies `s == base + l_start` with
/// `0 <= s <= maxr()`, `e <= maxr()` and `s <= e`; a positive length
/// spans exactly `e - s == l_len - 1` (inclusive-end arithmetic,
/// fsio.rs:471) and a zero length is the to-EOF range `e == maxr()`.
/// In particular no accepted range has `l_len < 0`.
pub proof fn flock_some_from_base_invariants(
    base: int, l_start: int, l_len: int, s: int, e: int,
)
    requires
        flock_range_from_base(base, l_start, l_len) == Some((s, e)),
    ensures
        s == base + l_start,
        0 <= s && s <= maxr(),
        e <= maxr(),
        s <= e,
        l_len >= 0,
        (l_len > 0) ==> e - s == l_len - 1,
        (l_len == 0) ==> e == maxr(),
{
    assert(s == base + l_start);
    assert(0 <= s && s <= maxr());
    assert(l_len >= 0);
    if l_len == 0 {
        assert(e == maxr());
    } else {
        assert(l_len > 0);
        assert(e == s + l_len - 1);
    }
}

/// INVARIANT (model soundness): every accepted flock range comes from
/// a valid whence, starts at the whence-selected `base + l_start`,
/// and is a well-formed non-negative inclusive range within MAXR with
/// the length span above (fsio.rs:454-474).
pub proof fn flock_some_model_invariants(
    whence: int, cursor: int, size: int, l_start: int, l_len: int, s: int, e: int,
)
    requires
        flock_range_model(whence, cursor, size, l_start, l_len) == Some((s, e)),
    ensures
        whence == 0 || whence == 1 || whence == 2,
        0 <= s && s <= maxr(),
        e <= maxr(),
        s <= e,
        l_len >= 0,
        (l_len > 0) ==> e - s == l_len - 1,
        (l_len == 0) ==> e == maxr(),
        (whence == 0 && s == l_start)
            || (whence == 1 && s == cursor + l_start)
            || (whence == 2 && s == size + l_start),
{
    if whence == 0 {
        assert(flock_range_model(whence, cursor, size, l_start, l_len)
            == flock_range_from_base(0, l_start, l_len));
        flock_some_from_base_invariants(0, l_start, l_len, s, e);
        assert(s == l_start);
        assert(whence == 0 && s == l_start);
    } else if whence == 1 {
        assert(flock_range_model(whence, cursor, size, l_start, l_len)
            == flock_range_from_base(cursor, l_start, l_len));
        flock_some_from_base_invariants(cursor, l_start, l_len, s, e);
        assert(s == cursor + l_start);
        assert(whence == 1 && s == cursor + l_start);
    } else if whence == 2 {
        assert(flock_range_model(whence, cursor, size, l_start, l_len)
            == flock_range_from_base(size, l_start, l_len));
        flock_some_from_base_invariants(size, l_start, l_len, s, e);
        assert(s == size + l_start);
        assert(whence == 2 && s == size + l_start);
    } else {
        assert(flock_range_model(whence, cursor, size, l_start, l_len) == None);
    }
}

// ---------------------------------------------------------------------------
// 2. PTRACE_GET_SYSCALL_INFO payload lengths (misc.rs:1508-1512)
// ---------------------------------------------------------------------------

/// End offset (exclusive) of a fixed-layout field at `off` of `size`
/// bytes in the `ptrace_syscall_info` struct (misc.rs:1482-1491).
pub open spec fn field_end(off: int, size: int) -> int {
    off + size
}

/// Returned payload length per op (misc.rs:1508-1512): entry `1` ->
/// `80`, exit `2` -> `33`, any other op -> `24` (the common prefix:
/// `op`/`arch`/`ip`/`sp` up to the data union at offset 24).
pub open spec fn payload_len(op: int) -> int {
    if op == 1 {
        80
    } else if op == 2 {
        33
    } else {
        24
    }
}

/// End offset (exclusive) of entry argument `i` (0-based) at
/// `32 + i * 8` (misc.rs:1496).
pub open spec fn entry_nth_arg_end(i: int) -> int {
    field_end(32 + i * 8, 8)
}

/// INVARIANT (entry payload): op `1` returns `80`, exactly covering
/// the entry union through all six syscall arguments: `nr` at `24`
/// (8 bytes, misc.rs:1494) and `args[i]` at `32 + i * 8` for
/// `i < 6` (misc.rs:1495-1497), the last argument ending at
/// `32 + 5 * 8 + 8 == 32 + 6 * 8 == 80`.
pub proof fn payload_len_entry_covers_args_end()
    ensures
        payload_len(1) == 80,
        payload_len(1) == 32 + 6 * 8,
        field_end(24, 8) <= payload_len(1),
        entry_nth_arg_end(0) <= payload_len(1),
        entry_nth_arg_end(5) == payload_len(1),
{
    assert(payload_len(1) == 80);
    assert(entry_nth_arg_end(5) == payload_len(1));
}

/// INVARIANT (exit payload): op `2` returns `33`, exactly covering
/// the exit union: `ret` at `24` (8 bytes, misc.rs:1500) followed by
/// the `is_error` byte at `32` (misc.rs:1501-1502), ending at
/// `24 + 9 == 33`.
pub proof fn payload_len_exit_covers_ret_is_error()
    ensures
        payload_len(2) == 33,
        payload_len(2) == 24 + 9,
        field_end(24, 8) <= payload_len(2),
        field_end(32, 1) == payload_len(2),
{
    assert(payload_len(2) == 33);
    assert(field_end(32, 1) == payload_len(2));
}

/// INVARIANT (fallback op and global bounds): every op other than
/// entry/exit returns the common-prefix length `24` (misc.rs:1511);
/// every op's payload is at least that common prefix (offsets `0` to
/// `24` are always returned) and at most `88`, the user range the
/// handler validated before writing (misc.rs:1464), and is one of
/// `24`/`33`/`80`.
pub proof fn payload_len_other_common_prefix_and_bounded(op: int)
    ensures
        (op != 1 && op != 2) ==> payload_len(op) == 24,
        24 <= payload_len(op),
        payload_len(op) <= 88,
        payload_len(op) == 24 || payload_len(op) == 33 || payload_len(op) == 80,
{
    if op == 1 {
        assert(payload_len(op) == 80);
    } else if op == 2 {
        assert(payload_len(op) == 33);
    } else {
        assert(payload_len(op) == 24);
    }
}

/// INVARIANT (fixed layout, non-overlapping and in-buffer): the
/// common fields are sequential and disjoint — `op` slot `[0, 4)`,
/// `arch` (4 bytes) `[4, 8)`, `ip` `[8, 16)`, `sp` `[16, 24)`, data
/// union at `24` (misc.rs:1483-1491) — each field ends where the next
/// begins, and every payload (common `24`, exit `33`, entry `80`)
/// lies within the validated 88-byte buffer.
pub proof fn syscall_info_layout_nonoverlapping()
    ensures
        field_end(0, 4) <= 4,
        field_end(4, 4) <= 8,
        field_end(8, 8) == 16,
        field_end(16, 8) == 24,
        24 <= payload_len(1) && 24 <= payload_len(2),
        field_end(24, 8) <= payload_len(1),
        field_end(24, 8) <= payload_len(2),
        payload_len(1) <= 88 && payload_len(2) <= 88 && 24 <= 88,
{
    assert(payload_len(1) == 80);
    assert(payload_len(2) == 33);
    assert(field_end(0, 4) <= 4);
    assert(field_end(4, 4) <= 8);
    assert(field_end(8, 8) == 16);
    assert(field_end(16, 8) == 24);
}

fn main() {
    // Entry point for Verus verification.
}

} // verus!

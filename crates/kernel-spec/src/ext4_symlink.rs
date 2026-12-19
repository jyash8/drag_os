//! Formal verification of the ext4 fast/slow symlink decision.
//!
//! Standalone abstract model (unlinked miniature, audit C1 style) of the
//! fast-symlink bound in `crates/kernel/src/fs/ext4/mod.rs` (read path
//! `file_size < 60`, write path `target_path.len() < 60`). ext4 stores a
//! symlink target inline in the inode's 60-byte i_block only while the
//! target is STRICTLY shorter than 60 bytes (EXT4_N_BLOCKS * 4,
//! ext4_inode_is_fast_symlink). A target of exactly 60 bytes is a SLOW
//! symlink whose i_block holds block pointers, so a `<=` comparison reads
//! the pointer bytes as the target string (the fontconfig "partial
//! character" bug on every conf.d entry whose target is exactly 60 bytes).
//!
//! Proved:
//! - `read_encode_roundtrip`: with the strict bound, decoding the encoding
//!   of any target returns that target.
//! - `old_bound_counterexample`: with the `<=` bound, a 60-byte target
//!   reads back as the block-pointer bytes, not the target (garbage path).
//! - `is_fast_monotone`: the decision is monotone in the target length.
//!
//! Scope limits: byte values are modelled as `int`; the pointer bytes are
//! an arbitrary `Seq<int>` (instantiated with `garbage()` for the
//! counterexample); the block I/O that follows the pointers is not
//! modelled, only its conclusion that the read does not yield the target.

use vstd::prelude::*;

verus! {

/// Bytes available in the inode body: EXT4_N_BLOCKS (15) * 4.
pub open spec fn inline_max() -> nat { 60 }

/// The correct classification: inline only when strictly shorter.
pub open spec fn is_fast(t: Seq<int>) -> bool { t.len() < inline_max() }

/// The buggy classification the read path used: inline when <= 60.
pub open spec fn is_fast_old(t: Seq<int>) -> bool { t.len() <= inline_max() }

/// Link targets are byte strings.
pub open spec fn is_byte_seq(t: Seq<int>) -> bool {
    forall|i: int| 0 <= i < t.len() ==> 0 <= #[trigger] t[i] < 256
}

/// A constant no 60-byte target can equal: every word is 256, which is
/// not a byte value.
pub open spec fn garbage() -> Seq<int> {
    Seq::new(inline_max(), |_i: int| 256)
}

/// The i_block words of a slow symlink: arbitrary block pointers. The
/// model never depends on their value; the counterexample instantiates
/// them with `garbage()`.
pub open spec fn block_ptr_bytes() -> Seq<int> { garbage() }

/// A symlink inode's payload as the reader sees it.
pub enum Enc {
    /// i_block holds the target bytes inline.
    Fast(Seq<int>),
    /// i_block holds block pointers; the target is in the data block.
    Slow(Seq<int>, Seq<int>),
}

/// Decode: fast reads i_block, slow follows the pointers to the data block.
pub open spec fn read(enc: Enc) -> Seq<int> {
    match enc {
        Enc::Fast(bytes) => bytes,
        Enc::Slow(_ptr, data) => data,
    }
}

/// The correct on-disk encoding of `t`.
pub open spec fn encode(t: Seq<int>) -> Enc {
    if is_fast(t) {
        Enc::Fast(t)
    } else {
        Enc::Slow(block_ptr_bytes(), t)
    }
}

/// The inode as the buggy `<=` classification presents it to `read`:
/// exactly 60 bytes is stored slow (i_block = pointers), but the old bound
/// calls it inline and hands i_block back as the target bytes.
pub open spec fn old_encode(t: Seq<int>) -> Enc {
    if is_fast_old(t) && !is_fast(t) {
        Enc::Fast(block_ptr_bytes())
    } else {
        encode(t)
    }
}

/// 1. Round trip with the correct strict bound.
pub proof fn read_encode_roundtrip(t: Seq<int>)
    ensures read(encode(t)) == t
{
    if is_fast(t) {
        assert(encode(t) == Enc::Fast(t));
    } else {
        assert(encode(t) == Enc::Slow(block_ptr_bytes(), t));
    }
}

/// 2. Counterexample: the `<=` bound misreads exactly-60-byte targets.
pub proof fn old_bound_counterexample(t: Seq<int>)
    requires
        t.len() == inline_max(),
        is_byte_seq(t),
    ensures read(old_encode(t)) != t
{
    assert(is_fast_old(t));
    assert(!is_fast(t));
    assert(old_encode(t) == Enc::Fast(block_ptr_bytes()));
    assert(read(old_encode(t)) == garbage());
    assert(garbage().len() == inline_max());
    assert(t.len() > 0);
    assert(garbage()[0] == 256);
    assert(t[0] < 256);
}

/// 3. The decision is monotone: a shorter target cannot be slower than a
///    longer fast one.
pub proof fn is_fast_monotone(t1: Seq<int>, t2: Seq<int>)
    requires
        t1.len() <= t2.len(),
        is_fast(t2),
    ensures is_fast(t1)
{
}

fn main() {}

} // verus!

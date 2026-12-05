//! cBPF seccomp filter interpreter.
//!
//! Validates and executes seccomp BPF programs (sock_fprog) against a syscall
//! number. Honest fail-closed semantics: unknown actions kill the process.

use alloc::vec::Vec;

// ────────────────────────────────────────────────────────────────────────────
// cBPF instruction constants (from <linux/filter.h>)
// ────────────────────────────────────────────────────────────────────────────

// Instruction classes
const BPF_LD: u16 = 0x00;
const BPF_LDX: u16 = 0x01;
const BPF_ST: u16 = 0x02;
const BPF_STX: u16 = 0x03;
const BPF_ALU: u16 = 0x04;
const BPF_JMP: u16 = 0x05;
const BPF_MISC: u16 = 0x07;

// ld/lld size modifiers
const BPF_W: u16 = 0x00;
const BPF_H: u16 = 0x08;
const BPF_B: u16 = 0x10;

// ld/lld addressing modes
const BPF_IMM: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_IND: u16 = 0x40;
const BPF_MEM: u16 = 0x60;
const BPF_LEN: u16 = 0x80;
const BPF_MSH: u16 = 0xa0;

// alu ops
const BPF_ADD: u16 = 0x00;
const BPF_SUB: u16 = 0x10;
const BPF_MUL: u16 = 0x20;
const BPF_DIV: u16 = 0x30;
const BPF_OR: u16 = 0x40;
const BPF_AND: u16 = 0x50;
const BPF_XOR: u16 = 0x60;
const BPF_LSH: u16 = 0x70;
const BPF_RSH: u16 = 0x80;
const BPF_NEG: u16 = 0x90;

// Jump ops
const BPF_JA: u16 = 0x00;
const BPF_JEQ: u16 = 0x10;
const BPF_JGT: u16 = 0x20;
const BPF_JGE: u16 = 0x30;
const BPF_JSET: u16 = 0x40;

// ret ops
const BPF_X: u16 = 0x08;

// misc ops
const BPF_TAX: u16 = 0x00;
const BPF_TXA: u16 = 0x80;

// Source class mask
pub(crate) const BPF_CLASS_MASK: u16 = 0x07;
pub(crate) const BPF_RET: u16 = 0x06;
pub(crate) const BPF_K: u16 = 0x00;

// ────────────────────────────────────────────────────────────────────────────
// seccomp return values
// ────────────────────────────────────────────────────────────────────────────

pub(crate) const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
pub(crate) const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;
pub(crate) const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
pub(crate) const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
pub(crate) const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

pub(crate) const SECCOMP_RET_ACTION_MASK: u32 = 0xffff_0000;
pub(crate) const SECCOMP_RET_DATA_MASK: u32 = 0x0000_ffff;

// struct seccomp_data field offsets (from <linux/seccomp.h>)
const OFFSET_NR: u32 = 0;
const OFFSET_ARCH: u32 = 4;
const OFFSET_INSTRUCTION_POINTER: u32 = 8;
const OFFSET_ARGS: u32 = 16;
// AUDIT_ARCH_X86_64 = EM_X86_64 | (__AUDIT_ARCH_LE << 16) = 0x3e | 0x80000000.
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

// ────────────────────────────────────────────────────────────────────────────
// cBPF instruction
// ────────────────────────────────────────────────────────────────────────────

/// One cBPF instruction, matching `struct sock_filter`.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct SockFilter {
    pub(crate) code: u16,
    pub(crate) jt: u8,
    pub(crate) jf: u8,
    pub(crate) k: u32,
}

/// struct sock_fprog from userspace.
#[derive(Clone, Debug)]
#[repr(C)]
pub struct SockFprog {
    pub len: u16,
    pub filter: *const SockFilter,
}

// ────────────────────────────────────────────────────────────────────────────
// Evaluation result
// ────────────────────────────────────────────────────────────────────────────

/// Result of evaluating a seccomp filter against a syscall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeccompAction {
    /// Allow the syscall.
    Allow,
    /// Return `-errno` to userspace.
    Errno(u32),
    /// Deliver SIGSYS to the calling thread.
    Trap,
    /// Kill the calling process immediately.
    KillProcess,
    /// Kill the calling thread immediately.
    KillThread,
}

impl SeccompAction {
    pub fn from_ret(ret: u32) -> Self {
        let action = ret & SECCOMP_RET_ACTION_MASK;
        let data = ret & SECCOMP_RET_DATA_MASK;
        match action {
            SECCOMP_RET_ALLOW => SeccompAction::Allow,
            SECCOMP_RET_ERRNO => SeccompAction::Errno(data),
            SECCOMP_RET_TRAP => SeccompAction::Trap,
            SECCOMP_RET_KILL_PROCESS => SeccompAction::KillProcess,
            SECCOMP_RET_KILL_THREAD => SeccompAction::KillThread,
            _ => SeccompAction::KillProcess, // fail-closed: unknown → kill
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// SeccompFilter
// ────────────────────────────────────────────────────────────────────────────

/// A validated, installed seccomp filter program.
pub struct SeccompFilter {
    pub(crate) instructions: Vec<SockFilter>,
}

impl SeccompFilter {
    /// Parse and validate a `sock_fprog` from userspace.
    ///
    /// Returns `EINVAL` if the program is malformed (bad length, invalid
    //  instructions, out-of-bounds jumps).
    pub fn install(prog: &SockFprog) -> Result<Self, u64> {
        if prog.len == 0 || prog.len > 4096 {
            return Err(super::EINVAL);
        }

        // Snapshot the program from userspace FIRST, then validate the
        // snapshot. Validating through the user pointer and copying
        // afterwards would let a racing thread rewrite instructions
        // between check and copy (SMP TOCTOU). Callers must have
        // range-validated `prog.filter` (validate_user_read_range)
        // before reaching here.
        let filter: Vec<SockFilter> = unsafe {
            core::slice::from_raw_parts(prog.filter, prog.len as usize)
        }
        .to_vec();

        // Validate every instruction.
        for (i, insn) in filter.iter().enumerate() {
            validate_insn(insn, i, filter.len())?;
        }

        // The last instruction must be a return (fail-closed if it falls off).
        let last = filter[filter.len() - 1];
        if (last.code & BPF_CLASS_MASK) != BPF_RET {
            return Err(super::EINVAL);
        }

        Ok(Self { instructions: filter })
    }

    /// Evaluate the filter against a syscall's `seccomp_data`.
    ///
    /// `args` are the syscall's six arguments (rdi, rsi, rdx, r10, r8, r9)
    /// and `ip` is the userspace instruction pointer — the real values,
    /// so argument-keyed filters (`LD ABS` on args[n], IP, arch) decide
    /// on the actual syscall the way Linux's `seccomp_data` does.
    ///
    /// No allocation; bounded loop over instructions.
    pub fn evaluate(&self, nr: u32, args: &[u64; 6], ip: u64) -> SeccompAction {
        // struct seccomp_data (64 bytes on x86-64):
        //   nr@0 (u32), arch@4 (u32), instruction_pointer@8 (u64),
        //   args[0..6]@16 (u64 each, 8-byte stride).
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&nr.to_le_bytes());
        data[4..8].copy_from_slice(&AUDIT_ARCH_X86_64.to_le_bytes());
        data[8..16].copy_from_slice(&ip.to_le_bytes());
        for (i, a) in args.iter().enumerate() {
            data[16 + i * 8..24 + i * 8].copy_from_slice(&a.to_le_bytes());
        }

        let mut a: u32 = 0;
        let mut x: u32 = 0;
        let mut mem: [u32; 16] = [0; 16];

        let mut pc: usize = 0;
        while pc < self.instructions.len() {
            let insn = self.instructions[pc];
            let class = insn.code & BPF_CLASS_MASK;
            pc += 1;

            match class {
                BPF_LD => {
                    let mode = insn.code & 0xe0;
                    let size = insn.code & 0x18;
                    let nbytes = match size {
                        BPF_W => 4,
                        BPF_H => 2,
                        BPF_B => 1,
                        _ => return SeccompAction::KillProcess,
                    };
                    let val = match mode {
                        BPF_IMM => insn.k,
                        BPF_ABS => match load_abs(&data, insn.k, nbytes) {
                            Some(v) => v,
                            None => return SeccompAction::KillProcess,
                        },
                        BPF_MEM => mem[insn.k as usize % 16],
                        _ => return SeccompAction::KillProcess, // invalid → fail closed
                    };
                    a = val;
                }
                BPF_LDX => {
                    let mode = insn.code & 0xe0;
                    let size = insn.code & 0x18;
                    let nbytes = match size {
                        BPF_W => 4,
                        BPF_H => 2,
                        BPF_B => 1,
                        _ => return SeccompAction::KillProcess,
                    };
                    let val = match mode {
                        BPF_IMM => insn.k,
                        BPF_ABS => match load_abs(&data, insn.k, nbytes) {
                            Some(v) => v,
                            None => return SeccompAction::KillProcess,
                        },
                        BPF_MEM => mem[insn.k as usize % 16],
                        _ => return SeccompAction::KillProcess,
                    };
                    x = val;
                }
                BPF_ST => {
                    mem[insn.k as usize % 16] = a;
                }
                BPF_STX => {
                    mem[insn.k as usize % 16] = x;
                }
                BPF_ALU => {
                    let op = insn.code & 0xf0;
                    let src = insn.code & 0x08;
                    let val = if src == 0 { insn.k } else { x };
                    match op {
                        BPF_ADD => a = a.wrapping_add(val),
                        BPF_SUB => a = a.wrapping_sub(val),
                        BPF_MUL => a = a.wrapping_mul(val),
                        BPF_DIV => {
                            if val == 0 {
                                return SeccompAction::KillProcess;
                            }
                            a = a / val;
                        }
                        BPF_OR => a |= val,
                        BPF_AND => a &= val,
                        BPF_XOR => a ^= val,
                        BPF_LSH => a = a.wrapping_shl(val % 32),
                        BPF_RSH => a = a.wrapping_shr(val % 32),
                        BPF_NEG => a = a.wrapping_neg(),
                        _ => return SeccompAction::KillProcess,
                    }
                }
                BPF_JMP => {
                    let op = insn.code & 0xf0;
                    let cond = match op {
                        BPF_JA => true,
                        BPF_JEQ => a == insn.k,
                        BPF_JGT => a > insn.k,
                        BPF_JGE => a >= insn.k,
                        BPF_JSET => (a & insn.k) != 0,
                        _ => return SeccompAction::KillProcess,
                    };
                    if cond {
                        pc = pc.wrapping_add(insn.jt as usize);
                    } else {
                        pc = pc.wrapping_add(insn.jf as usize);
                    }
                    if pc >= self.instructions.len() {
                        return SeccompAction::KillProcess; // fell off → fail closed
                    }
                }
                BPF_RET => {
                    return SeccompAction::from_ret(insn.k);
                }
                BPF_MISC => {
                    match insn.code & 0xf0 {
                        BPF_TAX => x = a,
                        BPF_TXA => a = x,
                        _ => return SeccompAction::KillProcess,
                    }
                }
                _ => return SeccompAction::KillProcess,
            }
        }

        SeccompAction::KillProcess // fell off end → fail closed
    }
}

/// Validate a single cBPF instruction.
fn validate_insn(insn: &SockFilter, idx: usize, total: usize) -> Result<(), u64> {
    let class = insn.code & BPF_CLASS_MASK;

    match class {
        BPF_LD | BPF_LDX => {
            let mode = insn.code & 0xe0;
            let size = insn.code & 0x18;
            // Seccomp cBPF loads come from IMM, the seccomp_data buffer
            // (ABS), or scratch memory (MEM). LEN/MSH (packet-protocol
            // modes) are meaningless here and rejected by Linux too.
            if !matches!(mode, BPF_IMM | BPF_ABS | BPF_MEM) {
                return Err(super::EINVAL);
            }
            let nbytes: u32 = match size {
                BPF_W => 4,
                BPF_H => 2,
                BPF_B => 1,
                _ => return Err(super::EINVAL),
            };
            if mode == BPF_ABS && insn.k.saturating_add(nbytes) > 64 {
                // Load would read past struct seccomp_data (64 bytes).
                return Err(super::EINVAL);
            }
        }
        BPF_ST | BPF_STX => {
            if insn.k >= 16 {
                return Err(super::EINVAL);
            }
        }
        BPF_ALU => {
            let op = insn.code & 0xf0;
            if !matches!(
                op,
                BPF_ADD | BPF_SUB | BPF_MUL | BPF_DIV | BPF_OR | BPF_AND | BPF_XOR | BPF_LSH | BPF_RSH | BPF_NEG
            ) {
                return Err(super::EINVAL);
            }
        }
        BPF_JMP => {
            let op = insn.code & 0xf0;
            if !matches!(op, BPF_JA | BPF_JEQ | BPF_JGT | BPF_JGE | BPF_JSET) {
                return Err(super::EINVAL);
            }
            // Compute the jump target and verify it's in bounds.
            let target: usize = match op {
                BPF_JA => idx.wrapping_add(1).wrapping_add(insn.k as usize),
                _ => {
                    let taken = idx.wrapping_add(1).wrapping_add(insn.jt as usize);
                    let not_taken = idx.wrapping_add(1).wrapping_add(insn.jf as usize);
                    // Both targets must be valid.
                    if taken >= total || not_taken >= total {
                        return Err(super::EINVAL);
                    }
                    taken // just check bounds; either is fine
                }
            };
            if op == BPF_JA && target >= total {
                return Err(super::EINVAL);
            }
        }
        BPF_RET => {
            let src = insn.code & 0x08;
            if !matches!(src, BPF_K | BPF_X) {
                return Err(super::EINVAL);
            }
        }
        BPF_MISC => {
            if !matches!(insn.code & 0xf0, BPF_TAX | BPF_TXA) {
                return Err(super::EINVAL);
            }
        }
        _ => return Err(super::EINVAL),
    }
    Ok(())
}

// sock_filter k field accessor (kept for documentation; k field is used directly)
#[allow(dead_code)]
trait JumpTarget {
    fn kt(&self) -> u32;
}

#[allow(dead_code)]
impl JumpTarget for SockFilter {
    fn kt(&self) -> u32 {
        self.k
    }
}

/// Load `nbytes` (1/2/4) little-endian bytes from the `seccomp_data`
/// buffer at absolute `offset`. Returns None outside the 64-byte
/// struct — install-time validation rejects such loads; the eval-time
/// None is fail-closed defence in depth.
fn load_abs(data: &[u8; 64], offset: u32, nbytes: usize) -> Option<u32> {
    let off = offset as usize;
    if off + nbytes > data.len() {
        return None;
    }
    let mut v: u32 = 0;
    for i in 0..nbytes {
        v |= (data[off + i] as u32) << (8 * i);
    }
    Some(v)
}

#[cfg(test)]
impl SeccompFilter {
    fn evaluate_nr(&self, nr: u32) -> SeccompAction {
        self.evaluate(nr, &[0; 6], 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_filter(instructions: &[SockFilter]) -> SockFprog {
        SockFprog {
            len: instructions.len() as u16,
            filter: instructions.as_ptr(),
        }
    }

    #[test]
    fn allow_filter_passes_all_syscalls() {
        // BPF_RET | BPF_K with SECCOMP_RET_ALLOW
        let insns = [SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        }];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog).expect("install should succeed");
        assert_eq!(f.evaluate_nr(0), SeccompAction::Allow);
        assert_eq!(f.evaluate_nr(42), SeccompAction::Allow);
        assert_eq!(f.evaluate_nr(u32::MAX), SeccompAction::Allow);
    }

    #[test]
    fn errno_filter_returns_errno() {
        // Return -EPERM for all syscalls
        let insns = [SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ERRNO | 1, // EPERM = 1
        }];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog).expect("install should succeed");
        assert_eq!(
            f.evaluate_nr(0),
            SeccompAction::Errno(1),
            "should return Errno(EPERM)"
        );
    }

    #[test]
    fn trap_filter() {
        let insns = [SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_TRAP,
        }];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog).expect("install should succeed");
        assert_eq!(f.evaluate_nr(0), SeccompAction::Trap);
    }

    #[test]
    fn kill_process_filter() {
        let insns = [SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_KILL_PROCESS,
        }];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog).expect("install should succeed");
        assert_eq!(f.evaluate_nr(0), SeccompAction::KillProcess);
    }

    #[test]
    fn unknown_action_fail_closed() {
        // Unknown action bits → fail closed to KillProcess
        let insns = [SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: 0xdead_beef, // not a valid seccomp action
        }];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog).expect("install should succeed");
        assert_eq!(f.evaluate_nr(0), SeccompAction::KillProcess);
    }

    #[test]
    fn empty_filter_rejected() {
        let prog = SockFprog {
            len: 0,
            filter: core::ptr::null(),
        };
        assert_eq!(
            SeccompFilter::install(&prog),
            Err(super::super::EINVAL),
            "empty filter should be rejected"
        );
    }

    #[test]
    fn non_return_last_instruction_rejected() {
        // Last instruction is not a RET → should be rejected
        let insns = [
            SockFilter {
                code: BPF_LD | BPF_W | BPF_IMM,
                jt: 0,
                jf: 0,
                k: 42,
            },
            SockFilter {
                code: BPF_ALU | BPF_ADD | BPF_K,
                jt: 0,
                jf: 0,
                k: 1,
            },
        ];
        let prog = make_filter(&insns);
        assert_eq!(
            SeccompFilter::install(&prog),
            Err(super::super::EINVAL),
            "non-RET last instruction should be rejected"
        );
    }

    #[test]
    fn conditional_jump_filter() {
        // If nr == 0, return ALLOW; otherwise return ERRNO(ENOSYS)
        // BPF_LD W ABS off=0 (nr) → A = nr
        // BPF_JMP JEQ k=0 jt=1 jf=0 → if A == 0, pc += 2 (to RET ALLOW)
        // BPF_RET K SECCOMP_RET_ERRNO | ENOSYS
        // BPF_RET K SECCOMP_RET_ALLOW
        let insns = [
            SockFilter {
                code: BPF_LD | BPF_W | BPF_ABS,
                jt: 0,
                jf: 0,
                k: OFFSET_NR,
            },
            SockFilter {
                code: BPF_JMP | BPF_JEQ,
                jt: 1,
                jf: 0,
                k: 0,
            },
            SockFilter {
                code: BPF_RET | BPF_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ERRNO | 38, // ENOSYS = 38
            },
            SockFilter {
                code: BPF_RET | BPF_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ALLOW,
            },
        ];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog).expect("install should succeed");
        assert_eq!(f.evaluate_nr(0), SeccompAction::Allow);
        assert_eq!(
            f.evaluate_nr(1),
            SeccompAction::Errno(38),
            "non-zero should return ENOSYS"
        );
    }

    #[test]
    fn fell_off_end_fail_closed() {
        // Filter with no RET at all → install should reject (last not RET)
        let insns = [SockFilter {
            code: BPF_LD | BPF_W | BPF_IMM,
            jt: 0,
            jf: 0,
            k: 0,
        }];
        let prog = make_filter(&insns);
        assert_eq!(
            SeccompFilter::install(&prog),
            Err(super::super::EINVAL),
            "filter without RET should be rejected"
        );
    }

    #[test]
    fn arg_keyed_filter_uses_real_args() {
        // LD ABS args[0] low32; == 42 → ALLOW, else ERRNO(EPERM=1).
        // This is the case the placeholder load_abs got wrong (arg0
        // returned nr): the same nr must flip with the argument.
        let insns = [
            SockFilter { code: BPF_LD | BPF_W | BPF_ABS, jt: 0, jf: 0, k: OFFSET_ARGS },
            SockFilter { code: BPF_JMP | BPF_JEQ, jt: 1, jf: 0, k: 42 },
            SockFilter { code: BPF_RET | BPF_K, jt: 0, jf: 0, k: SECCOMP_RET_ERRNO | 1 },
            SockFilter { code: BPF_RET | BPF_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW },
        ];
        let prog = make_filter(&insns);
        let f = SeccompFilter::install(&prog).expect("install should succeed");
        let hit = [42u64, 0, 0, 0, 0, 0];
        let miss = [41u64, 0, 0, 0, 0, 0];
        assert_eq!(f.evaluate(2, &hit, 0), SeccompAction::Allow);
        assert_eq!(f.evaluate(2, &miss, 0), SeccompAction::Errno(1));
        // High half of arg0 via ABS offset+4 must not match low word 42.
        let high = [0x2a_u64 << 32, 0, 0, 0, 0, 0];
        assert_eq!(f.evaluate(2, &high, 0), SeccompAction::Errno(1));
    }

    #[test]
    fn abs_load_past_seccomp_data_rejected() {
        // LD ABS at offset 62 with W size reads 62..66 > 64 → EINVAL.
        let insns = [
            SockFilter { code: BPF_LD | BPF_W | BPF_ABS, jt: 0, jf: 0, k: 62 },
            SockFilter { code: BPF_RET | BPF_K, jt: 0, jf: 0, k: SECCOMP_RET_ALLOW },
        ];
        let prog = make_filter(&insns);
        assert_eq!(
            SeccompFilter::install(&prog),
            Err(super::super::EINVAL),
            "ABS load past seccomp_data must be rejected"
        );
    }
}

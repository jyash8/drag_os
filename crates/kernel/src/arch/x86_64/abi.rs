//! Signal ABI types.
//!
//! The types moved to `kernel-arch` (crate split, final increment) and are
//! re-exported here so every `crate::arch::x86_64::abi::...` path is
//! unchanged. The tests stay in the kernel: they are collected by this
//! crate's custom test harness (`#[test_case]`), which does not run for
//! dependency crates.

pub use kernel_arch::abi::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test_case]
    fn signal_numbers_distinct() {
        let sigs = [SIGINT, SIGILL, SIGFPE, SIGKILL, SIGUSR1, SIGSEGV, SIGUSR2,
                    SIGPIPE, SIGALRM, SIGTERM, SIGCHLD, SIGCONT, SIGSTOP, SIGTSTP,
                    SIGTTIN, SIGTTOU, SIGURG, SIGWINCH, SIGIO];
        let mut seen = alloc::vec::Vec::new();
        for s in sigs {
            assert!(!seen.contains(&s), "duplicate signal {s}");
            seen.push(s);
        }
    }

    #[test_case]
    fn sigaction_layout_repr_c() {
        use core::mem::{align_of, size_of};
        assert_eq!(size_of::<SigAction>(), 32);
        assert_eq!(align_of::<SigAction>(), 8);
    }

    #[test_case]
    fn sigcontext_layout() {
        use core::mem::{align_of, size_of};
        assert_eq!(size_of::<SigContext>(), 256, "kept at 256 bytes");
        assert_eq!(align_of::<SigContext>(), 8);
    }

    #[test_case]
    fn sigcontext_offsets() {
        use core::mem::offset_of;
        // 16 GPRs (r8..r11, r12..r15, rdi/rsi/rbp/rbx, rdx/rax/rcx/rsp) = 128 bytes,
        // then rip (128), eflags (136), 4x u16 segs (144..152), err(152), trapno(160),
        // oldmask(168), cr2(176).
        assert_eq!(offset_of!(SigContext, rip), 128);
        assert_eq!(offset_of!(SigContext, eflags), 136);
        assert_eq!(offset_of!(SigContext, cr2), 176);
        assert_eq!(offset_of!(SigContext, fpstate), 184);
    }

    #[test_case]
    fn ucontext_layout() {
        use core::mem::size_of;
        assert_eq!(size_of::<StackT>(), 24);
        // flags(8) + link(8) + stack(24) + mcontext(256) + sigmask(8)
        assert_eq!(size_of::<UContext>(), 304);
        assert_eq!(size_of::<RtSigFrame>(), 8 + 304 + 128, "pretcode + uc + info");
    }

    #[test_case]
    fn handler_dispositions() {
        assert_eq!(SIG_DFL, 0);
        assert_eq!(SIG_IGN, 1);
        assert!(SA_SIGINFO != 0 && SA_RESTORER != 0);
        // Default action for SIGKILL/SIGSTOP must be fatal/unstoppable.
        assert!(SIGKILL > 0 && SIGSTOP > SIGKILL);
    }
}

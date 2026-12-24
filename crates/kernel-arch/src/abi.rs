pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;
pub const SA_NOCLDSTOP: u64 = 0x0000_0001;
pub const SA_NOCLDWAIT: u64 = 0x0000_0002;
pub const SA_SIGINFO: u64 = 0x0000_0004;
pub const SA_RESTORER: u64 = 0x0400_0000;
pub const SA_RESTART: u64 = 0x1000_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;

pub const SIGINT: i32 = 2;
pub const SIGILL: i32 = 4;
pub const SIGTRAP: i32 = 5;
pub const SIGFPE: i32 = 8;
pub const SIGKILL: i32 = 9;
pub const SIGUSR1: i32 = 10;
pub const SIGSEGV: i32 = 11;
pub const SIGUSR2: i32 = 12;
pub const SIGPIPE: i32 = 13;
pub const SIGALRM: i32 = 14;
pub const SIGTERM: i32 = 15;
pub const SIGCHLD: i32 = 17;
pub const SIGCONT: i32 = 18;
pub const SIGSTOP: i32 = 19;
pub const SIGTSTP: i32 = 20;
// Job control: background-group read/write of the controlling terminal.
// Kernel-generated, but a process may also block/ignore/handle them, so they
// occupy real numbers in the disposition table like any other signal.
pub const SIGTTIN: i32 = 21;
pub const SIGTTOU: i32 = 22;
pub const SIGURG: i32 = 23;
pub const SIGWINCH: i32 = 28;
pub const SIGIO: i32 = 29;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SigAction {
    pub sa_handler: u64,
    pub sa_flags: u64,
    pub sa_restorer: u64,
    pub sa_mask: u64,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct StackT {
    pub ss_sp: u64,
    pub ss_flags: i32,
    pub ss_size: u64,
}

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct SigContext {
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64, // 0..31
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64, // 32..63
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64, // 64..95
    pub rdx: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rsp: u64, // 96..127
    pub rip: u64,
    pub eflags: u64, // 128..143
    pub cs: u16,
    pub gs: u16,
    pub fs: u16,
    pub ss: u16, // 144..151
    pub err: u64,
    pub trapno: u64,
    pub oldmask: u64,
    pub cr2: u64,           // 152..183
    pub fpstate: u64,       // 184
    pub reserved: [u64; 8], // 192..255  (keeps SigContext at 256 bytes)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UContext {
    pub uc_flags: u64,           // 0
    pub uc_link: u64,            // 8
    pub uc_stack: StackT,        // 16
    pub uc_mcontext: SigContext, // 40
    pub uc_sigmask: u64,         // 296..304
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RtSigFrame {
    pub pretcode: u64,   // 0  — the restorer address; handler's `ret` lands here
    pub uc: UContext,    // 8
    pub info: [u8; 128], // 312
}

impl Default for RtSigFrame {
    fn default() -> Self {
        Self {
            pretcode: 0,
            uc: Default::default(),
            info: [0; 128],
        }
    }
}


pub const RT_SIGFRAME_SIZE: u64 = core::mem::size_of::<RtSigFrame>() as u64; // 440

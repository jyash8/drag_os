//! Cycle counters for named code spans, for finding where time goes.
//! Compiled in only with `--features prof` (otherwise every call is empty),
//! exposed live at `/proc/prof` (write anything to reset counters).
//! Adapted from Ferrite's prof.rs; TSC frequency is calibrated lazily
//! against the monotonic clock on first table print (display-only
//! accuracy).
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub const ON: bool = cfg!(feature = "prof");

#[derive(Clone, Copy)]
#[repr(usize)]
pub enum P {
    Send, Recv, Blocked, Poll, IfacePoll, PollWake, Softirq, SchedPre, SchedPost, Wake,
    UdpRecvCopy, TcpRecvCopy, TcpSendCopy, RecvFlush, SendFlush, Mask, Preempt, Respin, LoopTx, LoopRx, PollDelay, NicTx, NicRx,
    // Storage, VFS, NVMe, and VM spans
    Ext4ReadAt, Ext4ReadMiss, Ext4WriteAt, Ext4Lookup, Ext4Create, Ext4Rename, Ext4Unlink,
    Ext4GetPage, Ext4Writeback, Ext4AllocBlk,
    Jbd2Commit, Jbd2Flush,
    NvmeRead, NvmeWrite, NvmeFlush,
    PageFault, TlbShootdown,
    VfsResolve, Fork, Execve, MmDrop, Mmap, Munmap,
    SeccompFast, SeccompSlow, FaultAround,
    FaultFileRead, FaultAnon, FaultCow,
    // Park-reason histogram (block_current_thread spans by variant;
    // the park call includes the int 0x81 yield, so span time is
    // blocked time). Answers "where do FF threads spend their life".
    ParkKeyboard, ParkChild, ParkPipe, ParkFutex, ParkEpoll, ParkPipeDeadline,
    ParkSocket, ParkInput, ParkJobControl, ParkSleep, ParkSyncobj, ParkVirtgpuFence,
    ParkIoWait, ParkVforkWait,
    // Unix stream I/O + futex syscalls (FF IPC hot paths)
    UnixRecv, UnixSend, FutexWait, FutexWake,
}
const COUNT: usize = 52 + 14 + 4;
const NAMES: [&str; COUNT] = [
    "inet send", "inet recv", "  blocked in recv/send", "poll", "  iface.poll", "  wake sockets", "softirq poll",
    "schedule before switch", "schedule after switch", "sched::wake", "udp recv copy", "tcp recv copy", "tcp send copy",
    "flush after recv", "flush after send", "socket poll mask", "preempt on return to user", "woken, condition still false", "loop frame build (tx)", "loop frame process (rx)", "poll_delay", "nic frames sent (bytes in ns column)", "nic frames received (bytes)",
    "ext4 read_at", "ext4 read_block miss", "ext4 write_at", "ext4 lookup", "ext4 create", "ext4 rename", "ext4 unlink",
    "ext4 get_page", "ext4 writeback_pages", "ext4 alloc_blocks",
    "jbd2 commit_tx", "jbd2 dev.flush",
    "nvme read_blocks", "nvme write_blocks", "nvme flush",
    "mm page_fault", "mm tlb_shootdown",
    "vfs resolve", "proc clone/fork", "proc execve", "mm drop", "mm mmap", "mm munmap",
    "seccomp bitmap hit", "seccomp bpf slow", "mm fault_around (pages)",
    "fault file_read", "fault anon", "fault cow",
    "park keyboard", "park childwait", "park pipe", "park futex", "park epoll",
    "park pipe-deadline", "park socket", "park input", "park jobcontrol",
    "park sleep", "park syncobj", "park virtgpu-fence", "park iowait", "park vfork",
    "unix recv", "unix send", "futex wait", "futex wake",
];
static CYC: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];
static CNT: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];
/// TSC when the outgoing task entered switch_stack.
pub static SWITCH_AT: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
pub fn tsc() -> u64 {
    if ON { unsafe { core::arch::x86_64::_rdtsc() } } else { 0 }
}

/// Lazily calibrated TSC frequency in kHz against the PIT channel-2
/// gate (10 ms), NOT the monotonic clock: calibration runs from
/// `lapic_timer_start` — including on APs before any LAPIC timer is
/// running (monotonic frozen) and from the timer handler's rearm path
/// (monotonic advancing only via the very handler that would be
/// spinning). PIT polling is context-free. Falls back to 1 MHz
/// uncached if the PIT misbehaves (caller retries next time).
pub(crate) fn tsc_khz() -> u64 {
    static KHZ: AtomicU64 = AtomicU64::new(0);
    let k = KHZ.load(Relaxed);
    if k != 0 { return k; }
    use crate::arch::x86_64::io::{inb, outb};
    // PIT ch2, mode 0, 11932 counts ≈ 10.000 ms at 1.193182 MHz.
    // SAFETY: standard PIT ch2 programming sequence (command 0xB0 =
    // counter 2, lo/hi byte, mode 0); port 0x61 gate bit set as Intel
    // documents. Runs once at boot before the PC-speaker driver owns
    // ch2, and the gate bit is left as found by the readback poll.
    // SAFETY: port reads/writes as above.
    let gate_saved = unsafe { inb(0x61) };
    unsafe {
        outb(0x43, 0xB0);
        outb(0x42, (11932u16 & 0xFF) as u8);
        outb(0x42, ((11932u16 >> 8) & 0xFF) as u8);
        outb(0x61, gate_saved | 0x01);
    }
    // SAFETY: _rdtsc is a bare register read; inb is a port read.
    let t0 = unsafe { core::arch::x86_64::_rdtsc() };
    let mut spins = 0u64;
    loop {
        let done = unsafe { inb(0x61) } & 0x20 != 0;
        if done {
            // SAFETY: restore port 0x61 gate byte saved above.
            unsafe { outb(0x61, gate_saved) };
            let khz = ((unsafe { core::arch::x86_64::_rdtsc() } - t0) / 10).max(1);
            KHZ.store(khz, Relaxed);
            return khz;
        }
        spins += 1;
        if spins > 300_000_000 {
            return 1_000_000; // PIT wedged on this machine; retry later
        }
        core::hint::spin_loop();
    }
}

#[inline(always)]
pub fn add(p: P, cyc: u64) {
    if ON {
        CYC[p as usize].fetch_add(cyc, Relaxed);
        CNT[p as usize].fetch_add(1, Relaxed);
    }
}

pub struct Span(P, u64);
#[inline(always)]
pub fn span(p: P) -> Span { Span(p, tsc()) }
impl Drop for Span {
    #[inline(always)]
    fn drop(&mut self) { if ON { add(self.0, tsc() - self.1) } }
}

pub fn reset() {
    if !ON { return }
    for i in 0..COUNT {
        CYC[i].store(0, Relaxed);
        CNT[i].store(0, Relaxed);
    }
}

pub fn format_table() -> String {
    if !ON {
        return String::from("prof: disabled (rebuild with --features prof)\n");
    }
    let khz = tsc_khz().max(1);
    let mut out = String::from("span                           calls     total_us    ns/call\n");
    for i in 0..COUNT {
        let (c, n) = (CYC[i].load(Relaxed), CNT[i].load(Relaxed));
        if n == 0 { continue }
        let us = (c as u128 * 1000 / khz as u128) as u64;
        let ns_per = (c as u128 * 1_000_000 / khz as u128 / n as u128) as u64;
        out.push_str(&format!("{:28} {:>7} {:>12} {:>10}\n", NAMES[i], n, us, ns_per));
    }
    out
}

pub fn dump() {
    if !ON { return }
    let khz = tsc_khz().max(1);
    crate::println!("prof: span, calls, total ms, ns per call");
    for i in 0..NAMES.len() {
        let (c, n) = (CYC[i].load(Relaxed), CNT[i].load(Relaxed));
        if n == 0 { continue }
        crate::println!("prof: {:28} {:>10} {:>9} {:>8}", NAMES[i], n, c / khz, c * 1_000_000 / khz / n);
    }
}

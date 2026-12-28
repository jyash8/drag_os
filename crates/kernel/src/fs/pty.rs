//! Pseudo-terminal (PTY) pair subsystem for DragOS.
//!
//! Provides master/slave PTY pairs for terminal multiplexers, SSH daemons
//! (Dropbear, OpenSSH), and interactive shell sessions.
//!
//! Master: allocated by opening `/dev/ptmx`.
//! Slave: opened at `/dev/pts/<id>` once unlocked via `TIOCSPTLCK`.

#![allow(unused)]

use alloc::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    vec::Vec,
};
use crate::sync::spinlock::SpinLock;
use crate::tasks::{block_current_thread, wake_pipe_waiters, PendingBlock};

pub const PTY_BUF_CAPACITY: usize = 16384; // 16 KiB buffer per direction

// c_iflag bits (values match `tty/mod.rs` and the asm-generic termios ABI).
pub const ICRNL: u32 = 0o400; // Map CR to NL on input
pub const ISTRIP: u32 = 0o40; // Strip the 8th bit off input characters
pub const INLCR: u32 = 0o100; // Map NL to CR on input
pub const IGNCR: u32 = 0o200; // Ignore CR
pub const IXON: u32 = 0o2000; // Enable start/stop output control
pub const IXOFF: u32 = 0o10000; // Send VSTOP when input fills (remote pause)
// c_oflag bits.
pub const OPOST: u32 = 0o1; // Perform output processing
pub const ONLCR: u32 = 0o4; // Map NL to CR-NL on output
// c_lflag bits.
pub const ECHO: u32 = 0o10;   // Echo input characters
pub const ECHOE: u32 = 0o20;  // Echo erase as backspace-space-backspace
pub const ECHOK: u32 = 0o40;  // Echo kill
pub const ECHOCTL: u32 = 0o1000; // Echo control characters as ^X
pub const ECHOKE: u32 = 0o4000;  // Kill echoes each line char as ECHOE says

/// Linux x86_64 struct termios layout (36 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Termios {
    pub c_iflag: u32,
    pub c_oflag: u32,
    pub c_cflag: u32,
    pub c_lflag: u32,
    pub c_line: u8,
    pub c_cc: [u8; 19],
}

impl Default for Termios {
    fn default() -> Self {
        let mut cc = [0u8; 19];
        // Standard ASCII control characters
        cc[0] = 3;   // VINTR = ^C
        cc[1] = 28;  // VQUIT = ^\
        cc[2] = 127; // VERASE = DEL / Backspace
        cc[3] = 21;  // VKILL = ^U
        cc[4] = 4;   // VEOF = ^D
        cc[5] = 0;   // VTIME
        cc[6] = 1;   // VMIN = 1
        cc[7] = 0;   // VSWTC
        cc[8] = 17;  // VSTART = ^Q
        cc[9] = 19;  // VSTOP = ^S
        cc[10] = 26; // VSUSP = ^Z
        cc[11] = 0;  // VEOL
        cc[12] = 18; // VREPRINT = ^R
        cc[13] = 15; // VDISCARD = ^O
        cc[14] = 23; // VWERASE = ^W
        cc[15] = 22; // VLNEXT = ^V
        cc[16] = 0;  // VEOL2

        Self {
            c_iflag: 0o422 | IXON, // ICRNL | IXON
            c_oflag: 0o5,         // OPOST | ONLCR
            c_cflag: 0o2261,      // B38400 | CS8 | CREAD | HUPCL
            c_lflag: 0o105073,    // ISIG | ICANON | ECHO | ECHOE | ECHOK | IEXTEN
            c_line: 0,
            c_cc: cc,
        }
    }
}

/// Linux x86_64 struct winsize (8 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct WinSize {
    pub ws_row: u16,
    pub ws_col: u16,
    pub ws_xpixel: u16,
    pub ws_ypixel: u16,
}

impl Default for WinSize {
    fn default() -> Self {
        Self {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

pub struct PtyPair {
    pub id: u32,
    /// Owner/mode of the slave node (grantpt/sshd chown/chmod these;
    /// stat reports them so ttyname's dev/ino+perm checks pass).
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub locked: bool,
    pub packet_mode: bool,
    /// Pending master packet-mode control bits (TIOCPKT_FLUSH_READ=1,
    /// FLUSH_WRITE=2, STOP=4, START=8), OR'd into the next packet byte.
    pub packet_pending: u8,
    pub pgrp: i32,
    /// True once a foreground group was claimed explicitly (tcsetpgrp or
    /// TIOCSCTTY on this pair). Hangup SIGHUP is sent only then: `pgrp`
    /// otherwise holds the opener's pid as a job-control convenience
    /// default, and signalling it on last-master-close would make every
    /// program that merely opens/closes a pty kill itself.
    pub fg_explicit: bool,
    pub winsize: WinSize,
    pub termios: Termios,

    /// Master writes into `m2s`, slave reads from `m2s`.
    pub m2s: VecDeque<u8>,
    /// Canonical line edit buffer (ICANON mode).
    pub canon_buf: VecDeque<u8>,
    /// Slave writes into `s2m`, master reads from `s2m`.
    pub s2m: VecDeque<u8>,

    /// True after VEOF (^D) pressed on an empty canonical line. The next
    /// slave read returns 0 (EOF) instead of blocking. Cleared when the
    /// EOF is actually returned to the slave.
    pub eof_pending: bool,

    /// True after VSTOP (IXON) paused slave output; cleared by VSTART.
    pub flow_stopped: bool,

    pub master_open: bool,
    pub slave_open: bool,
    /// True once any slave open description has existed. Distinguishes
    /// "slave not opened yet" (master read blocks / EAGAIN) from "slave
    /// opened then closed" (master read fails EIO) — Linux treats only
    /// the latter as hangup.
    pub slave_opened_once: bool,
    /// Signal characters seen by master_write, to be delivered by the
    /// caller AFTER dropping the pair lock (sys_kill takes
    /// PROCESS_TABLE -> SCHEDULER; signalling under the pair lock risks
    /// inverting against exit teardown taking the pair lock).
    pub pending_sigs: Vec<i32>,
    /// Open-description counts per side. dup()/fork() share one OpenFile
    /// (one description) so only open()/last-close move these. The bools
    /// above are derived from the counters.
    pub master_count: u32,
    pub slave_count: u32,
}

impl PtyPair {
    pub fn new(id: u32) -> Self {
        // Linux fresh pty winsize is 0x0 (not 24x80); termios defaults
        // are the pty driver's (iflag ICRNL|IXON), not the VT defaults.
        let mut termios = Termios::default();
        termios.c_iflag = ICRNL | IXON;
        Self {
            id,
            uid: 0,
            gid: 0,
            mode: 0o620,
            locked: true, // PTY slaves start locked per Unix98 spec
            packet_mode: false,
            packet_pending: 0,
            pgrp: 0,
            fg_explicit: false,
            winsize: WinSize {
                ws_row: 0,
                ws_col: 0,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
            termios,
            m2s: VecDeque::with_capacity(1024),
            canon_buf: VecDeque::with_capacity(256),
            s2m: VecDeque::with_capacity(1024),
            eof_pending: false,
            flow_stopped: false,
            master_open: true,
            slave_open: false,
            slave_opened_once: false,
            pending_sigs: Vec::new(),
            master_count: 0,
            slave_count: 0,
        }
    }

    /// Store winsize; returns the foreground pgrp to signal. The caller must
    /// send SIGWINCH itself AFTER dropping all locks: sys_kill takes
    /// PROCESS_TABLE → SCHEDULER, and its exit_group path re-takes the
    /// OpenFile/pty locks (non-reentrant) — signaling under them deadlocks.
    pub fn set_winsize(&mut self, ws: WinSize) -> i32 {
        // Linux tty_set_winsize signals only on an actual change; sending
        // SIGWINCH for an unchanged size makes a handler that re-issues
        // TIOCSWINSZ (bash's winsize_change) recurse without bound.
        if self.winsize.ws_row == ws.ws_row
            && self.winsize.ws_col == ws.ws_col
            && self.winsize.ws_xpixel == ws.ws_xpixel
            && self.winsize.ws_ypixel == ws.ws_ypixel
        {
            return 0;
        }
        self.winsize = ws;
        self.pgrp
    }

    pub fn master_read(&mut self, buf: &mut [u8], nonblock: bool) -> Result<usize, u64> {
        loop {
            if self.packet_mode && (!self.s2m.is_empty() || self.packet_pending != 0) {
                // Packet mode: byte 0 is the packet byte (pending event
                // bits, TIOCPKT_DATA=0 for plain data), followed by data.
                if buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.packet_pending;
                self.packet_pending = 0;
                let n = core::cmp::min(buf.len() - 1, self.s2m.len());
                for b in buf[1..1 + n].iter_mut() {
                    *b = self.s2m.pop_front().unwrap();
                }
                wake_pipe_waiters();
                return Ok(n + 1);
            }
            if !self.s2m.is_empty() {
                let n = core::cmp::min(buf.len(), self.s2m.len());
                for b in buf[..n].iter_mut() {
                    *b = self.s2m.pop_front().unwrap();
                }
                wake_pipe_waiters();
                return Ok(n);
            }
            if !self.slave_open && self.slave_opened_once {
                // Slave was opened then closed: Linux master read fails
                // EIO once the buffered output is drained (never-opened
                // is EAGAIN/block, handled by the caller loop).
                return Err(crate::errno::sys::EIO);
            }
            if nonblock {
                return Err(crate::errno::sys::EAGAIN);
            }
            return Err(crate::errno::sys::EAGAIN);
        }
    }

    pub fn master_write(&mut self, buf: &[u8], nonblock: bool) -> Result<usize, u64> {
        loop {
            let space = PTY_BUF_CAPACITY.saturating_sub(self.m2s.len());
            // IXOFF: with the input queue full, push VSTOP so the remote
            // master's output is paused for its next read.
            let do_xoff = self.termios.c_iflag & IXOFF != 0;
            if space > 0 {
                const ISIG: u32 = 0o1;
                const ICANON: u32 = 0o2;
                const ECHO: u32 = 0o10;
                const ECHOE: u32 = 0o20;
                const ECHOK: u32 = 0o40;
                const ONLCR: u32 = 0o4;
                const OPOST: u32 = 0o1;

                let is_canon = self.termios.c_lflag & ICANON != 0;
                let is_isig = self.termios.c_lflag & ISIG != 0;
                let do_echo = self.termios.c_lflag & ECHO != 0;
                let do_echoe = self.termios.c_lflag & ECHOE != 0;
                let do_echok = self.termios.c_lflag & ECHOK != 0;
                let do_echoc = self.termios.c_lflag & ECHOCTL != 0;
                let out_nl = self.termios.c_oflag & (OPOST | ONLCR) == (OPOST | ONLCR);

                let v_intr = self.termios.c_cc[0];
                let v_quit = self.termios.c_cc[1];
                let v_erase = self.termios.c_cc[2];
                let v_kill = self.termios.c_cc[3];
                let v_eof = self.termios.c_cc[4];
                let v_susp = self.termios.c_cc[10];
                let v_werase = self.termios.c_cc[14];
                let v_start = self.termios.c_cc[8];
                let v_stop = self.termios.c_cc[9];

                let do_strip = self.termios.c_iflag & ISTRIP != 0;
                let do_inlcr = self.termios.c_iflag & INLCR != 0;
                let do_igncr = self.termios.c_iflag & IGNCR != 0;
                let is_xon = self.termios.c_iflag & IXON != 0;
                let is_xoff = self.termios.c_iflag & IXOFF != 0;

                let to_write = core::cmp::min(buf.len(), space);
                let mut committed = false;

                for &b in &buf[..to_write] {
                    // 1. IXON: VSTOP pauses, VSTART restarts, both consumed.
                    //    Checked before ISIG, as on Linux, so that a terminal
                    //    with IXON cannot be frozen or signalled by ^S/^Q.
                    if is_xon && b != 0 {
                        if b == v_stop {
                            if !self.flow_stopped && self.packet_mode {
                                self.packet_pending |= 4; // TIOCPKT_STOP
                            }
                            self.flow_stopped = true;
                            continue;
                        }
                        if b == v_start {
                            if self.flow_stopped && self.packet_mode {
                                self.packet_pending |= 8; // TIOCPKT_START
                            }
                            self.flow_stopped = false;
                            continue;
                        }
                    }

                    // 2. Check signal characters (ISIG). Delivery is
                    // deferred to the wrapper (after the pair lock drops):
                    // sys_kill takes PROCESS_TABLE/SCHEDULER, and a target
                    // exiting concurrently re-takes this pair lock on
                    // close — signalling under it inverts the order.
                    if is_isig {
                        if b == v_intr && v_intr != 0 {
                            self.pending_sigs.push(2); // SIGINT
                            continue;
                        }
                        if b == v_quit && v_quit != 0 {
                            self.pending_sigs.push(3); // SIGQUIT
                            continue;
                        }
                        if b == v_susp && v_susp != 0 {
                            self.pending_sigs.push(20); // SIGTSTP
                            continue;
                        }
                    }

                    // 3. Input flag fixups before anything looks at the byte:
                    //    ISTRIP drops the 8th bit; INLCR maps NL to CR;
                    //    IGNCR drops CR (checked before the ICRNL map below).
                    let mut c = if do_strip { b & 0x7f } else { b };
                    if do_igncr && c == b'\r' {
                        continue;
                    }
                    if do_inlcr && c == b'\n' {
                        c = b'\r';
                    }
                    if self.termios.c_iflag & ICRNL != 0 && c == b'\r' {
                        c = b'\n';
                    }

                    // 4. Line discipline: ICANON vs Raw
                    if is_canon {
                        if c == v_werase && v_werase != 0 {
                            // Erase the last whitespace-delimited word
                            // (mirrors `tty::mod`'s VWERASE semantics).
                            while self.canon_buf.back() == Some(&b' ') {
                                self.canon_buf.pop_back();
                            }
                            while let Some(&c) = self.canon_buf.back() {
                                if c == b' ' {
                                    break;
                                }
                                self.canon_buf.pop_back();
                            }
                            if do_echo {
                                if do_echoc {
                                    self.echo_control_char(v_werase);
                                } else if self.s2m.len() + 2 <= PTY_BUF_CAPACITY {
                                    self.s2m.push_back(v_werase);
                                }
                            }
                        } else if c == v_erase && v_erase != 0 {
                            if self.canon_buf.pop_back().is_some() && do_echoe {
                                if self.s2m.len() + 3 <= PTY_BUF_CAPACITY {
                                    self.s2m.push_back(b'\x08');
                                    self.s2m.push_back(b' ');
                                    self.s2m.push_back(b'\x08');
                                }
                            }
                        } else if c == v_kill && v_kill != 0 {
                            let line_len = self.canon_buf.len();
                            self.canon_buf.clear();
                            if do_echok && self.s2m.len() + 2 <= PTY_BUF_CAPACITY {
                                self.s2m.push_back(b'\r');
                                self.s2m.push_back(b'\n');
                            }
                            // ECHOKE: echo the kill as an erasure of the line.
                            if do_echo && self.termios.c_lflag & ECHOKE != 0 {
                                for _ in 0..line_len {
                                    if self.s2m.len() + 3 > PTY_BUF_CAPACITY {
                                        break;
                                    }
                                    self.s2m.push_back(b'\x08');
                                    self.s2m.push_back(b' ');
                                    self.s2m.push_back(b'\x08');
                                }
                            }
                        } else if c == b'\n' {
                            self.canon_buf.push_back(b'\n');
                            while let Some(ch) = self.canon_buf.pop_front() {
                                self.m2s.push_back(ch);
                            }
                            committed = true;
                            if do_echo {
                                if out_nl {
                                    if self.s2m.len() + 2 <= PTY_BUF_CAPACITY {
                                        self.s2m.push_back(b'\r');
                                        self.s2m.push_back(b'\n');
                                    }
                                } else if self.s2m.len() < PTY_BUF_CAPACITY {
                                    self.s2m.push_back(b'\n');
                                }
                            }
                        } else if c == v_eof && v_eof != 0 {
                            if self.canon_buf.is_empty() {
                                self.eof_pending = true;
                            } else {
                                while let Some(ch) = self.canon_buf.pop_front() {
                                    self.m2s.push_back(ch);
                                }
                                committed = true;
                            }
                        } else {
                            if self.canon_buf.len() < PTY_BUF_CAPACITY {
                                self.canon_buf.push_back(c);
                            }
                            if do_echo {
                                if do_echoc && (1..=0x1f).contains(&c) {
                                    self.echo_control_char(c);
                                } else if self.s2m.len() < PTY_BUF_CAPACITY {
                                    self.s2m.push_back(c);
                                }
                            }
                        }
                    } else {
                        // Raw mode
                        self.m2s.push_back(c);
                        committed = true;
                        if do_echo {
                            if c == b'\n' && out_nl {
                                if self.s2m.len() + 2 <= PTY_BUF_CAPACITY {
                                    self.s2m.push_back(b'\r');
                                    self.s2m.push_back(b'\n');
                                }
                            } else if do_echoc
                                && (1..=0x1f).contains(&c)
                                && !matches!(c, b'\t' | b'\n')
                            {
                                self.echo_control_char(c);
                            } else if self.s2m.len() < PTY_BUF_CAPACITY {
                                self.s2m.push_back(c);
                            }
                        }
                    }
                }

                if committed {
                    wake_pipe_waiters();
                }
                return Ok(to_write);
            }
            // IXOFF: with the input queue full, push VSTOP so the remote
            // master's output is paused for its next read.
            if do_xoff && !self.m2s.is_empty() {
                let v_stop = self.termios.c_cc[9];
                if v_stop != 0 && self.m2s.back() != Some(&v_stop) {
                    self.m2s.push_back(v_stop);
                }
            }
            if nonblock {
                return Err(crate::errno::sys::EAGAIN);
            }
            return Err(crate::errno::sys::EAGAIN);
        }
    }

    /// Echo one control character when ECHOCTL is set: Linux echoes `^X`
    /// where X is the character with the `0x40` bit set (per asm-generic
    /// `termbits.h`; TAB/NL/START/STOP are echoed literally).
    fn echo_control_char(&mut self, c: u8) {
        if !matches!(c, b'\t' | b'\n' | b'\x11' | b'\x13') && (1..=0x1f).contains(&c) {
            if self.s2m.len() + 2 > PTY_BUF_CAPACITY {
                return;
            }
            self.s2m.push_back(b'^');
            self.s2m.push_back(c | 0x40);
        } else if self.s2m.len() < PTY_BUF_CAPACITY {
            self.s2m.push_back(c);
        }
    }

    pub fn slave_read(&mut self, buf: &mut [u8], nonblock: bool) -> Result<usize, u64> {
        self.slave_read_inner(buf, nonblock, false)
    }

    /// `force` bypasses the raw-mode VMIN gate (VTIME expiry path in the
    /// blocking wrapper returns whatever is queued).
    pub fn slave_read_inner(&mut self, buf: &mut [u8], nonblock: bool, force: bool) -> Result<usize, u64> {
        const ICANON_R: u32 = 0o2;
        let canon = self.termios.c_lflag & ICANON_R != 0;
        let vmin = self.termios.c_cc[6] as usize; // VMIN
        let vtime = self.termios.c_cc[5] as usize; // VTIME
        if !self.m2s.is_empty() {
            let ready = if canon || force {
                true
            } else {
                // Raw mode: do not return until VMIN bytes are queued
                // (capped by the caller's buffer, as on Linux).
                self.m2s.len() >= vmin.min(buf.len())
            };
            if ready {
                let mut n = core::cmp::min(buf.len(), self.m2s.len());
                if canon {
                    // Canonical reads return at most one line, even when
                    // more lines are already queued behind it.
                    if let Some(pos) = self.m2s.iter().position(|&b| b == b'\n') {
                        n = n.min(pos + 1);
                    }
                }
                for b in buf[..n].iter_mut() {
                    *b = self.m2s.pop_front().unwrap();
                }
                wake_pipe_waiters();
                return Ok(n);
            }
            // Below VMIN: fall through to EOF/hangup checks, else EAGAIN.
        }
        // VEOF (Ctrl+D) on empty line: signal EOF to reader
        if self.eof_pending {
            self.eof_pending = false;
            return Ok(0);
        }
        if !self.master_open {
            // Master has closed: EOF after draining (repeatedly, as Linux).
            return Ok(0);
        }
        if !canon && !nonblock && vmin == 0 && vtime == 0 && self.m2s.is_empty() {
            // VMIN=0,VTIME=0 on a blocking fd: poll-like immediate 0.
            return Ok(0);
        }
        Err(crate::errno::sys::EAGAIN)
    }

    pub fn slave_write(&mut self, buf: &[u8], nonblock: bool) -> Result<usize, u64> {
        loop {
            if self.flow_stopped {
                // IXON: output is stopped by VSTOP — report full, like a pipe.
                return Err(crate::errno::sys::EAGAIN);
            }
            if !self.master_open {
                // Linux: slave write after master close fails EIO.
                return Err(crate::errno::sys::EIO);
            }
            let space = PTY_BUF_CAPACITY.saturating_sub(self.s2m.len());
            if space > 0 {
                // ponytail: OPOST|ONLCR for shell output (matches echo path).
                const ONLCR: u32 = 0o4;
                const OPOST: u32 = 0o1;
                let out_nl = self.termios.c_oflag & (OPOST | ONLCR) == (OPOST | ONLCR);
                let to_write = core::cmp::min(buf.len(), space);
                for &b in &buf[..to_write] {
                    if b == b'\n' && out_nl {
                        if self.s2m.len() + 1 >= PTY_BUF_CAPACITY {
                            break;
                        }
                        self.s2m.push_back(b'\r');
                        self.s2m.push_back(b'\n');
                    } else if self.s2m.len() < PTY_BUF_CAPACITY {
                        self.s2m.push_back(b);
                    } else {
                        break;
                    }
                }
                // Caller (`pty_slave_write`) calls `wake_pipe_waiters()`
                // after dropping `pty.lock()` (AGENTS.md §1: never hold a
                // data/pty lock across wake/CPUS locks).
                return Ok(to_write);
            }
            if nonblock {
                return Err(crate::errno::sys::EAGAIN);
            }
            return Err(crate::errno::sys::EAGAIN);
        }
    }
}

pub static PTY_TABLE: SpinLock<BTreeMap<u32, Arc<SpinLock<PtyPair>>>> =
    SpinLock::new(BTreeMap::new());

/// Allocate a new PTY pair and return `(id, Arc<SpinLock<PtyPair>>)`.
pub fn alloc_pty() -> (u32, Arc<SpinLock<PtyPair>>) {
    let mut table = PTY_TABLE.lock();
    let mut id = 0u32;
    while table.contains_key(&id) {
        id += 1;
    }
    let pair = Arc::new(SpinLock::new(PtyPair::new(id)));
    table.insert(id, pair.clone());
    (id, pair)
}

pub fn get_pty(id: u32) -> Option<Arc<SpinLock<PtyPair>>> {
    PTY_TABLE.lock().get(&id).cloned()
}

// ── The POSIX pty API (`posix_openpt` and friends) ──────────────────────────
//
// These are the entry points a program reaches through glibc's `openpty(3)`,
// which is how zellij obtains a pty for each pane. `/dev/ptmx` and the
// `TIOCGPTN`/`TIOCSPTLCK` ioctl pair are the older interface; the POSIX calls
// are not implemented in terms of them here, they are implemented directly,
// because the syscall numbers (622/624/625/626) must be dispatched at all.
//
// Previously they were absent, so `openpty` failed with ENOSYS and zellij
// stalled after "session initialized, spawning tabs" with no panes and no
// diagnostic. `ptyrun` kept working because it opens `/dev/ptmx` directly,
// which is exactly why PTYs looked healthy while zellij could not get one.

/// Install a freshly allocated master into the process's fd table and return
/// the fd, mirroring what `open_path` does for `/dev/ptmx`.
pub fn register_master_fd(id: u32, flags: u32, pty: Arc<SpinLock<PtyPair>>) -> u64 {
    let vnode = crate::fs::vfs::VNode::PtyMaster(pty.clone());
    let arc_vnode = Arc::new(SpinLock::new(crate::fs::vfs::OpenFile {
        vnode,
        flags: flags as u64,
        path: alloc::format!("/dev/ptmx ({})", id),
    }));
    pty_acquire(&pty, true);

    let thread = match crate::tasks::current_thread() {
        Some(t) => t,
        None => return crate::errno::sys::EBADF,
    };
    let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
    {
        let mut files = p.files.lock();
        for i in 0..files.fd_table.len() {
            if files.fd_table[i].is_none() {
                files.fd_table[i] = Some(arc_vnode.clone());
                return i as u64;
            }
        }
    }
    p.files.lock().fd_table.push(Some(arc_vnode));
    p.files.lock().fd_cloexec.push(false);
    (p.files.lock().fd_table.len() - 1) as u64
}

/// The pty id behind an open master fd, or `None` if it is not one.
pub fn master_id(fd: u32) -> Option<u32> {
    let proc = crate::tasks::current_process()?;
    let p = proc.lock();
    let files_guard = p.files.lock();
    let f = files_guard.fd_table.get(fd as usize)?.as_ref()?;
    let g = f.lock();
    match &g.vnode {
        crate::fs::vfs::VNode::PtyMaster(pty) => Some(pty.lock().id),
        _ => None,
    }
}

/// Clear the lock on the pair behind `fd` so `/dev/pts/<n>` can be opened.
pub fn unlock_master(fd: u32) -> u64 {
    let proc = match crate::tasks::current_process() {
        Some(p) => p,
        None => return crate::errno::sys::EBADF,
    };
    let vnode_arc = {
        let p = proc.lock();
        match p.files.lock().fd_table.get(fd as usize) {
            Some(Some(f)) => f.clone(),
            _ => return crate::errno::sys::EBADF,
        }
    };
    let g = vnode_arc.lock();
    match &g.vnode {
        crate::fs::vfs::VNode::PtyMaster(pty) => {
            pty.lock().locked = false;
            0
        }
        _ => crate::errno::sys::ENOTTY,
    }
}

pub fn remove_pty(id: u32) {
    PTY_TABLE.lock().remove(&id);
}

/// A new open description for one side of `pair` (from open(), never from
/// dup()/fork() which share the OpenFile). Call with no locks held.
pub fn pty_acquire(pair: &Arc<SpinLock<PtyPair>>, is_master: bool) {
    let mut p = pair.lock();
    if is_master {
        p.master_count += 1;
        p.master_open = true;
    } else {
        p.slave_count += 1;
        p.slave_open = true;
        p.slave_opened_once = true;
    }
}

/// The last fd reference to an open description closed (caller verified via
/// `Arc::strong_count`). Clears the side, wakes PipeWait blockers sleeping in
/// pty_master/slave_read, and frees the pair when both sides are done.
/// Call with no locks held: takes pty lock (leaf), then SCHEDULER via the
/// wake (same as the existing pipe-close path), then PTY_TABLE (leaf).
/// Established: tasks.rs exit teardown / fsio.rs sys_close hold no locks here.
const HUPCL_BIT: u32 = 0o2000;

pub fn pty_release(pair: &Arc<SpinLock<PtyPair>>, is_master: bool) {
    let (empty, id, hangup_pgrp) = {
        let mut p = pair.lock();
        if is_master {
            p.master_count = p.master_count.saturating_sub(1);
            if p.master_count == 0 {
                p.master_open = false;
            }
            // Last master close hangs up the slave: with HUPCL set, the
            // foreground group gets SIGHUP (+SIGCONT for stopped members),
            // exactly as Linux's do_tty_hangup. Delivered below, after
            // the pair lock drops.
            let hp = if p.master_count == 0 && p.fg_explicit && p.termios.c_cflag & HUPCL_BIT != 0 && p.pgrp > 0 {
                p.pgrp
            } else {
                0
            };
            (p.master_count == 0 && p.slave_count == 0, p.id, hp)
        } else {
            p.slave_count = p.slave_count.saturating_sub(1);
            if p.slave_count == 0 {
                p.slave_open = false;
            }
            (p.master_count == 0 && p.slave_count == 0, p.id, 0)
        }
    };
    if hangup_pgrp > 0 {
        // SIGHUP, then SIGCONT so stopped members can act on the HUP
        // (mirrors do_tty_hangup's order).
        crate::syscalls::proc::sys_kill_pgrp(hangup_pgrp as i64, 1); // SIGHUP
        crate::syscalls::proc::sys_kill_pgrp(hangup_pgrp as i64, 18); // SIGCONT
    }
    crate::tasks::wake_pipe_waiters();
    if empty {
        remove_pty(id);
    }
}

/// Drain deferred line-discipline signals from the pair. Call with no
/// locks held, then deliver via sys_kill_pgrp.
pub fn take_pending_sigs(pair: &Arc<SpinLock<PtyPair>>) -> (i32, Vec<i32>) {
    let mut p = pair.lock();
    (p.pgrp, core::mem::take(&mut p.pending_sigs))
}

/// Deliver `(fg_pgid, signals)` collected from a pair channel operation.
pub fn deliver_pending_sigs(pgrp: i32, sigs: Vec<i32>) {
    if pgrp <= 0 {
        return;
    }
    for sig in sigs {
        crate::syscalls::proc::sys_kill_pgrp(pgrp as i64, sig);
    }
}

/// Inject one byte as if typed on the master (TIOCSTI): it runs the
/// full line discipline, and any signal character is delivered after
/// the pair lock drops, exactly as in pty_master_write.
pub fn pty_inject(pair: &Arc<SpinLock<PtyPair>>, b: u8) {
    {
        let mut p = pair.lock();
        let _ = p.master_write(&[b], false);
    }
    let (pgrp, sigs) = take_pending_sigs(pair);
    deliver_pending_sigs(pgrp, sigs);
}

/// Read from master channel with thread blocking if empty and not nonblocking.
pub fn pty_master_read(
    pty: &Arc<SpinLock<PtyPair>>,
    buf: &mut [u8],
    nonblock: bool,
) -> Result<usize, u64> {
    loop {
        {
            let mut pair = pty.lock();
            match pair.master_read(buf, nonblock) {
                Ok(n) => return Ok(n),
                Err(e) if e == crate::errno::sys::EAGAIN && !nonblock => {}
                Err(e) => return Err(e),
            }
        }
        block_current_thread(PendingBlock::PipeWait);
    }
}

/// Write to master channel with thread blocking if full and not nonblocking.
pub fn pty_master_write(
    pty: &Arc<SpinLock<PtyPair>>,
    buf: &[u8],
    nonblock: bool,
) -> Result<usize, u64> {
    loop {
        let res = {
            let mut pair = pty.lock();
            match pair.master_write(buf, nonblock) {
                Ok(n) => Ok(n),
                Err(e) => Err(e),
            }
        };
        let (pgrp, sigs) = take_pending_sigs(pty);
        deliver_pending_sigs(pgrp, sigs);
        match res {
            Ok(n) => return Ok(n),
            Err(e) if e == crate::errno::sys::EAGAIN && !nonblock => {}
            Err(e) => return Err(e),
        }
        block_current_thread(PendingBlock::PipeWait);
    }
}

/// Read from slave channel with thread blocking if empty and not nonblocking.
pub fn pty_slave_read(
    pty: &Arc<SpinLock<PtyPair>>,
    buf: &mut [u8],
    nonblock: bool,
) -> Result<usize, u64> {
    // Job control on the pty slave: a process in a background process group
    // reading the terminal gets SIGTTIN. tmux and zellij both hold the slave
    // and spawn panes into other groups, so this is the check that stops a
    // backgrounded pane from consuming the terminal's input.
    //
    // `wait_until_foreground` blocks *inside* the check rather than returning
    // to the caller. A plain park here races with SIGCONT: the kernel marks
    // the process stopped and the parent's `kill` sweeps the wait queues, but
    // this thread only reaches its wait queue afterwards, so the sweep finds
    // nothing and the thread sleeps forever with a pending stop.
    if !nonblock {
        wait_until_foreground(pty, crate::arch::x86_64::abi::SIGTTIN);
    }
    // VTIME (deciseconds): VMIN=0 waits at most VTIME for the first byte
    // then returns 0; VMIN>0 uses VTIME as the inter-byte timer once at
    // least one byte is queued. Deadlines are TICKS (1 tick = 1 ms).
    const ICANON_R: u32 = 0o2;
    let (canon, vmin, vtime_ms) = {
        let p = pty.lock();
        (
            p.termios.c_lflag & ICANON_R != 0,
            p.termios.c_cc[6] as u64,
            p.termios.c_cc[5] as u64 * 100,
        )
    };
    let mut deadline: Option<u64> = None;
    if !nonblock && !canon && vtime_ms > 0 {
        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
        deadline = Some(now + vtime_ms);
    }
    let mut last_len = 0usize;
    loop {
        {
            let mut pair = pty.lock();
            match pair.slave_read_inner(buf, nonblock, false) {
                Ok(n) => return Ok(n),
                Err(e) if e == crate::errno::sys::EAGAIN && !nonblock => {
                    if let Some(d) = deadline {
                        let now = crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed) as u64;
                        let qlen = pair.m2s.len();
                        if vmin > 0 && qlen > last_len {
                            // Inter-byte timer restarts on growth.
                            deadline = Some(now + vtime_ms);
                            last_len = qlen;
                        } else if now >= d {
                            if vmin == 0 {
                                return Ok(0);
                            }
                            // Expired with 1..VMIN-1 bytes queued: return
                            // what there is (Linux inter-byte timeout).
                            match pair.slave_read_inner(buf, nonblock, true) {
                                Ok(n) => return Ok(n),
                                Err(_) => {}
                            }
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
        // A blocking read must be interruptible by a signal.
        //
        // Otherwise the loop parks forever: delivery happens on return to user
        // mode (invariant 8), and a thread asleep here never gets there. So
        // `kill(child, SIGTERM)` on a process blocked reading a pty would never
        // take effect and the parent would wait in waitpid() indefinitely.
        //
        // `check_any_fatal` exits the process for a pending SIG_DFL-fatal
        // signal and returns immediately otherwise, leaving a
        // handler/ignored/blocked signal for the normal tick path.
        crate::tasks::check_any_fatal();
        match deadline {
            Some(d) => block_current_thread(PendingBlock::PipeWaitDeadline { deadline: d }),
            None => block_current_thread(PendingBlock::PipeWait),
        }
    }
}

/// `TOSTOP` (c_oflag): stop a background process group that writes the
/// terminal. Off by default, which is why a background write is normally
/// allowed and only `tcsetpgrp` raises SIGTTOU unconditionally.
///
/// The value is Linux's `<asm-generic/termbits.h>` `TOSTOP` = `0x00100`
/// (octal `0400`). It is spelled in hex here to defeat the octal/hex trap that
/// produced `0o100` (`0x40` = `OFILL`) previously: the bit-match against
/// `c_oflag` therefore never fired and a background write under TOSTOP was let
/// through. Clients pass the libc constant verbatim, so the kernel must agree.
const TOSTOP: u32 = 0x00100;

/// Block until this process is in the pty's foreground group, stopping it with
/// `sig` (SIGTTIN for reads, SIGTTOU for writes) the first time it is found in
/// the background.
///
/// The stop is applied *inline* rather than queued as a signal: the thread is
/// inside a syscall, so its saved frame is a kernel frame and `can_deliver`
/// refuses signals to those (invariant 8). A queued SIGTTIN would sit
/// undelivered. See `stop_self_for_tty_io`.
///
/// Parks as `PendingBlock::JobControl` and re-tests on every wake, so a
/// `SIGCONT` that races the park is caught on the next dispatch rather than
/// being lost — see `park_until_stopped_cleared`.
fn wait_until_foreground(pty: &Arc<SpinLock<PtyPair>>, sig: i32) {
    // A process that ignores or blocks the stop signal is not stopped, exactly
    // as in Linux (`tty_check_change` honours the disposition): the background
    // read/write is allowed to proceed. Shells and job-control clients set
    // SIGTTOU to SIG_IGN around tcsetpgrp for precisely this reason.
    if crate::tasks::signal_is_ignored_or_blocked(sig) {
        return;
    }
    let mut stopped_once = false;
    crate::tasks::park_until_stopped_cleared(|| {
        if is_foreground(pty) {
            return true;
        }
        if !stopped_once {
            stopped_once = true;
            crate::tasks::stop_self_for_tty_io(sig);
        }
        false
    });
}

/// Is the calling process in this pty's foreground group?
///
/// A pty with no foreground group recorded is treated as "yes": a lone shell,
/// or one whose owner never called `tcsetpgrp`, must not be stopped on its
/// first read.
fn is_foreground(pty: &Arc<SpinLock<PtyPair>>) -> bool {
    let fg = pty.lock().pgrp;
    if fg <= 0 {
        return true;
    }
    let pgid = match crate::tasks::current_thread() {
        Some(t) => crate::tasks::thread_process(&t).lock().pgid as i32,
        None => return true,
    };
    fg == pgid
}

/// Write to slave channel with thread blocking if full and not nonblocking.
pub fn pty_slave_write(
    pty: &Arc<SpinLock<PtyPair>>,
    buf: &[u8],
    nonblock: bool,
) -> Result<usize, u64> {
    // Background write => SIGTTOU. The process is stopped and the bytes are
    // dropped, so a background job cannot paint over the foreground pane's
    // screen. Park until foregrounded, exactly as the read path does, so the
    // stop behaves the same way in both directions.
    // SIGTTOU on a background write is gated on TOSTOP, exactly as in Linux.
    //
    // Blocking every background write regardless of TOSTOP deadlocks ordinary
    // shell output: a shell that has backgrounded a job still writes its own
    // prompt and diagnostics, and gating those on the foreground group stops
    // the shell itself the moment it stops caring. Linux only raises SIGTTOU
    // from `write(2)` when the terminal has TOSTOP set; the *unconditional*
    // SIGTTOU applies to `tcsetpgrp` from a background group, which is a
    // different call and is handled in the ioctl path.
    if !nonblock && pty.lock().termios.c_oflag & TOSTOP != 0 {
        wait_until_foreground(pty, crate::arch::x86_64::abi::SIGTTOU);
    }
    loop {
        let res = {
            let mut pair = pty.lock();
            pair.slave_write(buf, nonblock)
        };
        match res {
            Ok(n) => {
                wake_pipe_waiters();
                return Ok(n);
            }
            Err(e) if e == crate::errno::sys::EAGAIN && !nonblock => {}
            Err(e) => return Err(e),
        }
        block_current_thread(PendingBlock::PipeWait);
    }
}

/// Readiness for epoll / poll: `(readable, writable)`.
pub fn pty_master_readiness(pty: &Arc<SpinLock<PtyPair>>) -> (bool, bool) {
    let pair = pty.lock();
    let readable = !pair.s2m.is_empty() || (pair.packet_mode && pair.packet_pending != 0);
    let writable = pair.m2s.len() < PTY_BUF_CAPACITY;
    (readable, writable)
}

pub fn pty_slave_readiness(pty: &Arc<SpinLock<PtyPair>>) -> (bool, bool) {
    let pair = pty.lock();
    let readable = !pair.m2s.is_empty() || !pair.master_open;
    let writable = pair.s2m.len() < PTY_BUF_CAPACITY;
    (readable, writable)
}

// ── Unit tests (P3: advanced TTY flow control + remaining input flags) ────
//
// These run through the public `PtyPair` API (master_write → slave_read,
// slave_write → master_read) without fds, locks or blocking, so they pin the
// line-discipline behaviour added for IXON/ISTIP/INLCR/IGNCR/ECHOCTL/VWERASE.

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    // Local copies of the flag values the kernel itself uses (see
    // master_write's locals and the c_cc layout defaults).
    const ICANON_T: u32 = 0o2;

    fn new_pty() -> PtyPair {
        // Raw mode for most input tests: input flows straight to the slave
        // queue, so assertions read slave_read.
        let mut p = PtyPair::new(7);
        p.termios.c_lflag &= !ICANON_T;
        p
    }

    fn slave_read_all(p: &mut PtyPair, max: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..max {
            let mut buf = [0u8; 64];
            match p.slave_read(&mut buf, true) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
        out
    }

    fn master_read_all(p: &mut PtyPair, max: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..max {
            let mut buf = [0u8; 64];
            match p.master_read(&mut buf, true) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
        out
    }

    #[test]
    fn istrip_strips_bit_7() {
        let mut p = new_pty();
        p.termios.c_iflag |= ISTRIP;
        p.master_write(&[0x80 | b'x', b'y'], false).unwrap();
        assert_eq!(slave_read_all(&mut p, 4), b"xy");
    }

    #[test]
    fn inlcr_maps_nl_to_cr() {
        let mut p = new_pty();
        p.termios.c_iflag &= !ICRNL; // so the mapping is observable
        p.termios.c_iflag |= INLCR;
        p.master_write(b"\n", false).unwrap();
        assert_eq!(slave_read_all(&mut p, 4), b"\r");
    }

    #[test]
    fn igncr_drops_cr() {
        let mut p = new_pty();
        p.termios.c_iflag &= !ICRNL;
        p.termios.c_iflag |= IGNCR;
        p.master_write(b"\r", false).unwrap();
        assert!(slave_read_all(&mut p, 4).is_empty());
    }

    #[test]
    fn ixon_vstop_suspends_vstart_resumes_slave_write() {
        let mut p = new_pty();
        let v_start = p.termios.c_cc[8];
        let v_stop = p.termios.c_cc[9];
        assert!(IXON != 0);

        // VSTOP stops output and is consumed.
        p.master_write(&[v_stop], false).unwrap();
        assert!(p.flow_stopped);
        assert!(matches!(
            p.slave_write(b"hello", false),
            Err(crate::errno::sys::EAGAIN)
        ));

        // VSTART restarts output.
        p.master_write(&[v_start], false).unwrap();
        assert!(!p.flow_stopped);
        assert_eq!(p.slave_write(b"hello", false), Ok(5));
    }

    #[test]
    fn echoc_echoes_control_chars_as_caret() {
        let mut p = new_pty();
        p.termios.c_lflag |= ECHO | ECHOCTL;
        p.master_write(&[0x01, b'a'], false).unwrap();
        assert_eq!(master_read_all(&mut p, 8), b"^Aa");
    }

    #[test]
    fn vwerase_erases_word_and_echoes_with_echoc() {
        let mut p = new_pty();
        p.termios.c_lflag |= ICANON_T;
        p.termios.c_lflag |= ECHO | ECHOCTL;
        p.master_write(b"hello world", false).unwrap();
        assert_eq!(p.canon_buf.iter().copied().collect::<Vec<u8>>(), b"hello world");

        let v_werase = p.termios.c_cc[14];
        p.master_write(&[v_werase], false).unwrap();
        // "world" erased; the separating space remains (Linux-style).
        assert_eq!(p.canon_buf.iter().copied().collect::<Vec<u8>>(), b"hello ");
        assert_eq!(master_read_all(&mut p, 8), b"^W");
    }
}

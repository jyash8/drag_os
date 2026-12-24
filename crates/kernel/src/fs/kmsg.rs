//! `/dev/kmsg` (chardev 1:11) + `/proc/kmsg`: a userspace-readable/
//! writable kernel log ring. Writes append to the ring; reads return
//! ring bytes from the fd's cursor. Kernel print output (both COM1
//! `print!` and debugcon `dprint!`) is captured line-buffered with
//! monotonic `[secs.mmm]` timestamps via `capture()` — the structured
//! kernel log (Ferrite `klog.rs` model, adapted: no fbcon layer, and
//! `/proc/kmsg` is a snapshot read rather than a blocking stream;
//! `/dev/kmsg` remains the cursor-based interface).

use alloc::string::String;
use alloc::sync::Arc;

use crate::syscalls::Stat;
use crate::errno::sys::{EINVAL, ENOTDIR};
use crate::sync::spinlock::SpinLock;
use crate::fs::vfs::FileNode;

const RING_CAP: usize = 65536;

/// Fixed-capacity circular ring in static storage — allocation-free
/// so capture works before heap init (a VecDeque here panicked boot:
/// first append allocated pre-heap). `start` indexes the oldest byte.
struct Ring {
    buf: [u8; RING_CAP],
    start: usize,
    len: usize,
}

impl Ring {
    fn push(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.len < RING_CAP {
                self.buf[(self.start + self.len) % RING_CAP] = b;
                self.len += 1;
            } else {
                self.buf[self.start] = b;
                self.start = (self.start + 1) % RING_CAP;
            }
        }
    }

    fn at(&self, logical: usize) -> u8 {
        self.buf[(self.start + logical) % RING_CAP]
    }
}

static RING: SpinLock<Ring> = SpinLock::new(Ring {
    buf: [0; RING_CAP],
    start: 0,
    len: 0,
});

/// Append to the kernel log ring.
pub fn kmsg_write(bytes: &[u8]) {
    RING.lock().push(bytes);
}

/// Discard the whole ring (`SYSLOG_ACTION_CLEAR`, and the clear half of
/// `SYSLOG_ACTION_READ_CLEAR`).
pub fn kmsg_clear() {
    let mut ring = RING.lock();
    ring.start = 0;
    ring.len = 0;
}

/// Non-blocking variant for the print-capture path: returns false
/// (entry dropped) when the ring lock is contended — capture runs in
/// print/fault contexts where blocking could deadlock.
fn kmsg_write_try(bytes: &[u8]) -> bool {
    match RING.try_lock() {
        Some(mut ring) => {
            ring.push(bytes);
            true
        }
        None => false,
    }
}

/// Partial-line buffer for print capture (completed lines are
/// timestamp-prefixed and appended to the ring). Fixed static storage:
/// capture runs on every print including pre-heap early boot and
/// fault paths, so it must never allocate (a Vec here panicked boot
/// with "memory allocation of 8 bytes failed" before heap init).
struct LineBuf {
    buf: [u8; 4096],
    len: usize,
}

static LINE_BUF: SpinLock<LineBuf> = SpinLock::new(LineBuf {
    buf: [0; 4096],
    len: 0,
});

fn push_u64(buf: &mut [u8], n: &mut usize, mut v: u64) {
    let mut tmp = [0u8; 20];
    let mut t = 0;
    if v == 0 {
        buf[*n] = b'0';
        *n += 1;
        return;
    }
    while v > 0 {
        tmp[t] = b'0' + (v % 10) as u8;
        t += 1;
        v /= 10;
    }
    while t > 0 {
        t -= 1;
        buf[*n] = tmp[t];
        *n += 1;
    }
}

/// Capture raw print-path bytes into the ring, timestamping each
/// completed line. Try-locks only and allocation-free: in
/// fault/nested print contexts a contended capture is simply dropped
/// (diagnostics must never wedge the printer). Overlong lines flush
/// raw at 4 KiB.
pub fn capture(bytes: &[u8]) {
    let Some(mut line) = LINE_BUF.try_lock() else {
        return;
    };
    for &b in bytes {
        if b == b'\n' {
            let ns = crate::time::monotonic_nanos(
                crate::time::TICKS.load(core::sync::atomic::Ordering::Relaxed),
            ) as u64;
            let mut entry = [0u8; 4096 + 40];
            let mut n = 0usize;
            entry[n] = b'[';
            n += 1;
            push_u64(&mut entry, &mut n, ns / 1_000_000_000);
            entry[n] = b'.';
            n += 1;
            let ms = (ns / 1_000_000) % 1000;
            entry[n] = b'0' + (ms / 100) as u8;
            entry[n + 1] = b'0' + ((ms / 10) % 10) as u8;
            entry[n + 2] = b'0' + (ms % 10) as u8;
            n += 3;
            entry[n] = b']';
            n += 1;
            entry[n] = b' ';
            n += 1;
            entry[n..n + line.len].copy_from_slice(&line.buf[..line.len]);
            n += line.len;
            entry[n] = b'\n';
            n += 1;
            kmsg_write_try(&entry[..n]);
            line.len = 0;
        } else {
            if line.len >= 4096 {
                kmsg_write_try(&line.buf[..line.len]);
                line.len = 0;
            }
            let idx = line.len;
            line.buf[idx] = b;
            line.len = idx + 1;
        }
    }
}

/// Whole-ring snapshot as a String (for `/proc/kmsg`).
pub fn snapshot_string() -> alloc::string::String {
    let ring = RING.lock();
    let bytes: alloc::vec::Vec<u8> = (0..ring.len).map(|i| ring.at(i)).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `Write` adapter that forwards to the real port AND captures into
/// the kmsg ring. Used by both print choke points.
pub struct CaptureWriter<W: core::fmt::Write>(pub W);

impl<W: core::fmt::Write> core::fmt::Write for CaptureWriter<W> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let r = self.0.write_str(s);
        capture(s.as_bytes());
        r
    }
}

pub struct KmsgNode;

impl FileNode for KmsgNode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize, u64> {
        let ring = RING.lock();
        if offset >= ring.len {
            return Ok(0);
        }
        let avail = ring.len - offset;
        let n = core::cmp::min(avail, buf.len());
        for (i, dst) in buf[..n].iter_mut().enumerate() {
            *dst = ring.at(offset + i);
        }
        Ok(n)
    }

    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize, u64> {
        kmsg_write(buf);
        Ok(buf.len())
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn FileNode>, u64> {
        Err(ENOTDIR)
    }

    fn create(&self, _name: &str, _is_dir: bool, _mode: u32, _uid: u32, _gid: u32) -> Result<Arc<dyn FileNode>, u64> {
        Err(ENOTDIR)
    }

    fn truncate(&self, _size: usize) -> Result<(), u64> {
        Err(EINVAL)
    }

    fn stat(&self) -> Stat {
        let mut st = Stat::default();
        st.st_mode = 0o020000 | 0o600; // S_IFCHR | 0600
        st.st_rdev = (1 << 8) | 11; // makedev(1, 11)
        st.st_ino = 11;
        st.st_nlink = 1;
        st.st_size = RING.lock().len as i64;
        st.st_blksize = 4096;
        st
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn size(&self) -> usize {
        RING.lock().len
    }

    fn list_dir(&self) -> Result<alloc::vec::Vec<(alloc::string::String, bool)>, u64> {
        Err(ENOTDIR)
    }
}

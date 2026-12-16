//! Kernel-side definitions for `include/linux/io.h`: `ioremap` over the
//! HHDM, the MMIO accessor family, the C port-I/O names, and the I/O
//! memory copy helpers. This is the low-level bus-access layer every
//! hosted driver needs (vboxvideo uses `readl`/`writel` on its VRAM
//! mapping, `inl`/`inw`/`outw`/`outl` for the VBE and HGSMI ports, and
//! `memcpy_fromio`/`memcpy_toio`/`memset_io` on guest-heap buffers).
//!
//! # Mapping model (pinned)
//!
//! `ioremap(phys, size)` is `HHDM_BASE + phys` (AGENTS.md §16.5: all
//! physical memory is already mapped). Nothing is allocated per mapping,
//! so `iounmap` (defined in `pci.rs`, shared with `pci_iomap`) is a true
//! no-op and `size` is accepted but unused. Documented limitation, same
//! as `pci_iomap`: the HHDM mapping is cacheable, whereas MMIO normally
//! wants uncached access. `ioremap_wc` is therefore identical (no PAT
//! reprogramming); drivers observe correct *values* through volatile
//! accesses, only performance/ordering hints are lost.
//!
//! # MMIO accessors
//!
//! `readb/readw/readl/readq` and `writeb/writew/writel/writeq` are
//! volatile loads/stores of the natural width. The caller contract
//! (Linux's) is: `addr` is a mapped register/buffer address, naturally
//! aligned for the width, and not concurrently accessed through a
//! non-volatile alias (use `memcpy_*io` for buffers). A NULL address
//! panics here instead of faulting, so a broken driver names itself.
//! `*_relaxed` variants are the same accesses: x86 gives MMIO its
//! ordering through the access itself; there is no separate relaxed
//! instruction to emit.
//!
//! # Port I/O
//!
//! The C names (`inb`/`inw`/`inl`/`outb`/`outw`/`outl`) forward to the
//! existing `arch::x86_64::io` primitives. Value-first argument order,
//! as in Linux's `<asm/io.h>` (`outb(value, port)`).
//!
//! No kernel lock is taken anywhere in this module (MMIO is caller
//! serialized, as in Linux), so it adds no lock-order edge (§1).

use core::ffi::{c_int, c_void};

/// Physical-to-HHDM translation shared by `ioremap` and the copy helpers.
fn hhdm_ptr(phys: u64) -> *mut c_void {
    let hhdm = shared::boot::boot_info::HHDM_BASE.0;
    match hhdm.checked_add(phys) {
        Some(virt) => virt as *mut c_void,
        None => core::ptr::null_mut(),
    }
}

/// Volatile MMIO read of `T`.
///
/// SAFETY (caller contract, shared by every accessor below): `addr` is
/// non-NULL (checked here), points at a live mapping of at least
/// `size_of::<T>()` bytes, is aligned for `T`, and is not concurrently
/// accessed through a non-volatile alias.
unsafe fn mmio_read<T>(addr: *const c_void, who: &str) -> T {
    if addr.is_null() {
        panic!("linuxkpi: {who}(NULL)");
    }
    // SAFETY: per the caller contract above.
    unsafe { core::ptr::read_volatile(addr.cast::<T>()) }
}

/// Volatile MMIO write of `T`; same caller contract as `mmio_read`.
unsafe fn mmio_write<T>(addr: *mut c_void, value: T, who: &str) {
    if addr.is_null() {
        panic!("linuxkpi: {who}(NULL)");
    }
    // SAFETY: per the caller contract above.
    unsafe { core::ptr::write_volatile(addr.cast::<T>(), value) }
}

/// `void *ioremap(unsigned long phys_addr, unsigned long size)`
/// (io.h) — map a physical range for CPU access. HHDM model (module
/// docs): returns `HHDM_BASE + phys_addr`, or NULL on address overflow.
/// Never fails otherwise; `size` is unused.
///
/// # Safety (caller contract, per the header)
/// `phys_addr` must name a device/memory range the caller is allowed to
/// touch, and the returned pointer must only be used within `size`
/// bytes (`iounmap` accepts it but frees nothing).
#[unsafe(no_mangle)]
pub extern "C" fn ioremap(phys_addr: u64, _size: usize) -> *mut c_void {
    hhdm_ptr(phys_addr)
}

/// `void *ioremap_wc(unsigned long phys_addr, unsigned long size)`
/// (io.h) — write-combining `ioremap`. In this KPI it is exactly
/// `ioremap`: the HHDM mapping's cache attributes cannot be changed
/// per-range without PAT window plumbing (documented limitation).
///
/// # Safety (caller contract)
/// As `ioremap`.
#[unsafe(no_mangle)]
pub extern "C" fn ioremap_wc(phys_addr: u64, size: usize) -> *mut c_void {
    ioremap(phys_addr, size)
}

/// `u8 readb(const void *addr)` (io.h) — volatile 1-byte MMIO read.
///
/// # Safety (caller contract)
/// `addr` is a mapped, 1-byte-aligned register.
#[unsafe(no_mangle)]
pub extern "C" fn readb(addr: *const c_void) -> u8 {
    // SAFETY: caller contract; mmio_read checks NULL.
    unsafe { mmio_read(addr, "readb") }
}

/// `u16 readw(const void *addr)` (io.h) — volatile 2-byte MMIO read,
/// 2-byte aligned.
#[unsafe(no_mangle)]
pub extern "C" fn readw(addr: *const c_void) -> u16 {
    // SAFETY: caller contract; mmio_read checks NULL.
    unsafe { mmio_read(addr, "readw") }
}

/// `u32 readl(const void *addr)` (io.h) — volatile 4-byte MMIO read,
/// 4-byte aligned.
#[unsafe(no_mangle)]
pub extern "C" fn readl(addr: *const c_void) -> u32 {
    // SAFETY: caller contract; mmio_read checks NULL.
    unsafe { mmio_read(addr, "readl") }
}

/// `u64 readq(const void *addr)` (io.h) — volatile 8-byte MMIO read,
/// 8-byte aligned (x86_64).
#[unsafe(no_mangle)]
pub extern "C" fn readq(addr: *const c_void) -> u64 {
    // SAFETY: caller contract; mmio_read checks NULL.
    unsafe { mmio_read(addr, "readq") }
}

/// `void writeb(u8 value, void *addr)` (io.h) — volatile 1-byte write.
///
/// # Safety (caller contract)
/// As `readb`.
#[unsafe(no_mangle)]
pub extern "C" fn writeb(value: u8, addr: *mut c_void) {
    // SAFETY: caller contract; mmio_write checks NULL.
    unsafe { mmio_write(addr, value, "writeb") }
}

/// `void writew(u16 value, void *addr)` (io.h) — volatile 2-byte write.
#[unsafe(no_mangle)]
pub extern "C" fn writew(value: u16, addr: *mut c_void) {
    // SAFETY: caller contract; mmio_write checks NULL.
    unsafe { mmio_write(addr, value, "writew") }
}

/// `void writel(u32 value, void *addr)` (io.h) — volatile 4-byte write.
#[unsafe(no_mangle)]
pub extern "C" fn writel(value: u32, addr: *mut c_void) {
    // SAFETY: caller contract; mmio_write checks NULL.
    unsafe { mmio_write(addr, value, "writel") }
}

/// `void writeq(u64 value, void *addr)` (io.h) — volatile 8-byte write.
#[unsafe(no_mangle)]
pub extern "C" fn writeq(value: u64, addr: *mut c_void) {
    // SAFETY: caller contract; mmio_write checks NULL.
    unsafe { mmio_write(addr, value, "writeq") }
}

/// `u8 readb_relaxed(const void *addr)` (io.h) — same access as
/// `readb` on x86 (module docs).
#[unsafe(no_mangle)]
pub extern "C" fn readb_relaxed(addr: *const c_void) -> u8 {
    readb(addr)
}

/// `u16 readw_relaxed(const void *addr)` (io.h).
#[unsafe(no_mangle)]
pub extern "C" fn readw_relaxed(addr: *const c_void) -> u16 {
    readw(addr)
}

/// `u32 readl_relaxed(const void *addr)` (io.h).
#[unsafe(no_mangle)]
pub extern "C" fn readl_relaxed(addr: *const c_void) -> u32 {
    readl(addr)
}

/// `u64 readq_relaxed(const void *addr)` (io.h).
#[unsafe(no_mangle)]
pub extern "C" fn readq_relaxed(addr: *const c_void) -> u64 {
    readq(addr)
}

/// `void writeb_relaxed(u8 value, void *addr)` (io.h).
#[unsafe(no_mangle)]
pub extern "C" fn writeb_relaxed(value: u8, addr: *mut c_void) {
    writeb(value, addr)
}

/// `void writew_relaxed(u16 value, void *addr)` (io.h).
#[unsafe(no_mangle)]
pub extern "C" fn writew_relaxed(value: u16, addr: *mut c_void) {
    writew(value, addr)
}

/// `void writel_relaxed(u32 value, void *addr)` (io.h).
#[unsafe(no_mangle)]
pub extern "C" fn writel_relaxed(value: u32, addr: *mut c_void) {
    writel(value, addr)
}

/// `void writeq_relaxed(u64 value, void *addr)` (io.h).
#[unsafe(no_mangle)]
pub extern "C" fn writeq_relaxed(value: u64, addr: *mut c_void) {
    writeq(value, addr)
}

/// `void memcpy_fromio(void *dst, const void *src, size_t count)`
/// (io.h) — copy `count` bytes out of an MMIO region with volatile
/// reads. `dst` is ordinary RAM, `src` a mapped I/O address; the
/// regions must not overlap (memcpy contract).
///
/// # Safety (caller contract, per the header)
/// `src` must be a mapped I/O range of `count` bytes, `dst` a writable
/// RAM range of `count` bytes, and the two must not overlap.
#[unsafe(no_mangle)]
pub extern "C" fn memcpy_fromio(dst: *mut c_void, src: *const c_void, count: usize) {
    if count == 0 {
        return;
    }
    if dst.is_null() || src.is_null() {
        panic!("linuxkpi: memcpy_fromio(NULL)");
    }
    for i in 0..count {
        // SAFETY: per the caller contract, both ranges cover `count`
        // bytes; each byte read is volatile (I/O) and written to RAM.
        unsafe {
            let byte = (src as *const u8).add(i).read_volatile();
            (dst as *mut u8).add(i).write(byte);
        }
    }
}

/// `void memcpy_toio(void *dst, const void *src, size_t count)`
/// (io.h) — copy `count` bytes into an MMIO region with volatile
/// writes (RAM source, I/O destination, non-overlapping).
///
/// # Safety (caller contract, per the header)
/// `dst` must be a mapped I/O range of `count` bytes, `src` a readable
/// RAM range of `count` bytes, and the two must not overlap.
#[unsafe(no_mangle)]
pub extern "C" fn memcpy_toio(dst: *mut c_void, src: *const c_void, count: usize) {
    if count == 0 {
        return;
    }
    if dst.is_null() || src.is_null() {
        panic!("linuxkpi: memcpy_toio(NULL)");
    }
    for i in 0..count {
        // SAFETY: per the caller contract, both ranges cover `count`
        // bytes; each byte is read from RAM and written volatile (I/O).
        unsafe {
            let byte = (src as *const u8).add(i).read();
            (dst as *mut u8).add(i).write_volatile(byte);
        }
    }
}

/// `void memset_io(void *dst, int value, size_t count)` (io.h) — fill
/// `count` bytes of an MMIO region with the low byte of `value`,
/// volatile writes.
///
/// # Safety (caller contract, per the header)
/// `dst` must be a mapped I/O range of `count` bytes.
#[unsafe(no_mangle)]
pub extern "C" fn memset_io(dst: *mut c_void, value: c_int, count: usize) {
    if count == 0 {
        return;
    }
    if dst.is_null() {
        panic!("linuxkpi: memset_io(NULL)");
    }
    let byte = value as u8;
    for i in 0..count {
        // SAFETY: per the caller contract, `dst` covers `count` bytes;
        // each store is volatile (I/O).
        unsafe { (dst as *mut u8).add(i).write_volatile(byte) };
    }
}

// ---------------------------------------------------------------------------
// C port-I/O names (arch/x86_64/io.rs primitives).
// ---------------------------------------------------------------------------

/// `u8 inb(unsigned short port)` (asm/io.h) — one byte from an I/O port.
///
/// # Safety (caller contract, per the header)
/// `port` must be an I/O port the caller may access; port I/O is
/// privileged (the kernel runs in ring 0) and has device side effects.
#[unsafe(no_mangle)]
pub extern "C" fn inb(port: u16) -> u8 {
    // SAFETY: caller contract above; the arch primitive is a plain `in`.
    unsafe { crate::arch::x86_64::io::inb(port) }
}

/// `u16 inw(unsigned short port)` (asm/io.h) — one word from an I/O port.
#[unsafe(no_mangle)]
pub extern "C" fn inw(port: u16) -> u16 {
    // SAFETY: caller contract as `inb`.
    unsafe { crate::arch::x86_64::io::inw(port) }
}

/// `u32 inl(unsigned short port)` (asm/io.h) — one dword from an I/O port.
#[unsafe(no_mangle)]
pub extern "C" fn inl(port: u16) -> u32 {
    // SAFETY: caller contract as `inb`.
    unsafe { crate::arch::x86_64::io::inl(port) }
}

/// `void outb(u8 value, unsigned short port)` (asm/io.h) — one byte to
/// an I/O port (value first, Linux argument order).
#[unsafe(no_mangle)]
pub extern "C" fn outb(value: u8, port: u16) {
    // SAFETY: caller contract as `inb`.
    unsafe { crate::arch::x86_64::io::outb(port, value) }
}

/// `void outw(u16 value, unsigned short port)` (asm/io.h) — one word to
/// an I/O port.
#[unsafe(no_mangle)]
pub extern "C" fn outw(value: u16, port: u16) {
    // SAFETY: caller contract as `inb`.
    unsafe { crate::arch::x86_64::io::outw(port, value) }
}

/// `void outl(u32 value, unsigned short port)` (asm/io.h) — one dword
/// to an I/O port.
#[unsafe(no_mangle)]
pub extern "C" fn outl(value: u32, port: u16) {
    // SAFETY: caller contract as `inb`.
    unsafe { crate::arch::x86_64::io::outl(port, value) }
}

/// `void ioread16_rep(void *addr, void *buf, unsigned long count)`
/// (asm/io.h) - read `count` 16-bit words from MMIO `addr` into the
/// host buffer `buf` (the e1000 flash path's repeated read).
///
/// # Safety (caller contract, per the header)
/// `addr` is a mapped MMIO range of at least `count` words, `buf` a
/// writable buffer of `count` words, and the two do not overlap.
#[unsafe(no_mangle)]
pub extern "C" fn ioread16_rep(addr: *mut c_void, buf: *mut c_void, count: usize) {
    if addr.is_null() || (buf.is_null() && count != 0) {
        panic!("linuxkpi: ioread16_rep(NULL)");
    }
    for i in 0..count {
        // SAFETY: per the caller contract: both ranges are valid for
        // `count` u16 elements and do not overlap; volatile keeps the
        // MMIO read from being elided or reordered.
        unsafe {
            let value = core::ptr::read_volatile((addr as *const u16).add(i));
            core::ptr::write((buf as *mut u16).add(i), value);
        }
    }
}

/// `void iowrite16_rep(void *addr, const void *buf, unsigned long count)`
/// (asm/io.h) - write `count` 16-bit words from `buf` to MMIO `addr`.
///
/// # Safety (caller contract, per the header)
/// `addr` is a mapped MMIO range of at least `count` words, `buf` a
/// readable buffer of `count` words, and the two do not overlap.
#[unsafe(no_mangle)]
pub extern "C" fn iowrite16_rep(addr: *mut c_void, buf: *const c_void, count: usize) {
    if addr.is_null() || (buf.is_null() && count != 0) {
        panic!("linuxkpi: iowrite16_rep(NULL)");
    }
    for i in 0..count {
        // SAFETY: per the caller contract; volatile keeps every MMIO
        // write (the device observes each one).
        unsafe {
            let value = core::ptr::read((buf as *const u16).add(i));
            core::ptr::write_volatile((addr as *mut u16).add(i), value);
        }
    }
}

/// `void *phys_to_virt(unsigned long address)` (io.h) - the CPU address of
/// a physical address. Same HHDM model as [`ioremap`] (AGENTS.md §16.5:
/// all physical memory is mapped), which is exactly what this forwards
/// to; NULL only on address overflow.
#[unsafe(no_mangle)]
pub extern "C" fn phys_to_virt(phys_addr: u64) -> *mut c_void {
    hhdm_ptr(phys_addr)
}

//! vDSO: shared time page + embedded vDSO image mapped into every
//! user address space (AT_SYSINFO_EHDR auxv). glibc/musl call
//! `__vdso_clock_gettime` from Ring 3 for CLOCK_MONOTONIC/REALTIME —
//! without this every time call traps into the kernel (WebKit/Mesa
//! call clock_gettime constantly; the trap+scan on syscall exit made
//! it expensive). Design follows Ferrite's vdso: vvar page directly
//! below the image, TSC-based monotonic, seqlock only around the
//! realtime offset.
//!
//! Timebase coherence: the TSC frequency is measured against the
//! LAPIC tick count over a 200-tick window at first use, and tsc0 is
//! anchored so vDSO monotonic == kernel monotonic (ticks*1ms) at
//! calibration. Both clocks therefore advance at the same average
//! rate by construction; residual divergence is tick quantization.

use core::sync::atomic::Ordering;

use shared::memory::address::{PhysAddr, VirtAddr, PAGE_SIZE};
use shared::memory::flags::PageTableFlags;

use crate::arch::sync::spinlock::SpinLock;

/// Fixed vDSO load address: just below the 8 MiB user stack
/// (stack limit bottom is 0x7FFF_F7FF_F000), far above the ld.so
/// load base (0x7f00_0000_0000) and mmap_base (0x7000_0000_0000).
pub const VDSO_BASE: u64 = 0x0000_7FFF_F7E0_0000;
const VVAR_VA: u64 = VDSO_BASE - 0x1000;

/// End (exclusive) of the vDSO+vvar mapping range.
pub const VDSO_END: u64 =
    VDSO_BASE + ((VDSO_BLOB.len() as u64 + 0xFFF) & !0xFFF);

/// True for vaddrs in the shared vDSO/vvar range. These frames are
/// mapped into EVERY address space and owned by the kernel for its
/// lifetime: fork must copy the PTEs verbatim (no COW accounting)
/// and destroy/unmap must never free them.
pub fn is_vdso_range(vaddr: u64) -> bool {
    (VVAR_VA..VDSO_END).contains(&vaddr)
}

static VDSO_BLOB: &[u8] = include_bytes!(env!("VDSO_BIN"));

#[repr(C)]
struct VVar {
    seq: u32,
    _pad: u32,
    tsc0: u64,
    mult: u64,
    rt_offset: u64,
    base_sec: u64,
}

struct VdsoInfo {
    blob_phys: PhysAddr,
    blob_pages: usize,
    vvar_phys: PhysAddr,
    vvar: *mut VVar,
    tsc0: u64,
    mult: u64,
    clock_gettime_off: u64,
}

// SAFETY: fields are only accessed under INFO's spinlock at init, and
// via raw-pointer volatile accesses (tick_update / user vdso reads)
// afterwards — the same discipline as any shared time page.
unsafe impl Send for VdsoInfo {}

static INFO: SpinLock<Option<VdsoInfo>> = SpinLock::new(None);

/// Set only after INFO is fully populated. tick_update checks this
/// lock-free first: during calibration ensure_init holds INFO with
/// interrupts enabled and the tick would otherwise re-enter it.
static READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Minimal ELF64 dynsym scan for a symbol's st_value in the blob.
fn find_symbol(blob: &[u8], name: &str) -> Option<u64> {
    if blob.len() < 64 || &blob[0..4] != b"\x7fELF" || blob[4] != 2 {
        return None;
    }
    let rd16 = |o: usize| u16::from_le_bytes([blob[o], blob[o + 1]]);
    let rd32 = |o: usize| u32::from_le_bytes([blob[o], blob[o + 1], blob[o + 2], blob[o + 3]]);
    let rd64 = |o: usize| {
        u64::from_le_bytes([
            blob[o], blob[o + 1], blob[o + 2], blob[o + 3],
            blob[o + 4], blob[o + 5], blob[o + 6], blob[o + 7],
        ])
    };
    let shoff = rd64(0x28) as usize; // e_shoff (0x20 is e_phoff)
    let shentsize = rd16(0x3a) as usize;
    let shnum = rd16(0x3c) as usize;
    if shoff == 0 || shentsize < 64 {
        return None;
    }
    for i in 0..shnum {
        let sh = shoff + i * shentsize;
        if sh + 64 > blob.len() {
            return None;
        }
        if rd32(sh + 4) != 11 {
            continue; // SHT_DYNSYM
        }
        let sym_off = rd64(sh + 0x18) as usize;
        let sym_size = rd64(sh + 0x20) as usize;
        let link = rd32(sh + 0x28) as usize;
        let str_sh = shoff + link * shentsize;
        if str_sh + 64 > blob.len() {
            return None;
        }
        let str_off = rd64(str_sh + 0x18) as usize;
        let count = sym_size / 24;
        for j in 0..count {
            let s = sym_off + j * 24;
            if s + 24 > blob.len() {
                return None;
            }
            let name_off = str_off + rd32(s) as usize;
            if name_off >= blob.len() {
                continue;
            }
            let end = blob[name_off..]
                .iter()
                .position(|&c| c == 0)
                .map(|p| name_off + p)?;
            if &blob[name_off..end] == name.as_bytes() {
                return Some(rd64(s + 8));
            }
        }
        return None;
    }
    None
}

fn ensure_init() -> bool {
    let mut guard = INFO.lock();
    if guard.is_some() {
        return true;
    }
    // Calibrate TSC frequency against the LAPIC tick count
    // (200 ticks ~= 200 ms by the kernel's own timebase). Interrupts
    // must be ENABLED while waiting: exec runs with IF=0, which
    // masks the LAPIC timer and would freeze TICKS forever.
    let was_enabled = crate::interrupts::interrupts_enabled();
    crate::interrupts::enable_interrupts();
    let ticks0 = crate::time::TICKS.load(Ordering::Relaxed);
    let t0 = rdtsc();
    while crate::time::TICKS.load(Ordering::Relaxed) < ticks0 + 200 {
        core::hint::spin_loop();
    }
    if !was_enabled {
        crate::interrupts::disable_interrupts();
    }
    let t1 = rdtsc();
    let ticks1 = crate::time::TICKS.load(Ordering::Relaxed);
    let dt_tsc = (t1 - t0) as u128;
    let dt_ticks = (ticks1 - ticks0) as u128;
    if dt_ticks == 0 {
        return false;
    }
    let freq_hz = dt_tsc * 1000 / dt_ticks; // ticks are 1 ms by definition here
    if freq_hz == 0 {
        return false;
    }
    let mult = ((1_000_000_000u128 << 32) / freq_hz) as u64;
    if mult == 0 {
        return false;
    }
    // Anchor tsc0 so vDSO monotonic == kernel monotonic right now.
    let mono_now = crate::time::monotonic_nanos(ticks1) as u64;
    let tsc0 = t1.wrapping_sub(((mono_now as u128 * freq_hz) / 1_000_000_000) as u64);

    let mut alloc = crate::memory::LockedFrameAllocator;
    use shared::memory::allocator::FrameAllocator;
    let blob_pages = (VDSO_BLOB.len() + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;
    let blob_phys = match alloc.alloc_pages(blob_pages, PAGE_SIZE) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let vvar_phys = match alloc.alloc_pages(1, PAGE_SIZE) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let hh = shared::boot::boot_info::HHDM_BASE.0;
    unsafe {
        core::ptr::copy_nonoverlapping(
            VDSO_BLOB.as_ptr(),
            (blob_phys.0 + hh) as *mut u8,
            VDSO_BLOB.len(),
        );
        // Zero only the tail past the blob end (NOT the page start!).
        core::ptr::write_bytes(
            ((blob_phys.0 + hh) as *mut u8).add(VDSO_BLOB.len()),
            0,
            blob_pages * PAGE_SIZE as usize - VDSO_BLOB.len(),
        );
        core::ptr::write_bytes((vvar_phys.0 + hh) as *mut u8, 0, PAGE_SIZE as usize);
    }
    let vvar = (vvar_phys.0 + hh) as *mut VVar;
    let rt_now = crate::time::realtime_nanos();
    unsafe {
        (*vvar).seq = 0;
        (*vvar).tsc0 = tsc0;
        (*vvar).mult = mult;
        (*vvar).rt_offset = (rt_now as u64).wrapping_sub(mono_now);
        (*vvar).base_sec = mono_now / 1_000_000_000;
    }
    let clock_off = find_symbol(VDSO_BLOB, "__vdso_clock_gettime").unwrap_or(0);
    *guard = Some(VdsoInfo {
        blob_phys,
        blob_pages,
        vvar_phys,
        vvar,
        tsc0,
        mult,
        clock_gettime_off: clock_off,
    });
    drop(guard);
    READY.store(true, Ordering::Release);
    true
}

fn tsc_mono_ns(info: &VdsoInfo) -> u64 {
    ((rdtsc().wrapping_sub(info.tsc0) as u128 * info.mult as u128) >> 32) as u64
}

/// Per-tick vvar refresh (CPU0 timer path): seqlock around
/// rt_offset/base_sec recompute. Cheap (a few stores per ms).
pub fn tick_update() {
    // LinuxKPI: mirror TICKS into `jiffies` and expire KPI timers
    // (CPU0 per-tick; must precede the READY gate below).
    crate::linuxkpi::timer::tick_update_cpu0();
    if !READY.load(Ordering::Relaxed) {
        return;
    }
    let Some(mut guard) = INFO.try_lock() else { return };
    let Some(info) = guard.as_mut() else { return };
    let mono = tsc_mono_ns(info);
    let rt_off = (crate::time::realtime_nanos() as u64).wrapping_sub(mono);
    unsafe {
        let v = &mut *info.vvar;
        core::ptr::write_volatile(&mut v.seq, core::ptr::read_volatile(&v.seq) + 1);
        compiler_fence();
        core::ptr::write_volatile(&mut v.rt_offset, rt_off);
        core::ptr::write_volatile(&mut v.base_sec, mono / 1_000_000_000);
        compiler_fence();
        core::ptr::write_volatile(&mut v.seq, core::ptr::read_volatile(&v.seq) + 1);
    }
    drop(guard);
}

fn compiler_fence() {
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// (AT_SYSINFO_EHDR, AT_SYSINFO __vdso_clock_gettime addr); zeroes
/// when the vDSO could not be built/mapped (glibc falls back to
/// syscalls on a null EHDR).
pub fn auxv_addrs() -> (u64, u64) {
    let guard = INFO.lock();
    match guard.as_ref() {
        Some(info) if info.clock_gettime_off != 0 => {
            (VDSO_BASE, VDSO_BASE + info.clock_gettime_off)
        }
        _ => (0, 0),
    }
}

/// Map vvar + vdso image into the CURRENT address space. Called from
/// load_elf after segments are mapped, before prepare_user_stack
/// writes the auxv. Returns false (non-fatal) on failure.
pub fn map_into_current_space(
    allocator: &mut impl shared::memory::allocator::FrameAllocator,
) -> bool {
    if !ensure_init() {
        return false;
    }
    let (blob_phys, blob_pages, vvar_phys) = {
        let guard = INFO.lock();
        match guard.as_ref() {
            Some(i) => (i.blob_phys, i.blob_pages, i.vvar_phys),
            None => return false,
        }
    };
    let mut mapper = crate::memory::space::mapper_for(crate::arch::x86_64::cpu::read_cr3());
    let flags = PageTableFlags::PRESENT | PageTableFlags::USER;
    if mapper
        .map_range(
            allocator,
            VirtAddr(VVAR_VA),
            vvar_phys,
            PAGE_SIZE as usize,
            flags,
        )
        .is_err()
    {
        return false;
    }
    if mapper
        .map_range(
            allocator,
            VirtAddr(VDSO_BASE),
            blob_phys,
            blob_pages * PAGE_SIZE as usize,
            flags,
        )
        .is_err()
    {
        return false;
    }
    true
}

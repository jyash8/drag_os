//! Intel HDA as an ALSA PCM backend (`pcm::Backend`).
//!
//! The HDA controller and its codec are brought up by the legacy driver
//! (`drivers/audio.rs::hda`) and published to `GLOBAL_HDA`; this backend
//! gives the ALSA sound core the *same* playback and capture streams instead
//! of a second driver, mirroring what `sound/ac97.rs` does for AC97:
//!
//! - `hw_params` stops the stream descriptor, rewrites the shared BDL page
//!   with one descriptor per ALSA period (IOC on each, so the engine wraps
//!   at CBL and the completion status latches per period), points
//!   SD_BDLPL/PU at the BDL (never at the data ring), programs CBL/LVI and
//!   leaves SD_CTL parked.
//! - `trigger` sets or clears SD_CTL.RUN (register writes only, so the
//!   driver is `nonatomic` and a stop decided in interrupt context can be
//!   issued at once).
//! - `pointer` consumes SD_STS (period completions are acknowledged; FIFO or
//!   descriptor errors wedge the stream) and reads SD_LPIB, the true byte
//!   position -- unlike AC97 there is no need to report descriptor starts.
//! - `hw_free` restores the legacy driver's BDL entries and re-arms its
//!   stream, so /dev/dsp keeps working after an ALSA session.
//!
//! Register waits are bounded in both modes: they park a 5 ms slice between
//! polls when the caller may block (process context, interrupts enabled, no
//! spinlock held) and fall back to the legacy spin budget otherwise (the
//! `pointer`/`sync_stop` paths run under the PCM runtime spinlock, which
//! masks interrupts). A controller that does not answer within the wedge
//! timeout is marked wedged and the next `hw_params` reconfigures it instead
//! of trusting it.
//!
//! Stream completion interrupts are wired through the HDA function's INTx
//! pin -- not through the virtio MSI-X KPI, which is scoped to virtio PCI
//! functions. The PCI line captured by the legacy driver (audio.rs:932-941)
//! is routed by [`route_irq`] to one vector of the generic KPI pool
//! (0x50..=0x57; the IDT trampolines are already installed by
//! interrupts.rs), and [`hda_intx_handler`] acknowledges the controller and
//! wakes parked waits through the lock-free deferred-wake slots. Routing is
//! lazy (first PCM `hw_params`/`start`): the PCI scan that creates this
//! driver runs before `init_and_route_legacy()` masks every IOAPIC entry
//! (main.rs:193). The 5 ms park remains the fallback when the line is
//! unrouted or shared.
//!
//! Playback and capture are two `HdaBackend`s over two distinct stream
//! descriptors (and two distinct BDL pages), so they can be open at the same
//! time.
//!
//! Concurrency: as with AC97, the legacy and ALSA paths drive the same
//! hardware and are not meant to run concurrently (accepted for slice 0).
//! The card is registered from `HdaDriver::init_pci`, before PCI init
//! stores the driver in `GLOBAL_HDA`; the mixer elements resolve the driver
//! lazily at ioctl time.
//!
//! Locking (AGENTS.md §1): the PCM runtime spinlock is held when
//! `pointer()` runs; this backend takes only its own `st` spinlock and does
//! MMIO there. Mixer element access (ctl.rs) takes `GLOBAL_HDA` alone. No
//! path holds both.
//!
//! Mixer surface: the card's element list is built in [`elements`] from the
//! widgets this driver actually bound: master playback volume/switch, the
//! output jack, the HDMI ELD, and per-widget amplifier elements for the DAC
//! (output amp) and ADC (input amp), backed by [`widget_volume`],
//! [`widget_switch`], [`set_widget_volume`] and [`set_widget_switch`]. The
//! pin amps are not listed: registration runs before the driver is
//! published to `GLOBAL_HDA`, so amp capabilities cannot be queried there,
//! and the reference codec's pin has no amp anyway (a dead element on
//! QEMU). Real-hardware pin amps can be added once discovery caches the amp
//! caps (artifacts/ports/HDA-MIXER-IMPL.md §4.2).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use crate::sync::spinlock::SpinLock;
use crate::drivers::audio::hda::{
    BdlEntry, CorbEntry, HdaDriver, RirbEntry, FORMAT_48K_16_2CH, GLOBAL_HDA, REG_SD_BDLPL, REG_SD_BDLPU, REG_SD_CBL,
    REG_SD_CTL, REG_SD_FORMAT, REG_SD_LPIB, REG_SD_LVI, REG_SD_STS, SD_CTL_IOCE, SD_CTL_RUN, SD_CTL_STREAM_RESET,
    SD_CTL_STREAM_TAG_SHIFT, SD_STS_CLEAR,
};
use crate::errno::*;
use super::ctl::{Element, ElementKind};
use super::params::{self, Hw};
use super::pcm::{Backend, Meta, Setup, Substream, Trigger};
use super::{register_card as register_card_in_core, Card, Pcm, CAPTURE, PLAYBACK};

/// Bounded spin budget for stream-descriptor transitions when the caller
/// cannot park (interrupt context, or a spinlock held: spinlocks mask IF).
/// A wedged controller must not hang a core with interrupts disabled.
const REGISTER_TIMEOUT_SPINS: u32 = 10_000;
/// Wedge timeout for the parked form of the same waits. A RUN-bit clear or
/// an SRST handshake is microseconds on working hardware; 100 ms bounds a
/// dead controller without stranding the caller (the park itself is 5 ms
/// slices, so this is ~20 slices).
const WEDGE_TIMEOUT_NS: u64 = 100_000_000;
/// Buffer Descriptor List entry flag: interrupt-on-completion (HDA spec
/// §3.6.2). With one IOC descriptor per period the engine raises the stream
/// interrupt once per period; the INTx handler acknowledges SD_STS and
/// `pointer` still consumes any status bit the handler did not take.
const BDL_FLAG_IOC: u32 = 1 << 0;
/// Stream status bits (HDA spec §3.3.37): buffer completion, FIFO error,
/// descriptor error. Write-1-to-clear.
const SD_STS_BCIS: u8 = 1 << 2;
const SD_STS_FIFOE: u8 = 1 << 3;
const SD_STS_DESE: u8 = 1 << 4;
/// Controller interrupt registers (HDA spec §3.3.12-13): INTCTL enables,
/// INTSTS reports. The bit layout follows Linux's hda_controller.h: bit 31
/// controller interrupt enable, bit 30 global interrupt enable, bits 29:0
/// one stream-interrupt enable per stream descriptor.
const REG_INTCTL: u16 = 0x20;
const REG_INTSTS: u16 = 0x24;
const INTCTL_CTRL_EN: u32 = 1 << 31;
const INTCTL_GLOBAL_EN: u32 = 1 << 30;
/// SD_CTL interrupt enables beyond IOCE (HDA spec §3.3.32): FIFO error and
/// descriptor error.
const SD_CTL_FEIE: u32 = 1 << 3;
const SD_CTL_DEIE: u32 = 1 << 4;
const PERIOD_BYTES_MIN: u32 = 512;
const PERIOD_BYTES_MAX: u32 = 16 * 1024;
/// The legacy playback stream's cyclic buffer is 32 x 2048 bytes.
const BUFFER_BYTES_MAX: u32 = 64 * 1024;
/// One BDL entry per period, and the legacy driver's BDL page holds 32.
const PERIODS_MAX: u32 = 32;

struct HdaPcmState {
    /// Hardware BDL entries in use: one per ALSA period.
    periods: usize,
    buffer_bytes: usize,
    configured: bool,
    /// Stream-status errors (FIFO/descriptor error) seen since the last
    /// successful setup. A wedged engine is not silently reused.
    errors: u32,
}

impl HdaPcmState {
    const fn new() -> Self {
        Self { periods: 0, buffer_bytes: 0, configured: false, errors: 0 }
    }
}

/// True when the caller may block: process context (a current thread) with
/// interrupts enabled. Spinlocks mask IF while held, so a caller holding one
/// -- the PCM runtime lock in `pointer`/`sync_stop`, or `GLOBAL_HDA` -- can
/// never park. This is the predicate the sleeping `Mutex` uses too
/// (`arch/sync/spinlock.rs`).
fn may_park() -> bool {
    crate::interrupts::interrupts_enabled() && crate::tasks::current_thread().is_some()
}

/// One step of a bounded register wait: parks a 5 ms slice when the caller
/// may block, spins otherwise. Returns false when the wait budget is spent
/// (the ns deadline in park mode, the spin budget in spin mode).
///
/// `waiter` is this stream's deferred-wake slot. While parked, the HDA INTx
/// handler deposits the tid there and the idle service resumes the thread as
/// soon as the controller reports a completion -- the park's own deadline
/// still bounds the wait when the line is unrouted, shared, or the wake is
/// lost, so this is a latency optimization, never the liveness source.
fn wait_step(deadline_ns: u64, spins: &mut u32, waiter: &'static AtomicU64) -> bool {
    if may_park() {
        if super::now_ns() >= deadline_ns {
            return false;
        }
        let _slot = crate::tasks::WaiterSlotGuard::publish(waiter);
        super::wait::park_slice(Some(deadline_ns));
        true
    } else {
        if *spins >= REGISTER_TIMEOUT_SPINS {
            return false;
        }
        *spins += 1;
        core::hint::spin_loop();
        true
    }
}

pub struct HdaBackend {
    /// Kernel virtual address of the stream descriptor (BAR0 mapping).
    sd: u64,
    stream: u8,
    /// true for the input stream (capture), false for playback.
    capture: bool,
    /// The BDL page shared with the legacy driver (kernel virtual + phys).
    bdl: usize,
    bdl_phys: u64,
    /// Legacy driver facts restored by `hw_free`.
    legacy_buffers_phys: u64,
    legacy_cbl: usize,
    legacy_buf_count: usize,
    tag: u32,
    st: SpinLock<HdaPcmState>,
    /// A stream-descriptor transition timed out or the engine reported a
    /// FIFO/descriptor error: the next hw_params must reconfigure it.
    wedged: AtomicBool,
}

impl HdaBackend {
    /// Bind to one of the legacy driver's streams. `capture` selects which
    /// descriptor and BDL page are used, so the playback and capture
    /// backends never touch each other's DMA state.
    fn new(drv: &HdaDriver, sd: u64, stream: u8, capture: bool) -> HdaBackend {
        let s = if capture { &drv.capture } else { &drv.playback };
        HdaBackend {
            sd,
            stream,
            capture,
            bdl: s.bdl,
            bdl_phys: s.bdl_phys,
            legacy_buffers_phys: s.buffers_phys,
            legacy_cbl: s.cbl,
            legacy_buf_count: s.buf_count,
            tag: stream as u32 + 1,
            st: SpinLock::new(HdaPcmState::new()),
            wedged: AtomicBool::new(false),
        }
    }

    fn read32(&self, off: u16) -> u32 {
        // SAFETY: `sd` is the live HDA stream-descriptor MMIO mapping and
        // `off` is a 4-byte-aligned 32-bit register inside it; volatile
        // keeps the device access from being cached or elided.
        unsafe { ((self.sd + off as u64) as *const u32).read_volatile() }
    }

    fn read8(&self, off: u16) -> u8 {
        // SAFETY: as `read32`; SD_STS is an 8-bit register.
        unsafe { ((self.sd + off as u64) as *const u8).read_volatile() }
    }

    fn write32(&self, off: u16, value: u32) {
        // SAFETY: as `read32`; the register is writable by design.
        unsafe { ((self.sd + off as u64) as *mut u32).write_volatile(value) }
    }

    fn write8(&self, off: u16, value: u8) {
        // SAFETY: as `read32`; SD_LVI and SD_STS are 8-bit registers.
        unsafe { ((self.sd + off as u64) as *mut u8).write_volatile(value) }
    }

    fn write16(&self, off: u16, value: u16) {
        // SAFETY: as `read32`; SD_FORMAT and SD_LVI are 16-bit registers.
        unsafe { ((self.sd + off as u64) as *mut u16).write_volatile(value) }
    }

    /// Record a wedged stream and report it. Always returns false so call
    /// sites read `return self.wedge(...)`.
    fn wedge(&self, why: &str) -> bool {
        self.wedged.store(true, Ordering::Release);
        crate::println!(
            "[snd-hda] {} stream {} {} (wedged)",
            if self.capture { "capture" } else { "playback" },
            self.stream,
            why
        );
        false
    }

    /// This stream's deferred-wake slot (index 0 playback, 1 capture).
    fn waiter_slot(&self) -> &'static AtomicU64 {
        &HDA_WAITER_TID[if self.capture { 1 } else { 0 }]
    }

    /// Stop the stream and wait (bounded) until the RUN bit reads back 0.
    /// Parks between polls when the caller may block (process context, no
    /// spinlock held); spins with the legacy budget otherwise. A timeout
    /// marks the stream wedged so the next setup reconfigures it instead of
    /// trusting it.
    fn stop(&self) -> bool {
        self.write32(REG_SD_CTL, self.tag << SD_CTL_STREAM_TAG_SHIFT);
        let deadline = super::now_ns().saturating_add(WEDGE_TIMEOUT_NS);
        let waiter = self.waiter_slot();
        let mut spins = 0u32;
        loop {
            if self.read32(REG_SD_CTL) & SD_CTL_RUN == 0 {
                return true;
            }
            if !wait_step(deadline, &mut spins, waiter) {
                return self.wedge("did not stop");
            }
        }
    }

    fn start(&self) {
        // IOCE raises BCIS once per IOC descriptor (one per ALSA period);
        // the error enables let the INTx handler latch FIFO/descriptor
        // errors for `pointer` even though it clears the W1C status bits.
        self.write32(
            REG_SD_CTL,
            (self.tag << SD_CTL_STREAM_TAG_SHIFT)
                | SD_CTL_RUN
                | SD_CTL_IOCE
                | SD_CTL_FEIE
                | SD_CTL_DEIE,
        );
    }

    /// Stream reset protocol (HDA spec §3.3.35): SRST set, read back 1,
    /// clear, read back 0. Resets the stream's link position counter, so a
    /// fresh CBL/BDL starts from LPIB 0 instead of the legacy stream's
    /// leftover position. Bounded like `stop`; a clean handshake clears the
    /// wedged flag (a responsive controller is usable again).
    fn reset(&self) -> bool {
        let deadline = super::now_ns().saturating_add(WEDGE_TIMEOUT_NS);
        let waiter = self.waiter_slot();
        let mut spins = 0u32;
        self.write32(REG_SD_CTL, SD_CTL_STREAM_RESET);
        loop {
            if self.read32(REG_SD_CTL) & SD_CTL_STREAM_RESET != 0 {
                break;
            }
            if !wait_step(deadline, &mut spins, waiter) {
                return self.wedge("reset timed out (set)");
            }
        }
        self.write32(REG_SD_CTL, 0);
        loop {
            if self.read32(REG_SD_CTL) & SD_CTL_STREAM_RESET == 0 {
                self.wedged.store(false, Ordering::Release);
                return true;
            }
            if !wait_step(deadline, &mut spins, waiter) {
                return self.wedge("reset timed out (clear)");
            }
        }
    }

    /// Re-describe the legacy driver's cyclic buffer in the shared BDL and
    /// re-arm its stream (the state `HdaDriver::init_pci` left behind).
    fn restore_legacy(&self) {
        // SAFETY: `bdl` is the page-sized DMA ring allocated by the legacy
        // driver and `legacy_buf_count <= BDL_ENTRIES` (32) entries of 16
        // bytes fit in it; the fields are plain memory writes.
        unsafe {
            for i in 0..self.legacy_buf_count {
                let entry = (self.bdl as *mut BdlEntry).add(i);
                let addr = self.legacy_buffers_phys + i as u64 * 2048;
                (*entry).addr_lo = addr as u32;
                (*entry).addr_hi = (addr >> 32) as u32;
                (*entry).len = 2048;
                (*entry).flags = 0;
            }
        }
        self.write32(REG_SD_BDLPL, self.bdl_phys as u32);
        self.write32(REG_SD_BDLPU, (self.bdl_phys >> 32) as u32);
        self.write32(REG_SD_CBL, self.legacy_cbl as u32);
        self.write16(REG_SD_LVI, self.legacy_buf_count.saturating_sub(1) as u16);
        self.reset();
        self.start();
    }
}

impl Backend for HdaBackend {
    fn hw(&self) -> Hw {
        Hw {
            info: params::INFO_INTERLEAVED | params::INFO_PAUSE | params::INFO_NO_REWINDS,
            formats: 1u64 << params::FORMAT_S16_LE,
            subformats: 1,
            // KNOWN_RATES[7] == 48000; the stream format is fixed.
            rates: 1 << 7,
            rate_min: 48000,
            rate_max: 48000,
            channels_min: 2,
            channels_max: 2,
            buffer_bytes_max: BUFFER_BYTES_MAX,
            period_bytes_min: PERIOD_BYTES_MIN,
            period_bytes_max: PERIOD_BYTES_MAX,
            periods_min: 2,
            periods_max: PERIODS_MAX,
            fifo_size: 0,
        }
    }

    fn buffer_bytes_max(&self) -> u32 {
        BUFFER_BYTES_MAX
    }

    fn nonatomic(&self) -> bool {
        // trigger writes SD_CTL and waits for RUN to clear. In interrupt
        // context (or under a spinlock) that wait spins on the bounded
        // budget; only process context parks, so a stop decided in
        // interrupt context is still safe to issue at once.
        false
    }

    fn hw_params(&self, s: &Setup) -> KResult<()> {
        if s.format != params::FORMAT_S16_LE || s.channels != 2 || s.rate != 48000 {
            return Err(EINVAL);
        }
        if s.frame_bytes != 4 {
            return Err(EINVAL);
        }
        if s.periods == 0
            || s.periods > PERIODS_MAX
            || s.period_bytes == 0
            || s.period_bytes * s.periods as usize != s.buffer_bytes
        {
            return Err(EINVAL);
        }
        if s.buffer_bytes > BUFFER_BYTES_MAX as usize {
            return Err(EINVAL);
        }
        // The HDA engine requires 128-byte-aligned buffer addresses and
        // lengths (Linux's hda-pcm constrains BUFFER_BYTES and
        // PERIOD_BYTES to step 128 for the same reason). The ring base is
        // page aligned and every descriptor starts at a period boundary, so
        // checking the period size covers every BDL entry address too.
        if s.buffer_bytes % 128 != 0 || s.period_bytes % 128 != 0 {
            return Err(EINVAL);
        }
        // Arm the stream-completion INTx line on first use: the IOAPIC is
        // only live after boot (see the INTx section). Failure keeps the
        // bounded poll fallback, never fails the setup.
        let _ = route_irq();
        self.stop();
        if !self.reset() {
            return Err(EIO);
        }
        let ring_pa = s.ring.pa();
        // One BDL entry per ALSA period, each exactly `period_bytes` long
        // with IOC set. The entries tile the ring exactly (validated above),
        // so the engine wraps at CBL after LVI+1 descriptors and the
        // descriptor-completion status latches once per period.
        // SAFETY: `bdl` is the page-sized DMA ring allocated by the legacy
        // driver; `s.periods <= PERIODS_MAX == 32` entries of 16 bytes fit
        // in it, and entry i points at `ring_pa + i * period_bytes`, inside
        // the `buffer_bytes` ring (periods * period_bytes == buffer_bytes).
        unsafe {
            for i in 0..s.periods as usize {
                let entry = (self.bdl as *mut BdlEntry).add(i);
                let addr = ring_pa + (i * s.period_bytes) as u64;
                (*entry).addr_lo = addr as u32;
                (*entry).addr_hi = (addr >> 32) as u32;
                (*entry).len = s.period_bytes as u32;
                (*entry).flags = BDL_FLAG_IOC;
            }
        }
        // SD_BDLPL/PU name the descriptor list, never the data ring.
        self.write32(REG_SD_BDLPL, self.bdl_phys as u32);
        self.write32(REG_SD_BDLPU, (self.bdl_phys >> 32) as u32);
        self.write32(REG_SD_CBL, s.buffer_bytes as u32);
        self.write16(REG_SD_LVI, (s.periods - 1) as u16);
        self.write16(REG_SD_FORMAT, FORMAT_48K_16_2CH);
        // Drop any error the INTx handler latched from the previous owner of
        // this shared descriptor (the legacy /dev/dsp stream): a fresh setup
        // must not inherit a wedge.
        HDA_STREAM_ERRORS[if self.capture { 1 } else { 0 }].store(0, Ordering::Release);
        let mut st = self.st.lock();
        st.periods = s.periods as usize;
        st.buffer_bytes = s.buffer_bytes;
        st.errors = 0;
        st.configured = true;
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        let _ = self.stop();
        self.restore_legacy();
        *self.st.lock() = HdaPcmState::new();
        Ok(())
    }

    fn prepare(&self) -> KResult<()> {
        self.stop();
        // Reset the link position so the core's fresh hw_ptr=0 agrees with
        // LPIB; without it a stale position reads as a backwards jump.
        if !self.reset() {
            return Err(EIO);
        }
        // Write-1-to-clear the stream status bits (buffer completion, FIFO
        // and descriptor error) so stale completions do not poison the next
        // run.
        self.write8(REG_SD_STS, SD_STS_CLEAR);
        let st = self.st.lock();
        if st.configured {
            // A stream reset may drop the descriptor registers: restore the
            // full description of the PCM ring before the next RUN.
            self.write32(REG_SD_BDLPL, self.bdl_phys as u32);
            self.write32(REG_SD_BDLPU, (self.bdl_phys >> 32) as u32);
            self.write32(REG_SD_CBL, st.buffer_bytes as u32);
            self.write16(REG_SD_LVI, (st.periods - 1) as u16);
            self.write16(REG_SD_FORMAT, FORMAT_48K_16_2CH);
        }
        Ok(())
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => {
                if self.wedged.load(Ordering::Acquire) {
                    return Err(EIO);
                }
                // Idempotent; covers a start that skipped hw_params (resume).
                let _ = route_irq();
                self.start();
                Ok(())
            }
            Trigger::Stop | Trigger::PausePush => {
                if self.stop() { Ok(()) } else { Err(EIO) }
            }
        }
    }

    fn sync_stop(&self) {
        // `Substream::open`/`release` call this even without a setup; only a
        // configured stream belongs to us. Stopping unconditionally would
        // park the legacy /dev/dsp stream on a bare open/close. Bind the
        // flag before branching (AGENTS §16.12: the scrutinee guard would
        // otherwise live across `stop`).
        let configured = self.st.lock().configured;
        if configured {
            // `stop` waits bounded, parked when this context may block.
            let _ = self.stop();
        }
    }

    fn pointer(&self) -> usize {
        let mut st = self.st.lock();
        if !st.configured || st.buffer_bytes == 0 {
            return 0;
        }
        // Consume the stream status: one buffer-completion bit per period
        // (every BDL entry carries IOC) is acknowledged so the next period
        // can latch, and a FIFO/descriptor error marks the stream wedged --
        // the engine has stopped, so the core's bounded transfer wait fails
        // with EIO instead of pretending the position keeps moving.
        let sts = self.read8(REG_SD_STS);
        let clear = SD_STS_BCIS | SD_STS_FIFOE | SD_STS_DESE;
        if sts & clear != 0 {
            self.write8(REG_SD_STS, sts & clear);
        }
        // Error bits the INTx handler consumed before this read: it must
        // clear the W1C status to deassert the level line, so it latches
        // them here instead.
        let slot = if self.capture { 1 } else { 0 };
        let latched = HDA_STREAM_ERRORS[slot].swap(0, Ordering::AcqRel) as u8;
        let errors = (sts | latched) & (SD_STS_FIFOE | SD_STS_DESE);
        if errors != 0 {
            st.errors += 1;
            if st.errors == 1 {
                self.wedged.store(true, Ordering::Release);
                crate::println!(
                    "[snd-hda] {} stream {} status error {:#04x} (wedged)",
                    if self.capture { "capture" } else { "playback" },
                    self.stream,
                    errors
                );
            }
        }
        // LPIB bit 31 is a FIFO-wrap flag on some controllers; the low 31
        // bits are the byte position (HDA spec §3.3.41).
        (self.read32(REG_SD_LPIB) as usize & 0x7FFF_FFFF) % st.buffer_bytes
    }
}

// ---- Codec widget amplifier access ---------------------------------------
//
// ctl.rs backs every mixer element through an `ElementKind` arm, and the HDA
// kinds it has are master-only (ctl.rs:153-159). Per-widget volume/switch
// elements (capture volume/switch on the ADC, separate DAC and pin amps) need
// two halves: a generic kind carrying the widget id, amp direction and amp
// index, and a driver-side accessor that reads/writes that widget's
// amplifier. ctl.rs is outside this module's ownership, so only the accessor
// half lives here; the exact kind variants are specified in
// artifacts/ports/HDA-MIXER-IMPL.md.
//
// The verbs ride the same CORB/RIRB rings the legacy driver owns: the ring
// pointers and the selected codec address are public fields of HdaDriver
// (audio.rs:851-891), and `codec_verb` mirrors its private
// `send_verb`/`wait_response` (audio.rs:1318-1389) -- the hardware write
// pointer is the source of truth, the RIRB read pointer advances before the
// entry is read, unsolicited responses are discarded, and RIRBSTS is
// write-1-cleared so the response counter keeps the CORB flowing.
// GLOBAL_HDA is held across the whole round-trip, exactly as for every other
// codec access (AGENTS.md §1). The duplication is temporary: the clean fix is
// making the driver's verb helper public, which this module cannot do.

/// Controller registers the verb engine mirrors. They are private in
/// audio.rs; the values are the HDA spec §3.3.21/23/26 offsets.
const REG_CORBWP: u16 = 0x48;
const REG_RIRBWP: u16 = 0x58;
const REG_RIRBSTS: u16 = 0x5D;
/// RIRBSTS bits write-1-cleared after every response (audio.rs:1372-1376).
const RIRBSTS_IRQ: u8 = 1 << 0;
const RIRBSTS_OVERRUN: u8 = 1 << 2;
/// CORB/RIRB entry counts: both rings are one page of 256 8-byte entries.
const CORB_ENTRIES: usize = 256;
const RIRB_ENTRIES: usize = 256;
/// One verb round-trip budget; audio.rs uses the same order of magnitude
/// (`COMMAND_TIMEOUT_SPINS`, audio.rs:708).
const VERB_TIMEOUT_SPINS: u32 = 1_000_000;
/// GET/SET_AMP_GAIN_MUTE (HDA spec §7.3.4.10-11).
const VERB_SET_AMP_GAIN_MUTE: u16 = 0x300;
const VERB_GET_AMP_GAIN_MUTE: u16 = 0xB00;
const VERB_GET_PARAMETER: u16 = 0xF00;
const VERB_SET_POWER_STATE: u16 = 0x705;
/// Amp capability parameters (HDA spec §7.3.4.7-8).
const PARAM_AMP_CAPS_INPUT: u8 = 0x0A;
const PARAM_AMP_CAPS_OUTPUT: u8 = 0x0B;
/// Amp payload bits, matching the driver's AMP_* constants (audio.rs:684-690)
/// and QEMU's intel-hda-defs.h: direction, channel select, amp index at
/// bits 11:8, mute at bit 7 and the gain field at bits 6:0.
const AMP_OUTPUT: u16 = 1 << 15;
const AMP_INPUT: u16 = 1 << 14;
const AMP_LEFT: u16 = 1 << 13;
const AMP_RIGHT: u16 = 1 << 12;
const AMP_INDEX_SHIFT: u16 = 8;
const AMP_MUTE: u16 = 1 << 7;
const AMP_GAIN_MASK: u16 = 0x7F;

fn ctl_read16(base: u64, off: u16) -> u16 {
    // SAFETY: `base` is `HdaDriver::mmio_virt`, the live BAR0 mapping, and
    // `off` is a 2-byte-aligned 16-bit controller register inside it;
    // volatile keeps the device access from being cached or elided.
    unsafe { ((base + off as u64) as *const u16).read_volatile() }
}

fn ctl_read8(base: u64, off: u16) -> u8 {
    // SAFETY: `base` is `HdaDriver::mmio_virt` (or a stream descriptor
    // inside it), the live BAR0 mapping, and `off` is an 8-bit register
    // inside it; volatile keeps the device access from being cached.
    unsafe { ((base + off as u64) as *const u8).read_volatile() }
}

fn ctl_read32(base: u64, off: u16) -> u32 {
    // SAFETY: as `ctl_read8`; INTSTS/INTCTL are 32-bit controller
    // registers at 4-byte-aligned offsets.
    unsafe { ((base + off as u64) as *const u32).read_volatile() }
}

fn ctl_write16(base: u64, off: u16, value: u16) {
    // SAFETY: as `ctl_read16`; the register is writable by design.
    unsafe { ((base + off as u64) as *mut u16).write_volatile(value) }
}

fn ctl_write32(base: u64, off: u16, value: u32) {
    // SAFETY: as `ctl_read32`; the register is writable by design.
    unsafe { ((base + off as u64) as *mut u32).write_volatile(value) }
}

fn ctl_write8(base: u64, off: u16, value: u8) {
    // SAFETY: as `ctl_read16`; RIRBSTS is an 8-bit register.
    unsafe { ((base + off as u64) as *mut u8).write_volatile(value) }
}

// ---- Stream-completion INTx ---------------------------------------------
//
// The HDA function is an INTx device: its PCI interrupt pin is delivered
// through the IOAPIC. The MSI-X KPI in linuxkpi/virtio.rs is a virtio
// transport KPI and does not apply. The generic half of the KPI does: the
// pool 0x50..=0x57 already has IDT trampolines (interrupts.rs installs them
// via `install_kpi_irq_hooks`) and `request_irq`/`dispatch_irq` accept any
// device. So the route is
//
//   PCI line (config 0x3C, captured by audio.rs into HdaDriver::pci_irq)
//     -> IOAPIC redirection entry
//     -> one KPI pool vector -> IDT trampoline
//     -> dispatch_irq -> hda_intx_handler
//
// Timing: HDA is probed inside the PCI scan (lib.rs:295), before the IOAPIC
// is initialized and before `init_and_route_legacy()` masks every
// redirection entry (main.rs:193; ioapic.rs:256-259). A route installed at
// HDA init would be masked a moment later, so the route is installed lazily
// on first PCM use -- process context, after boot. `route_irq` is public so
// a boot-time hook after main.rs:193 can arm it earlier (the legacy
// /dev/dsp stream then benefits too); see artifacts/ports/HDA-IRQ-IMPL.md.

/// Controller BAR0 mapping, published at card registration so the handler
/// never takes `GLOBAL_HDA` (a spinlock the interrupted context may hold).
static HDA_MMIO_BASE: AtomicU64 = AtomicU64::new(0);
/// Stream-descriptor MMIO bases, [playback, capture].
static HDA_SD_BASE: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
/// Global stream indices = INTCTL/INTSTS bit positions, [playback, capture].
static HDA_STREAM_INDEX: [AtomicU32; 2] =
    [AtomicU32::new(u32::MAX), AtomicU32::new(u32::MAX)];
/// PCI INTx GSI (config 0x3C), or u32::MAX when the scan reported no line.
static HDA_INTX_GSI: AtomicU32 = AtomicU32::new(u32::MAX);
/// KPI pool vector the line is routed to (0 = not routed).
static HDA_INTX_VECTOR: AtomicU32 = AtomicU32::new(0);
static HDA_INTX_ROUTED: AtomicBool = AtomicBool::new(false);
/// Serializes the one-time route.
static HDA_IRQ_LOCK: SpinLock<()> = SpinLock::named("HDA_IRQ", ());
/// Registration cookie for `request_irq` (opaque, never dereferenced).
static HDA_IRQ_DEV_ID: u8 = 0;
/// Error bits (SD_STS FIFOE/DESE) the handler consumed: it must clear the
/// W1C status to deassert the level line, so `pointer` reads them here.
static HDA_STREAM_ERRORS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
/// Tids of threads parked in `wait_step`, [playback, capture]
/// (`WaiterSlotGuard`). The handler deposits them in the deferred-wake slots
/// so the idle service resumes the park without waiting out its 5 ms slice.
static HDA_WAITER_TID: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Publish the controller/stream identity the INTx handler needs. Called from
/// `register_card` with the freshly programmed driver, before it is stored in
/// `GLOBAL_HDA`.
fn hda_irq_identity(drv: &HdaDriver) {
    HDA_MMIO_BASE.store(drv.mmio_virt, Ordering::Relaxed);
    for (slot, stream) in [drv.out_stream, drv.in_stream].iter().enumerate() {
        if let Some(index) = *stream {
            if let Some(base) = drv.stream_base(index) {
                HDA_SD_BASE[slot].store(base, Ordering::Relaxed);
                HDA_STREAM_INDEX[slot].store(index as u32, Ordering::Relaxed);
            }
        }
    }
    // Same validity rule as the virtio INTx capture: pin 0 means the
    // function has no interrupt, 0xFF is the "not assigned" line.
    let gsi = if drv.pci_irq_pin != 0 && drv.pci_irq != 0 && drv.pci_irq != 0xFF {
        drv.pci_irq as u32
    } else {
        u32::MAX
    };
    HDA_INTX_GSI.store(gsi, Ordering::Relaxed);
}

/// INTx handler for the HDA function: acknowledge every status bit the
/// controller raised (SD_STS per stream is W1C, RIRBSTS is W1C, INTSTS is
/// W1C on controllers that latch it), latch stream errors for `pointer`, and
/// hand parked waiters to the deferred-wake service.
///
/// Runs in interrupt-gate context (IF=0) from the KPI trampoline, which has
/// already done the swapgs bracket and sends the LAPIC EOI after this
/// returns. It takes no spinlock: `GLOBAL_HDA` may be held by the interrupted
/// context (a codec verb), and the deferred-wake slots are lock-free by
/// design (AGENTS.md §1 COM1 deferred-wake discipline).
extern "C" fn hda_intx_handler(_irq: c_int, _dev_id: *mut c_void) -> c_int {
    let mmio = HDA_MMIO_BASE.load(Ordering::Relaxed);
    if mmio == 0 {
        return crate::linuxkpi::irq::IRQ_NONE;
    }
    let intsts = ctl_read32(mmio, REG_INTSTS);
    let rirbsts = ctl_read8(mmio, REG_RIRBSTS);
    let mut ack = intsts;
    for slot in 0..2 {
        let sd = HDA_SD_BASE[slot].load(Ordering::Relaxed);
        let index = HDA_STREAM_INDEX[slot].load(Ordering::Relaxed);
        if sd == 0 || index >= 30 || intsts & (1 << index) == 0 {
            continue;
        }
        let sts = ctl_read8(sd, REG_SD_STS);
        let clear = SD_STS_BCIS | SD_STS_FIFOE | SD_STS_DESE;
        if sts & clear != 0 {
            ctl_write8(sd, REG_SD_STS, sts & clear);
        }
        let errors = sts & (SD_STS_FIFOE | SD_STS_DESE);
        if errors != 0 {
            HDA_STREAM_ERRORS[slot].fetch_or(errors as u32, Ordering::Relaxed);
        }
    }
    if rirbsts & (RIRBSTS_IRQ | RIRBSTS_OVERRUN) != 0 {
        ctl_write8(mmio, REG_RIRBSTS, rirbsts & (RIRBSTS_IRQ | RIRBSTS_OVERRUN));
        ack |= 1 << 31;
    }
    if ack == 0 {
        return crate::linuxkpi::irq::IRQ_NONE;
    }
    // W1C on controllers that latch INTSTS (QEMU's included); read-only on
    // those that derive it from the sources, where the write is ignored and
    // the cleared SD_STS/RIRBSTS bits deassert the line.
    ctl_write32(mmio, REG_INTSTS, ack);
    for slot in &HDA_WAITER_TID {
        let tid = slot.load(Ordering::Relaxed);
        if tid != 0 {
            crate::tasks::request_deferred_wake(tid);
        }
    }
    crate::linuxkpi::irq::IRQ_HANDLED
}

/// Route the HDA function's INTx line to a free KPI pool vector and arm
/// stream interrupts. Idempotent; process context only (it takes spinlocks
/// and programs the IOAPIC). Returns true once the line is routed.
///
/// Called lazily from the PCM paths because HDA init runs before the IOAPIC
/// exists (see the section comment); a boot-time caller after
/// `init_and_route_legacy()` may call it directly.
pub fn route_irq() -> bool {
    if HDA_INTX_ROUTED.load(Ordering::Acquire) {
        return true;
    }
    // The IOAPIC is mapped by main.rs's init; calling this again is a cheap
    // idempotent check, and on a machine without one it fails cleanly rather
    // than faulting on the unmapped MMIO window.
    if !crate::arch::x86_64::ioapic::init_ioapic() {
        return false;
    }
    let _guard = HDA_IRQ_LOCK.lock();
    if HDA_INTX_ROUTED.load(Ordering::Acquire) {
        return true;
    }
    let gsi = HDA_INTX_GSI.load(Ordering::Relaxed);
    let mmio = HDA_MMIO_BASE.load(Ordering::Relaxed);
    if gsi == u32::MAX || mmio == 0 {
        return false;
    }
    let maxr = crate::arch::x86_64::ioapic::ioapic_max_redirection_entries();
    if gsi >= maxr {
        crate::dprintln!("[hda-intx] gsi={} out of range (maxr={})", gsi, maxr);
        return false;
    }
    // Never steal a live INTx line from another device: PCI interrupt pins
    // are shared, and reprogramming an entry another driver already owns
    // would leave that device's level line unacknowledged (interrupt
    // storm). init_and_route_legacy leaves non-legacy entries masked, so an
    // unmasked foreign vector here means a real owner. Poll-only instead.
    let current = crate::arch::x86_64::ioapic::ioapic_get_redirection(gsi as u8);
    if !current.masked && current.vector != 0 {
        crate::dprintln!(
            "[hda-intx] gsi={} already routed to vec={:#x}; poll only",
            gsi,
            current.vector
        );
        return false;
    }
    let Some(vector) = crate::linuxkpi::irq::alloc_irq_vector() else {
        crate::dprintln!("[hda-intx] no free KPI vector");
        return false;
    };
    let dev_id = core::ptr::addr_of!(HDA_IRQ_DEV_ID) as *mut c_void;
    let rc = crate::linuxkpi::irq::request_irq(
        vector,
        Some(hda_intx_handler),
        0,
        b"hda\0".as_ptr() as *const core::ffi::c_char,
        dev_id,
    );
    if rc != 0 {
        crate::linuxkpi::irq::free_irq_vector(vector);
        crate::dprintln!("[hda-intx] request_irq vec={:#x} rc={}", vector, rc);
        return false;
    }
    // Clear stale status before unmasking: a leftover SD_STS/RIRBSTS bit
    // would re-assert the level-triggered line immediately.
    ctl_write8(mmio, REG_RIRBSTS, RIRBSTS_IRQ | RIRBSTS_OVERRUN);
    let mut intctl = INTCTL_CTRL_EN | INTCTL_GLOBAL_EN;
    for slot in 0..2 {
        let sd = HDA_SD_BASE[slot].load(Ordering::Relaxed);
        let index = HDA_STREAM_INDEX[slot].load(Ordering::Relaxed);
        if sd == 0 || index >= 30 {
            continue;
        }
        let sts = ctl_read8(sd, REG_SD_STS);
        let clear = SD_STS_BCIS | SD_STS_FIFOE | SD_STS_DESE;
        if sts & clear != 0 {
            ctl_write8(sd, REG_SD_STS, sts & clear);
        }
        intctl |= 1 << index;
    }
    ctl_write32(mmio, REG_INTCTL, intctl);
    let dest = crate::arch::x86_64::apic::lapic_id() as u8;
    let entry = crate::arch::x86_64::ioapic::RedirectionEntry {
        vector: vector as u8,
        delivery_mode: crate::arch::x86_64::ioapic::DeliveryMode::Fixed,
        dest_mode: crate::arch::x86_64::ioapic::DestinationMode::Physical,
        polarity: crate::arch::x86_64::ioapic::Polarity::ActiveLow,
        trigger_mode: crate::arch::x86_64::ioapic::TriggerMode::Level,
        masked: false,
        destination: dest,
    };
    crate::arch::x86_64::ioapic::ioapic_set_redirection(gsi as u8, entry);
    let back = crate::arch::x86_64::ioapic::ioapic_get_redirection(gsi as u8);
    if back.vector != vector as u8 || back.masked {
        <crate::arch::Current as crate::arch::Arch>::irq_mask(gsi);
        ctl_write32(mmio, REG_INTCTL, 0);
        crate::linuxkpi::irq::free_irq(vector, dev_id);
        crate::linuxkpi::irq::free_irq_vector(vector);
        crate::dprintln!("[hda-intx] route verify failed gsi={} ({:?})", gsi, back);
        return false;
    }
    HDA_INTX_VECTOR.store(vector, Ordering::Release);
    HDA_INTX_ROUTED.store(true, Ordering::Release);
    crate::dprintln!("[hda-intx] routed gsi={} vec={:#x}", gsi, vector);
    true
}

/// One codec verb round-trip over the shared CORB/RIRB. The caller holds
/// `GLOBAL_HDA`, which serialises this against the legacy driver's verbs.
fn codec_verb(drv: &mut HdaDriver, nid: u8, verb: u16, payload: u16) -> Option<u32> {
    let base = drv.mmio_virt;
    let command = ((drv.cad as u32) << 28)
        | ((nid as u32) << 20)
        | ((verb as u32) << 8)
        | payload as u32;
    // The controller's write pointer is the source of truth (a reset may have
    // moved it); the controller consumes `read pointer + 1`, so the entry is
    // written after incrementing -- exactly audio.rs:1330-1345.
    let hw_wp = ctl_read16(base, REG_CORBWP) as usize % CORB_ENTRIES;
    let wp = (hw_wp + 1) % CORB_ENTRIES;
    // SAFETY: `drv.corb` is the page-sized DMA ring allocated by
    // `HdaDriver::init_pci` and `wp < CORB_ENTRIES`, so the entry is in
    // bounds and 8-byte aligned (CorbEntry is two u32s).
    unsafe {
        let entry = (drv.corb as *mut CorbEntry).add(wp);
        (*entry).dword0 = command;
        (*entry).dword1 = 0;
    }
    ctl_write16(base, REG_CORBWP, wp as u16);
    drv.corb_wp = wp;

    for _ in 0..VERB_TIMEOUT_SPINS {
        let hw_rp = (ctl_read16(base, REG_RIRBWP) & 0xFF) as usize;
        if hw_rp != drv.rirb_wp {
            drv.rirb_wp = (drv.rirb_wp + 1) % RIRB_ENTRIES;
            // SAFETY: `drv.rirb` is the page-sized DMA ring from `init_pci`
            // and `rirb_wp < RIRB_ENTRIES`; the entry is two u32s, read
            // volatile because the device wrote them.
            let (response, resp_ex) = unsafe {
                let entry = (drv.rirb + drv.rirb_wp * core::mem::size_of::<RirbEntry>()) as *const u32;
                (entry.read_volatile(), entry.add(1).read_volatile())
            };
            // Write-1-clear the response status: this resets the controller's
            // response counter so CORB keeps flowing (audio.rs:1369-1376).
            ctl_write8(base, REG_RIRBSTS, RIRBSTS_IRQ | RIRBSTS_OVERRUN);
            if resp_ex & 1 != 0 {
                // Unsolicited response (e.g. jack presence): not a reply to
                // our verb, keep waiting.
                continue;
            }
            return Some(response);
        }
        core::hint::spin_loop();
    }
    // Resynchronise so a later verb does not consume a stale response as its
    // own (audio.rs:1385-1388).
    drv.rirb_wp = (ctl_read16(base, REG_RIRBWP) & 0xFF) as usize;
    None
}

/// One verb with a single retry on timeout, like `get_parameter`/`set_verb`
/// (audio.rs:1391-1422): a single lost response must not fail the accessor.
fn verb_retry(drv: &mut HdaDriver, nid: u8, verb: u16, payload: u16) -> Option<u32> {
    match codec_verb(drv, nid, verb, payload) {
        Some(v) => Some(v),
        None => codec_verb(drv, nid, verb, payload),
    }
}

/// Wake the function group and `nid` from D3 before a verb, mirroring
/// `HdaDriver::ensure_powered` (audio.rs:1698-1711) for one target widget.
fn ensure_widget_powered(drv: &mut HdaDriver, nid: u8) {
    if drv.power_state == 0 {
        return;
    }
    if let Some(afg) = drv.afg {
        let _ = codec_verb(drv, afg, VERB_SET_POWER_STATE, 0);
    }
    let _ = codec_verb(drv, nid, VERB_SET_POWER_STATE, 0);
    drv.power_state = 0;
}

/// Decoded amplifier capabilities (HDA spec §7.3.4.7): bit 31 mute capable,
/// bits 6:0 number of gain steps, bits 14:8 offset (0.25 dB units), bits
/// 22:16 step size (0.25 dB units).
#[derive(Clone, Copy)]
pub struct AmpCaps(u32);

impl AmpCaps {
    pub fn from_raw(raw: u32) -> Self {
        AmpCaps(raw)
    }

    pub fn raw(self) -> u32 {
        self.0
    }

    /// Highest gain index. The gain field is attenuation: 0 = 0 dB.
    pub fn max_gain(self) -> u8 {
        (self.0 & 0x7F) as u8
    }

    /// Gain step size in 0.25 dB units (for a future dB TLV).
    pub fn step_size(self) -> u8 {
        ((self.0 >> 16) & 0x7F) as u8
    }

    /// Gain offset in 0.25 dB units.
    pub fn offset(self) -> u8 {
        ((self.0 >> 8) & 0x7F) as u8
    }

    pub fn mute_capable(self) -> bool {
        self.0 & (1 << 31) != 0
    }

    /// ALSA volume (0..=100, 100 = loudest) to HDA gain index. HDA gain is
    /// attenuation, so the mapping is inverted; a widget with no gain steps
    /// always maps to index 0.
    pub fn gain_for_volume(self, volume: i32) -> u8 {
        let steps = self.max_gain() as u32;
        let v = volume.clamp(0, 100) as u32;
        (steps - (v * steps / 100)) as u8
    }

    /// Inverse of `gain_for_volume`, rounded to the nearest percent.
    pub fn volume_for_gain(self, gain: u8) -> i32 {
        let steps = self.max_gain() as u32;
        if steps == 0 {
            return 100;
        }
        let g = (gain as u32).min(steps);
        ((100 * (steps - g) + steps / 2) / steps) as i32
    }
}

fn amp_selector(output: bool, index: u8) -> u16 {
    let dir = if output { AMP_OUTPUT } else { AMP_INPUT };
    dir | ((index as u16) << AMP_INDEX_SHIFT)
}

fn amp_caps_locked(drv: &mut HdaDriver, nid: u8, output: bool) -> Option<AmpCaps> {
    let param = if output { PARAM_AMP_CAPS_OUTPUT } else { PARAM_AMP_CAPS_INPUT };
    // A widget without this amp answers 0 to the capability parameter:
    // report that as "no amp" instead of a zero-step amplifier.
    verb_retry(drv, nid, VERB_GET_PARAMETER, param as u16)
        .filter(|raw| *raw != 0)
        .map(AmpCaps::from_raw)
}

fn amp_get_locked(drv: &mut HdaDriver, nid: u8, output: bool, index: u8) -> Option<u16> {
    let payload = amp_selector(output, index) | AMP_LEFT | AMP_RIGHT;
    verb_retry(drv, nid, VERB_GET_AMP_GAIN_MUTE, payload).map(|v| v as u16)
}

fn amp_set_locked(drv: &mut HdaDriver, nid: u8, output: bool, index: u8, gain: u8, mute: bool) -> bool {
    let payload = amp_selector(output, index)
        | AMP_LEFT
        | AMP_RIGHT
        | (if mute { AMP_MUTE } else { 0 })
        | (gain as u16 & AMP_GAIN_MASK);
    verb_retry(drv, nid, VERB_SET_AMP_GAIN_MUTE, payload).is_some()
}

/// Amplifier capabilities of widget `nid`'s output (playback) or input
/// (capture) amp. None when the codec is absent, the widget has no such amp
/// (the capability parameter answers 0), or the verb timed out.
pub fn widget_amp_caps(nid: u8, output: bool) -> Option<AmpCaps> {
    let mut g = GLOBAL_HDA.lock();
    let drv = g.as_mut()?;
    ensure_widget_powered(drv, nid);
    amp_caps_locked(drv, nid, output)
}

/// Raw amp gain/mute word of one amp instance (bits 6:0 gain, bit 7 mute).
pub fn widget_amp_get(nid: u8, output: bool, index: u8) -> Option<u16> {
    let mut g = GLOBAL_HDA.lock();
    let drv = g.as_mut()?;
    ensure_widget_powered(drv, nid);
    amp_get_locked(drv, nid, output, index)
}

/// Write one amp instance: `gain` is the attenuation index, `mute` the mute
/// bit. False when the codec is absent or the verb timed out.
pub fn widget_amp_set(nid: u8, output: bool, index: u8, gain: u8, mute: bool) -> bool {
    let mut g = GLOBAL_HDA.lock();
    let Some(drv) = g.as_mut() else { return false };
    ensure_widget_powered(drv, nid);
    amp_set_locked(drv, nid, output, index, gain, mute)
}

/// ALSA volume (0..=100) of widget `nid`'s amp, read from the hardware. 0
/// when the codec or the amp is absent -- the same "absent device reads 0"
/// contract as the master HDA elements (ctl.rs:262-269). This is the backing
/// of `ElementKind::HdaWidgetVolume { nid, output, index }` (ctl.rs read arm).
pub fn widget_volume(nid: u8, output: bool, index: u8) -> i32 {
    let mut g = GLOBAL_HDA.lock();
    let Some(drv) = g.as_mut() else { return 0 };
    ensure_widget_powered(drv, nid);
    let Some(caps) = amp_caps_locked(drv, nid, output) else { return 0 };
    match amp_get_locked(drv, nid, output, index) {
        Some(v) => caps.volume_for_gain((v & AMP_GAIN_MASK) as u8),
        None => 0,
    }
}

/// ALSA switch (1 = on/audible) of widget `nid`'s amp. The backing for
/// `ElementKind::HdaWidgetSwitch { nid, output, index }` (ctl.rs read arm).
pub fn widget_switch(nid: u8, output: bool, index: u8) -> i32 {
    let mut g = GLOBAL_HDA.lock();
    let Some(drv) = g.as_mut() else { return 0 };
    ensure_widget_powered(drv, nid);
    match amp_get_locked(drv, nid, output, index) {
        Some(v) if v & AMP_MUTE != 0 => 0,
        Some(_) => 1,
        None => 0,
    }
}

/// Write the volume, preserving the mute bit. `EINVAL` when the widget has no
/// amp, `EIO` when the codec does not answer, `ENODEV` when HDA is absent.
pub fn set_widget_volume(nid: u8, output: bool, index: u8, volume: i32) -> KResult<()> {
    let mut g = GLOBAL_HDA.lock();
    let drv = g.as_mut().ok_or(ENODEV)?;
    ensure_widget_powered(drv, nid);
    let caps = amp_caps_locked(drv, nid, output).ok_or(EINVAL)?;
    let old = amp_get_locked(drv, nid, output, index).ok_or(EIO)?;
    if amp_set_locked(drv, nid, output, index, caps.gain_for_volume(volume), old & AMP_MUTE != 0) {
        Ok(())
    } else {
        Err(EIO)
    }
}

/// Write the switch, preserving the gain.
pub fn set_widget_switch(nid: u8, output: bool, index: u8, on: i32) -> KResult<()> {
    let mut g = GLOBAL_HDA.lock();
    let drv = g.as_mut().ok_or(ENODEV)?;
    ensure_widget_powered(drv, nid);
    let caps = amp_caps_locked(drv, nid, output).ok_or(EINVAL)?;
    if !caps.mute_capable() {
        return Err(EINVAL);
    }
    let old = amp_get_locked(drv, nid, output, index).ok_or(EIO)?;
    if amp_set_locked(drv, nid, output, index, (old & AMP_GAIN_MASK) as u8, on == 0) {
        Ok(())
    } else {
        Err(EIO)
    }
}

/// Mixer elements exposed by the HDA codec, derived from the widgets the
/// driver actually bound:
///
/// - Master Playback Volume/Switch -> the DAC + output-pin amps
///   (`HdaDriver::set_volume`/`mute`, audio.rs:1683-1696).
/// - Line Out Jack -> output-pin presence (`jack_present`, audio.rs:1731).
///   Offered only when a pin widget was bound: with no pin the driver
///   reports "connected" (audio.rs:1733), which would be a fabricated jack.
/// - HDMI ELD -> the display pin's ELD blob, only on an HDMI pin
///   (`read_eld_into`, audio.rs:1779). Linux exposes it as "ELD" on the PCM
///   device (iface PCM); this core has only MIXER elements, so it is a MIXER
///   BYTES element here.
/// - DAC Playback Volume/Switch -> the DAC's output amp, and Capture
///   Volume/Switch -> the ADC's input amp, both through
///   `widget_volume`/`widget_switch`/`set_widget_volume`/`set_widget_switch`.
///   Appended last so the numids of the master/jack elements above stay
///   stable. Pin amps are not listed: `elements` runs before `GLOBAL_HDA`
///   is populated (audio.rs:1200-1206), so amp caps cannot be queried to
///   tell a real pin amp from QEMU's absent one.
fn elements(drv: &HdaDriver) -> Vec<Element> {
    let mut v = Vec::from([
        Element { name: "Master Playback Volume", index: 0, kind: ElementKind::HdaMasterVolume, min: 0, max: 100 },
        Element { name: "Master Playback Switch", index: 0, kind: ElementKind::HdaMasterSwitch, min: 0, max: 1 },
    ]);
    if drv.pin.is_some() {
        v.push(Element { name: "Line Out Jack", index: 0, kind: ElementKind::HdaJackPresent, min: 0, max: 1 });
    }
    if drv.pin_hdmi {
        v.push(Element { name: "HDMI ELD", index: 0, kind: ElementKind::HdaHdmiEld, min: 0, max: 0 });
    }
    if let Some(dac) = drv.dac {
        v.push(Element { name: "DAC Playback Volume", index: 0,
            kind: ElementKind::HdaWidgetVolume { nid: dac, output: true, index: 0 }, min: 0, max: 100 });
        v.push(Element { name: "DAC Playback Switch", index: 0,
            kind: ElementKind::HdaWidgetSwitch { nid: dac, output: true, index: 0 }, min: 0, max: 1 });
    }
    if let Some(adc) = drv.adc {
        v.push(Element { name: "Capture Volume", index: 0,
            kind: ElementKind::HdaWidgetVolume { nid: adc, output: false, index: 0 }, min: 0, max: 100 });
        v.push(Element { name: "Capture Switch", index: 0,
            kind: ElementKind::HdaWidgetSwitch { nid: adc, output: false, index: 0 }, min: 0, max: 1 });
    }
    v
}

/// Register the HDA playback and capture streams as one ALSA card. Called
/// from `HdaDriver::init_pci` once the codec and streams are programmed.
pub fn register_card(drv: &HdaDriver) {
    // Publish the identity the INTx handler needs before any PCM can run.
    // The route itself is armed lazily (route_irq) because this runs during
    // the PCI scan, before the IOAPIC is initialized.
    hda_irq_identity(drv);
    let Some(stream) = drv.out_stream else { return };
    let Some(sd) = drv.stream_base(stream) else { return };
    let number = super::next_card_number();
    let meta = |stream_kind: usize, id: &str| Meta {
        card: number,
        device: 0,
        stream: stream_kind,
        id: String::from(id),
        name: String::from("Intel HDA"),
        subname: String::new(),
        dev_class: 0,
        dev_subclass: 0,
    };
    let playback = Substream::new(meta(PLAYBACK, "HDA"), Arc::new(HdaBackend::new(drv, sd, stream, false)));
    // Capture exists only when the codec exposed an input converter and the
    // controller has an input stream; a playback-only codec is still a card.
    let capture = match (drv.in_stream, drv.adc) {
        (Some(in_stream), Some(_)) => drv.stream_base(in_stream).map(|isd| {
            Substream::new(meta(CAPTURE, "HDA Capture"), Arc::new(HdaBackend::new(drv, isd, in_stream, true)))
        }),
        _ => None,
    };
    register_card_in_core(Card {
        number,
        id: String::from("HDA"),
        driver: String::from("HDA"),
        shortname: String::from("Intel HDA"),
        longname: String::from("Intel High Definition Audio"),
        mixername: String::from("HDA Mixer"),
        components: String::from("HDA"),
        elements: elements(drv),
        pcms: Vec::from([Pcm {
            device: 0,
            id: String::from("HDA"),
            name: String::from("Intel HDA"),
            dev_class: 0,
            dev_subclass: 0,
            streams: [Some(playback), capture],
        }]),
    });
}

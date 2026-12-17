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

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::arch::sync::spinlock::SpinLock;
use crate::drivers::audio::hda::{
    BdlEntry, HdaDriver, FORMAT_48K_16_2CH, REG_SD_BDLPL, REG_SD_BDLPU, REG_SD_CBL, REG_SD_CTL, REG_SD_FORMAT,
    REG_SD_LPIB, REG_SD_LVI, REG_SD_STS, SD_CTL_IOCE, SD_CTL_RUN, SD_CTL_STREAM_RESET, SD_CTL_STREAM_TAG_SHIFT,
    SD_STS_CLEAR,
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
/// §3.6.2). The CPU interrupt stays masked (INTCTL is never programmed),
/// but the descriptor-completion status bit (SD_STS.BCIS) latches once per
/// period and `pointer` consumes it.
const BDL_FLAG_IOC: u32 = 1 << 0;
/// Stream status bits (HDA spec §3.3.37): buffer completion, FIFO error,
/// descriptor error. Write-1-to-clear.
const SD_STS_BCIS: u8 = 1 << 2;
const SD_STS_FIFOE: u8 = 1 << 3;
const SD_STS_DESE: u8 = 1 << 4;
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
fn wait_step(deadline_ns: u64, spins: &mut u32) -> bool {
    if may_park() {
        if super::now_ns() >= deadline_ns {
            return false;
        }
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

    /// Stop the stream and wait (bounded) until the RUN bit reads back 0.
    /// Parks between polls when the caller may block (process context, no
    /// spinlock held); spins with the legacy budget otherwise. A timeout
    /// marks the stream wedged so the next setup reconfigures it instead of
    /// trusting it.
    fn stop(&self) -> bool {
        self.write32(REG_SD_CTL, self.tag << SD_CTL_STREAM_TAG_SHIFT);
        let deadline = super::now_ns().saturating_add(WEDGE_TIMEOUT_NS);
        let mut spins = 0u32;
        loop {
            if self.read32(REG_SD_CTL) & SD_CTL_RUN == 0 {
                return true;
            }
            if !wait_step(deadline, &mut spins) {
                return self.wedge("did not stop");
            }
        }
    }

    fn start(&self) {
        self.write32(
            REG_SD_CTL,
            (self.tag << SD_CTL_STREAM_TAG_SHIFT) | SD_CTL_RUN | SD_CTL_IOCE,
        );
    }

    /// Stream reset protocol (HDA spec §3.3.35): SRST set, read back 1,
    /// clear, read back 0. Resets the stream's link position counter, so a
    /// fresh CBL/BDL starts from LPIB 0 instead of the legacy stream's
    /// leftover position. Bounded like `stop`; a clean handshake clears the
    /// wedged flag (a responsive controller is usable again).
    fn reset(&self) -> bool {
        let deadline = super::now_ns().saturating_add(WEDGE_TIMEOUT_NS);
        let mut spins = 0u32;
        self.write32(REG_SD_CTL, SD_CTL_STREAM_RESET);
        loop {
            if self.read32(REG_SD_CTL) & SD_CTL_STREAM_RESET != 0 {
                break;
            }
            if !wait_step(deadline, &mut spins) {
                return self.wedge("reset timed out (set)");
            }
        }
        self.write32(REG_SD_CTL, 0);
        loop {
            if self.read32(REG_SD_CTL) & SD_CTL_STREAM_RESET == 0 {
                self.wedged.store(false, Ordering::Release);
                return true;
            }
            if !wait_step(deadline, &mut spins) {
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
        if sts & (SD_STS_FIFOE | SD_STS_DESE) != 0 {
            st.errors += 1;
            if st.errors == 1 {
                self.wedged.store(true, Ordering::Release);
                crate::println!(
                    "[snd-hda] {} stream {} status error {:#04x} (wedged)",
                    if self.capture { "capture" } else { "playback" },
                    self.stream,
                    sts
                );
            }
        }
        // LPIB bit 31 is a FIFO-wrap flag on some controllers; the low 31
        // bits are the byte position (HDA spec §3.3.41).
        (self.read32(REG_SD_LPIB) as usize & 0x7FFF_FFFF) % st.buffer_bytes
    }
}

/// Mixer elements exposed by the HDA codec. The ELD blob is offered only
/// when the selected pin is an HDMI/display pin; its BYTES payload is read
/// live from the codec (`Element::read_bytes`), and it reads as zeros when
/// no monitor is attached. Linux exposes it as "ELD" on the PCM device
/// (iface PCM); this core has only MIXER elements, so it is a MIXER BYTES
/// element here.
fn elements(hdmi: bool) -> Vec<Element> {
    let mut v = Vec::from([
        Element { name: "Master Playback Volume", index: 0, kind: ElementKind::HdaMasterVolume, min: 0, max: 100 },
        Element { name: "Master Playback Switch", index: 0, kind: ElementKind::HdaMasterSwitch, min: 0, max: 1 },
        Element { name: "Line Out Jack", index: 0, kind: ElementKind::HdaJackPresent, min: 0, max: 1 },
    ]);
    if hdmi {
        v.push(Element { name: "HDMI ELD", index: 0, kind: ElementKind::HdaHdmiEld, min: 0, max: 0 });
    }
    v
}

/// Register the HDA playback and capture streams as one ALSA card. Called
/// from `HdaDriver::init_pci` once the codec and streams are programmed.
pub fn register_card(drv: &HdaDriver) {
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
        elements: elements(drv.pin_hdmi),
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

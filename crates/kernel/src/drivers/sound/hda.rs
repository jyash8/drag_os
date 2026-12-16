//! Intel HDA as an ALSA PCM backend (`pcm::Backend`).
//!
//! The HDA controller and its codec are brought up by the legacy driver
//! (`drivers/audio.rs::hda`) and published to `GLOBAL_HDA`; this backend
//! gives the ALSA sound core the *same* playback and capture streams instead
//! of a second driver, mirroring what `sound/ac97.rs` does for AC97:
//!
//! - `hw_params` stops the stream descriptor, rewrites the shared BDL page
//!   to describe the PCM core's ring (one descriptor for the whole ring, so
//!   the engine wraps at CBL), points SD_BDLPL/CBL/LVI at it and leaves
//!   SD_CTL parked.
//! - `trigger` sets or clears SD_CTL.RUN (register writes only, so the
//!   driver is `nonatomic` and a stop decided in interrupt context can be
//!   issued at once).
//! - `pointer` reads SD_LPIB, the true byte position -- unlike AC97 there is
//!   no need to report descriptor starts.
//! - `hw_free` restores the legacy driver's BDL entries and re-arms its
//!   stream, so /dev/dsp keeps working after an ALSA session.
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

/// Bounded poll budget for stream-descriptor transitions, matching the
/// legacy driver's register budget (a wedged controller must not hang a
/// core with interrupts disabled).
const REGISTER_TIMEOUT_SPINS: u32 = 10_000;
const PERIOD_BYTES_MIN: u32 = 512;
const PERIOD_BYTES_MAX: u32 = 16 * 1024;
/// The legacy playback stream's cyclic buffer is 32 x 2048 bytes.
const BUFFER_BYTES_MAX: u32 = 64 * 1024;
const PERIODS_MAX: u32 = 32;

struct HdaPcmState {
    /// Hardware BDL entries in use (always 1 here; kept for the LVI write).
    periods: usize,
    buffer_bytes: usize,
    /// Physical base of the PCM ring currently described by the BDL.
    ring_pa: u64,
    configured: bool,
}

impl HdaPcmState {
    const fn new() -> Self {
        Self { periods: 0, buffer_bytes: 0, ring_pa: 0, configured: false }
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
        }
    }

    fn read32(&self, off: u16) -> u32 {
        // SAFETY: `sd` is the live HDA stream-descriptor MMIO mapping and
        // `off` is a 4-byte-aligned 32-bit register inside it; volatile
        // keeps the device access from being cached or elided.
        unsafe { ((self.sd + off as u64) as *const u32).read_volatile() }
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
        // SAFETY: as `read32`; SD_FORMAT is a 16-bit register.
        unsafe { ((self.sd + off as u64) as *mut u16).write_volatile(value) }
    }

    /// Stop the stream and wait (bounded) until the RUN bit reads back 0.
    fn stop(&self) {
        self.write32(REG_SD_CTL, self.tag << SD_CTL_STREAM_TAG_SHIFT);
        for _ in 0..REGISTER_TIMEOUT_SPINS {
            if self.read32(REG_SD_CTL) & SD_CTL_RUN == 0 {
                return;
            }
            core::hint::spin_loop();
        }
        crate::println!(
            "[snd-hda] {} stream {} did not stop",
            if self.capture { "capture" } else { "playback" },
            self.stream
        );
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
    /// leftover position.
    fn reset(&self) {
        self.write32(REG_SD_CTL, SD_CTL_STREAM_RESET);
        for _ in 0..REGISTER_TIMEOUT_SPINS {
            if self.read32(REG_SD_CTL) & SD_CTL_STREAM_RESET != 0 {
                break;
            }
            core::hint::spin_loop();
        }
        self.write32(REG_SD_CTL, 0);
        for _ in 0..REGISTER_TIMEOUT_SPINS {
            if self.read32(REG_SD_CTL) & SD_CTL_STREAM_RESET == 0 {
                return;
            }
            core::hint::spin_loop();
        }
        crate::println!("[snd-hda] stream {} reset timed out", self.stream);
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
        self.write8(REG_SD_LVI, (self.legacy_buf_count.saturating_sub(1)) as u8);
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
        // trigger only writes SD_CTL, so a stop can run in interrupt context.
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
        // The HDA engine requires 128-byte-aligned buffers and lengths
        // (Linux's hda-pcm constrains BUFFER_BYTES to step 128 for the same
        // reason). Reject a setup that would violate that rather than let the
        // DMA engine misbehave.
        if s.buffer_bytes % 128 != 0 {
            return Err(EINVAL);
        }
        self.stop();
        self.reset();
        let ring_pa = s.ring.pa();
        // One BDL entry covers the whole ring. Period boundaries are a
        // software concept (the core computes them from the pointer); a
        // single entry keeps the address 128-byte aligned no matter which
        // period size ALSA chose, and LVI = 0 tells the engine to wrap at
        // CBL after that one entry.
        // SAFETY: `bdl` is the page-sized DMA ring allocated by the legacy
        // driver; entry 0 is 16 bytes at its base and points at the PCM ring,
        // which is `buffer_bytes` long and page aligned.
        unsafe {
            let entry = self.bdl as *mut BdlEntry;
            (*entry).addr_lo = ring_pa as u32;
            (*entry).addr_hi = (ring_pa >> 32) as u32;
            (*entry).len = s.buffer_bytes as u32;
            // No IOC: stream interrupts stay masked (INTCTL is never
            // programmed), the core polls `pointer()` instead.
            (*entry).flags = 0;
        }
        self.write32(REG_SD_BDLPL, ring_pa as u32);
        self.write32(REG_SD_BDLPU, (ring_pa >> 32) as u32);
        self.write32(REG_SD_CBL, s.buffer_bytes as u32);
        self.write8(REG_SD_LVI, 0);
        self.write16(REG_SD_FORMAT, FORMAT_48K_16_2CH);
        let mut st = self.st.lock();
        // One hardware BDL entry, regardless of the ALSA period count.
        st.periods = 1;
        st.buffer_bytes = s.buffer_bytes;
        st.ring_pa = ring_pa;
        st.configured = true;
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        self.stop();
        self.restore_legacy();
        let mut st = self.st.lock();
        st.configured = false;
        Ok(())
    }

    fn prepare(&self) -> KResult<()> {
        self.stop();
        // Reset the link position so the core's fresh hw_ptr=0 agrees with
        // LPIB; without it a stale position reads as a backwards jump.
        self.reset();
        // Write-1-to-clear the stream status bits (buffer completion, FIFO
        // and descriptor error) so stale completions do not poison the next
        // run.
        self.write8(REG_SD_STS, SD_STS_CLEAR);
        let st = self.st.lock();
        if st.configured {
            // A stream reset may drop the descriptor registers: restore the
            // full description of the PCM ring before the next RUN.
            self.write32(REG_SD_BDLPL, st.ring_pa as u32);
            self.write32(REG_SD_BDLPU, (st.ring_pa >> 32) as u32);
            self.write32(REG_SD_CBL, st.buffer_bytes as u32);
            self.write8(REG_SD_LVI, (st.periods - 1) as u8);
            self.write16(REG_SD_FORMAT, FORMAT_48K_16_2CH);
        }
        Ok(())
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => self.start(),
            Trigger::Stop | Trigger::PausePush => self.stop(),
        }
        Ok(())
    }

    fn sync_stop(&self) {
        // `Substream::open`/`release` call this even without a setup; only a
        // configured stream belongs to us. Stopping unconditionally would
        // park the legacy /dev/dsp stream on a bare open/close.
        if self.st.lock().configured {
            // `stop` polls the RUN bit with a bounded budget.
            self.stop();
        }
    }

    fn pointer(&self) -> usize {
        let st = self.st.lock();
        if !st.configured || st.buffer_bytes == 0 {
            return 0;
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

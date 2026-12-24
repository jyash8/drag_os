//! AC97 ALSA backend (`pcm::Backend`): one playback and one capture
//! substream over the Intel 82801AA-ICH AC97 controller (QEMU `ac97`).
//!
//! The legacy `/dev/dsp` driver (drivers/audio.rs) keeps its own BDL and
//! buffers and drives the same hardware through its own path; the two are
//! not meant to run concurrently (accepted for slice 0). This backend
//! owns the BDBAR while an ALSA stream is configured: hw_params programs
//! a 32-entry BDL over the PCM core's ring (one 64 KiB ring per substream
//! at most), trigger Start points LVI at the last descriptor and sets RP,
//! and `pointer()` reports the start frame of the descriptor the DMA
//! engine is currently on (AC97 exposes CIV but no intra-descriptor
//! position — lagging the true position by <1 descriptor is the safe
//! direction for the core's avail math).
//!
//! Only S16_LE is advertised (slice 0): 1-2 channels, VRA rates
//! 8000..=48000 when the codec supports variable rate, else 48000 fixed.
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::arch::{Arch, Current};
use crate::sync::spinlock::SpinLock;
// arch-seam: inw/outw are not on trait Arch.
use crate::arch::x86_64::io::{inw, outw};

#[inline]
unsafe fn inb(port: u16) -> u8 {
    unsafe { Current::inb(port) }
}
#[inline]
unsafe fn outb(port: u16, val: u8) {
    unsafe { Current::outb(port, val) }
}
#[inline]
unsafe fn outl(port: u16, val: u32) {
    unsafe { Current::outl(port, val) }
}
use crate::errno::*;
use crate::memory::FRAME_ALLOCATOR;
use shared::boot::boot_info::HHDM_BASE;
use shared::memory::allocator::FrameAllocator as _;
use super::params::{self, Hw};
use super::pcm::{Backend, Meta, Setup, Substream, Trigger};
use super::{register_card as register_card_in_core, Card, Pcm, CAPTURE, PLAYBACK};

// NAMBAR (mixer)
const AC97_PCM_OUT_VOL: u16 = 0x18;
const AC97_EXT_AUDIO_ID: u16 = 0x28;
const AC97_EXT_AUDIO_CTRL: u16 = 0x2A;
const AC97_PCM_FRONT_DAC_RATE: u16 = 0x2C;
const AC97_PCM_FRONT_ADC_RATE: u16 = 0x30;

// NABMBAR (bus master), playback (PO) offsets; capture (PI) = PO - 0x10
// for BDBAR/CIV/LVI... measured from the legacy driver's constants.
const PO_BDBAR: u16 = 0x10;
const PO_CIV: u16 = 0x14;
const PO_LVI: u16 = 0x15;
const PO_SR: u16 = 0x16;
const PO_CR: u16 = 0x1B;
const PI_BDBAR: u16 = 0x00;
const PI_CIV: u16 = 0x04;
const PI_LVI: u16 = 0x05;
const PI_SR: u16 = 0x06;
const PI_CR: u16 = 0x0B;

const DESC_BYTES: usize = 2048;
const MAX_DESCS: usize = 32;
const BUFFER_BYTES_MAX: u32 = 64 * 1024;

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct BdlEntry {
    addr: u32,
    len: u16, // samples = 16-bit words in the descriptor
    control: u16, // bit15: interrupt on completion
}

struct Ac97State {
    desc_bytes: usize,
    ndesc: usize,
    frame_bytes: usize,
    started: bool,
}

pub struct Ac97Backend {
    nam_bar: u16,
    nabm_bar: u16,
    playback: bool,
    vra: bool,
    bdl_phys: u32,
    bdl_va: usize,
    st: SpinLock<Ac97State>,
}

impl Ac97Backend {
    fn new(nam_bar: u16, nabm_bar: u16, playback: bool, vra: bool) -> Option<Ac97Backend> {
        let phys = FRAME_ALLOCATOR.lock().alloc_pages(1, 4096).ok()?;
        let va = (HHDM_BASE.0 + phys.0) as usize;
        unsafe { core::ptr::write_bytes(va as *mut u8, 0, 4096); }
        Some(Ac97Backend {
            nam_bar, nabm_bar, playback, vra,
            bdl_phys: phys.0 as u32, bdl_va: va,
            st: SpinLock::new(Ac97State { desc_bytes: 0, ndesc: 0, frame_bytes: 0, started: false }),
        })
    }

    fn bdl(&self) -> *mut BdlEntry { self.bdl_va as *mut BdlEntry }
    fn cr(&self) -> u16 { if self.playback { PO_CR } else { PI_CR } }
    fn civ_reg(&self) -> u16 { if self.playback { PO_CIV } else { PI_CIV } }
    fn sr_reg(&self) -> u16 { if self.playback { PO_SR } else { PI_SR } }

    fn stop_dma(&self) {
        unsafe { outb(self.nabm_bar + self.cr(), 0x00); }
        self.st.lock().started = false;
    }

    fn start_dma(&self) {
        let st = self.st.lock();
        if st.ndesc == 0 { return; }
        drop(st);
        unsafe {
            // Clear completion status, point LVI at the last descriptor,
            // then the 0->1 transition on RP the legacy driver relies on.
            outw(self.nabm_bar + self.sr_reg(), 0x1E);
            outb(self.nabm_bar + if self.playback { PO_LVI } else { PI_LVI }, (self.st.lock().ndesc - 1) as u8);
            outb(self.nabm_bar + self.cr(), 0x00);
            outb(self.nabm_bar + self.cr(), 0x01);
        }
        self.st.lock().started = true;
    }
}

impl Backend for Ac97Backend {
    fn hw(&self) -> Hw {
        let mut hw = Hw {
            info: params::INFO_INTERLEAVED | params::INFO_PAUSE | params::INFO_NO_REWINDS,
            formats: 1u64 << params::FORMAT_S16_LE,
            subformats: 1,
            channels_min: 1,
            channels_max: 2,
            buffer_bytes_max: BUFFER_BYTES_MAX,
            period_bytes_min: 2048,
            period_bytes_max: 16 * 1024,
            periods_min: 2,
            periods_max: 32,
            fifo_size: 0,
            ..Default::default()
        };
        if self.vra {
            hw.rates = params::RATE_CONTINUOUS;
            hw.rate_min = 8000;
            hw.rate_max = 48000;
        } else {
            // KNOWN_RATES[7] == 48000
            hw.rates = 1 << 7;
            hw.rate_min = 48000;
            hw.rate_max = 48000;
        }
        hw
    }

    fn buffer_bytes_max(&self) -> u32 { BUFFER_BYTES_MAX }

    fn hw_params(&self, s: &Setup) -> KResult<()> {
        if s.format != params::FORMAT_S16_LE { return Err(EINVAL); }
        if !(1..=2).contains(&s.channels) { return Err(EINVAL); }
        let frame_bytes = s.channels as usize * 2;
        if s.frame_bytes != frame_bytes { return Err(EINVAL); }
        if s.buffer_bytes == 0 || s.buffer_bytes % frame_bytes != 0 { return Err(EINVAL); }
        // Uniform descriptors only: the ring must split into 2048-byte
        // descriptors (period_bytes_min=2048 makes this the norm); a
        // smaller ring falls back to two half-ring descriptors.
        let (desc_bytes, ndesc) = if s.buffer_bytes >= 2 * DESC_BYTES && s.buffer_bytes % DESC_BYTES == 0 {
            (DESC_BYTES, s.buffer_bytes / DESC_BYTES)
        } else if s.buffer_bytes % 2 == 0 && (s.buffer_bytes / 2) % frame_bytes == 0 {
            (s.buffer_bytes / 2, 2)
        } else {
            return Err(EINVAL);
        };
        if ndesc == 0 || ndesc > MAX_DESCS { return Err(EINVAL); }

        self.stop_dma();
        unsafe {
            let ring_pa = s.ring.pa();
            for i in 0..ndesc {
                let e = self.bdl().add(i);
                (*e).addr = (ring_pa as usize + i * desc_bytes) as u32;
                (*e).len = (desc_bytes / 2) as u16;
                (*e).control = 0x8000;
            }
            // Variable-rate programming (no-op effect without VRA: the
            // register is ignored and the codec runs at 48000).
            if inw(self.nam_bar + AC97_EXT_AUDIO_ID) & 1 != 0 {
                outw(self.nam_bar + AC97_EXT_AUDIO_CTRL, inw(self.nam_bar + AC97_EXT_AUDIO_CTRL) | 1);
            }
            if self.playback {
                outw(self.nam_bar + AC97_PCM_FRONT_DAC_RATE, s.rate as u16);
            } else {
                outw(self.nam_bar + AC97_PCM_FRONT_ADC_RATE, s.rate as u16);
            }
            outw(self.nam_bar + AC97_PCM_OUT_VOL, 0x0000);
            outl(self.nabm_bar + if self.playback { PO_BDBAR } else { PI_BDBAR }, self.bdl_phys);
        }
        let mut st = self.st.lock();
        st.desc_bytes = desc_bytes;
        st.ndesc = ndesc;
        st.frame_bytes = frame_bytes;
        Ok(())
    }

    fn hw_free(&self) -> KResult<()> {
        self.stop_dma();
        Ok(())
    }

    fn prepare(&self) -> KResult<()> {
        self.stop_dma();
        unsafe {
            outw(self.nabm_bar + self.sr_reg(), 0x1E);
            let _ = inb(self.nabm_bar + self.civ_reg());
        }
        Ok(())
    }

    fn trigger(&self, t: Trigger) -> KResult<()> {
        match t {
            Trigger::Start | Trigger::PauseRelease => self.start_dma(),
            Trigger::Stop | Trigger::PausePush => self.stop_dma(),
        }
        Ok(())
    }

    fn pointer(&self) -> usize {
        let st = self.st.lock();
        if st.ndesc == 0 || st.frame_bytes == 0 { return 0; }
        let civ = unsafe { inb(self.nabm_bar + self.civ_reg()) } as usize;
        let desc_frames = st.desc_bytes / st.frame_bytes;
        let idx = civ % st.ndesc;
        // AC97 exposes only the current descriptor index (no intra-
        // descriptor position), so report descriptor starts.
        //
        // Playback is the exception for its LAST descriptor: reporting
        // its start would leave `avail` permanently one descriptor
        // short of buffer_size, so the PCM core's drain-end test
        // (`avail >= buffer_size`) could never fire and snd_pcm_drain
        // would hang. Reporting the end lets drain complete (at the
        // cost of starting the next period one descriptor early —
        // harmless at slice-0 buffer sizes).
        //
        // Capture must NOT do that: pcm.rs normalizes a position equal
        // to buffer_size back to 0, after which its wrap logic treats
        // the reading as a completed buffer lap and capture instantly
        // overruns (XRUN/EPIPE) while descriptors remain. Reporting
        // the last descriptor's start lets the genuine wrap to
        // descriptor 0 drive the base increment instead. Hosts with a
        // true position register (HDA LPIB) don't need either kludge.
        if self.playback && idx == st.ndesc - 1 {
            st.ndesc * desc_frames
        } else {
            idx * desc_frames
        }
    }
}

/// Register the AC97 controller as ALSA card 0 with playback + capture
/// substreams. Called from PCI init alongside the legacy driver setup.
pub fn register_card(nam_bar: u16, nabm_bar: u16) {
    let vra = unsafe { inw(nam_bar + AC97_EXT_AUDIO_ID) & 1 } != 0;
    let number = super::next_card_number();
    let mk = |playback: bool| -> Option<Arc<Substream>> {
        let backend = Ac97Backend::new(nam_bar, nabm_bar, playback, vra)?;
        let meta = Meta {
            card: number,
            device: 0,
            stream: if playback { PLAYBACK } else { CAPTURE },
            id: String::from("AC97"),
            name: String::from("Intel 82801AA-ICH"),
            subname: String::new(),
            dev_class: 0,
            dev_subclass: 0,
        };
        Some(Substream::new(meta, Arc::new(backend)))
    };
    let playback = mk(true);
    let capture = mk(false);
    if playback.is_none() && capture.is_none() {
        crate::println!("snd-ac97: no ALSA substreams (BDL allocation failed)");
        return;
    }
    register_card_in_core(Card {
        number,
        id: String::from("AC97"),
        driver: String::from("AC97"),
        shortname: String::from("Intel 82801AA-ICH"),
        longname: String::from("Intel 82801AA-ICH with ALC203"),
        mixername: String::from("AC97 Mixer"),
        components: format!("AC97"),
        elements: Vec::from([
            super::ctl::Element { name: "Master Playback Volume", index: 0, kind: super::ctl::ElementKind::Ac97MasterVolume, min: 0, max: 100 },
            super::ctl::Element { name: "Master Playback Switch", index: 0, kind: super::ctl::ElementKind::Ac97MasterSwitch, min: 0, max: 1 },
            super::ctl::Element { name: "PCM Playback Volume", index: 0, kind: super::ctl::ElementKind::Ac97PcmVolume, min: 0, max: 100 },
            super::ctl::Element { name: "Capture Volume", index: 0, kind: super::ctl::ElementKind::Ac97RecordGain, min: 0, max: 100 },
        ]),
        pcms: Vec::from([Pcm {
            device: 0,
            id: String::from("AC97"),
            name: String::from("Intel 82801AA-ICH"),
            dev_class: 0,
            dev_subclass: 0,
            streams: [playback, capture],
        }]),
    });
}

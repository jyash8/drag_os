//! Audio Drivers and Infrastructure for Drag OS (PC Speaker, AC97, Intel HDA)

pub mod pcspeaker {
    use crate::arch::{Arch, Current};
    use core::sync::atomic::{AtomicUsize, Ordering};

    const PIT_BASE_FREQ: u32 = 1193182;
    const PIT_COMMAND_PORT: u16 = 0x43;
    const PIT_CHANNEL2_PORT: u16 = 0x42;
    const SPEAKER_PORT: u16 = 0x61;

    static BEEP_OFF_TICK: AtomicUsize = AtomicUsize::new(0);

    /// Initialize PC speaker hardware via PIT Channel 2 and Port 0x61.
    pub fn init() {
        stop_tone();
    }

    /// Play a sound frequency (in Hz) on the PC speaker.
    pub fn play_tone(freq_hz: u32) {
        if freq_hz == 0 {
            stop_tone();
            return;
        }

        let divisor = PIT_BASE_FREQ / freq_hz;
        if divisor == 0 || divisor > 0xFFFF {
            return;
        }

        unsafe {
            // Set PIT channel 2 to mode 3 (square wave generator)
            Current::outb(PIT_COMMAND_PORT, 0xB6);
            // Set low byte and high byte of divisor
            Current::outb(PIT_CHANNEL2_PORT, (divisor & 0xFF) as u8);
            Current::outb(PIT_CHANNEL2_PORT, ((divisor >> 8) & 0xFF) as u8);

            // Enable speaker output (bits 0 and 1 on port 0x61)
            let tmp = Current::inb(SPEAKER_PORT);
            if (tmp & 0x03) != 0x03 {
                Current::outb(SPEAKER_PORT, tmp | 0x03);
            }
        }
    }

    /// Stop playing sound on the PC speaker.
    pub fn stop_tone() {
        BEEP_OFF_TICK.store(0, Ordering::Relaxed);
        unsafe {
            let tmp = Current::inb(SPEAKER_PORT);
            Current::outb(SPEAKER_PORT, tmp & !0x03);
        }
    }

    /// Non-blocking async beep: plays tone and auto-stops after duration_ms.
    pub fn beep_async(freq_hz: u32, duration_ms: u32) {
        play_tone(freq_hz);
        let now = crate::time::TICKS.load(Ordering::Relaxed);
        BEEP_OFF_TICK.store(now + (duration_ms as usize), Ordering::Relaxed);
    }

    /// Synchronous blocking beep.
    pub fn beep(freq_hz: u32, duration_ms: u32) {
        play_tone(freq_hz);
        let start = crate::time::TICKS.load(Ordering::Relaxed);
        while crate::time::TICKS.load(Ordering::Relaxed) - start < (duration_ms as usize) {
            core::hint::spin_loop();
        }
        stop_tone();
    }

    /// Called on every 1ms timer tick to auto-stop expired tones.
    pub fn timer_tick() {
        let off_tick = BEEP_OFF_TICK.load(Ordering::Relaxed);
        if off_tick != 0 {
            let now = crate::time::TICKS.load(Ordering::Relaxed);
            if now >= off_tick {
                stop_tone();
            }
        }
    }
}

pub mod ac97 {
    use crate::arch::{Arch, Current};
    use crate::sync::spinlock::SpinLock;
    // arch-seam: inw/outw are not on trait Arch.
    use crate::arch::x86_64::io::{inw, outw};
    use crate::arch::x86_64::pci::PciAddress;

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
    use crate::memory::FRAME_ALLOCATOR;
    use core::sync::atomic::AtomicBool;
    use shared::boot::boot_info::HHDM_BASE;
    use shared::memory::address::PAGE_SIZE;
    use shared::memory::allocator::FrameAllocator;

    // NAMBAR (Mixer) Registers
    const AC97_RESET: u16 = 0x00;
    const AC97_MASTER_VOL: u16 = 0x02;
    const AC97_PCM_OUT_VOL: u16 = 0x18;
    const AC97_RECORD_GAIN: u16 = 0x1C;
    const AC97_EXT_AUDIO_ID: u16 = 0x28;
    const AC97_EXT_AUDIO_CTRL: u16 = 0x2A;
    const AC97_PCM_FRONT_DAC_RATE: u16 = 0x2C;

    // NABMBAR (Bus Master DMA) Registers
    const AC97_PO_BDBAR: u16 = 0x10;  // PCM Out Buffer Descriptor List Base Address (32-bit)
    const AC97_PO_CIV: u16 = 0x14;    // PCM Out Current Index Value (8-bit)
    const AC97_PO_LVI: u16 = 0x15;    // PCM Out Last Valid Index (8-bit)
    const AC97_PO_CR: u16 = 0x1B;     // PCM Out Control Register (8-bit)
    const AC97_PI_BDBAR: u16 = 0x00;  // PCM In Buffer Descriptor List Base Address (32-bit)
    const AC97_PI_CIV: u16 = 0x04;    // PCM In Current Index Value (8-bit)
    const AC97_PI_LVI: u16 = 0x05;    // PCM In Last Valid Index (8-bit)
    const AC97_PI_CR: u16 = 0x0B;     // PCM In Control Register (8-bit)

    // BDL Entry (8 bytes)
    #[repr(C, packed)]
    #[derive(Clone, Copy, Default)]
    pub struct BdlEntry {
        pub addr: u32,
        pub len: u16,      // Sample count (16-bit samples)
        pub control: u16,  // Bit 15 = IOC (Interrupt On Completion)
    }

    const BDL_ENTRIES: usize = 32;
    const BUF_SIZE: usize = 2048;

    pub struct Ac97Driver {
        pub nam_bar: u16,  // Native Audio Mixer Base Port
        pub nabm_bar: u16, // Native Audio Bus Master Base Port
        bdl: usize,     // kernel-mapped BDL (HHDM_BASE + phys)
        buffers: usize, // kernel-mapped DMA buffer base (HHDM_BASE + phys)
        cur_lvi: u8,    // descriptor currently being filled
        fill: usize,    // bytes used in current descriptor
        is_playing: bool,
        pub channels: u8,  // 1 = Mono, 2 = Stereo
        pub fmt_bits: u8,  // 8 = AFMT_U8, 16 = AFMT_S16_LE
        /// Capture DMA ring (reverse of playback — hardware fills, we drain).
        capture_bdl: usize,
        capture_buffers: usize,
        capture_cur_lvi: u8,
        capture_fill: usize,
        is_capturing: bool,
        /// Bytes committed to the playback DMA ring since init (monotonic
        /// modulo `usize`); the OSS GETOPTR byte counter.
        committed: usize,
    }

    pub static GLOBAL_AC97: SpinLock<Option<Ac97Driver>> = SpinLock::new(None);
    pub static AC97_PRESENT: AtomicBool = AtomicBool::new(false);

    impl Ac97Driver {
        /// Initialize AC97 PCI device and setup Bus Master DMA.
        pub fn init_pci(bus: u8, device: u8, function: u8) -> Option<Self> {
            let pci = PciAddress::new(bus, device, function);
            pci.enable_memory_and_master();

            let nam_bar = pci.read_io_bar(0)?;
            let nabm_bar = pci.read_io_bar(1)?;

            crate::println!("AC97 Audio: found at {:02x}:{:02x}.{}, NAMBAR={:#x}, NABMBAR={:#x}",
                bus, device, function, nam_bar, nabm_bar);

            unsafe {
                // Reset AC97 Bus Master Engine
                outb(nabm_bar + AC97_PO_CR, 0x02); // Reset bit
                for _ in 0..1000 { core::hint::spin_loop(); }
                outb(nabm_bar + AC97_PO_CR, 0x00); // Clear reset

                // Reset AC97 Audio Mixer
                outw(nam_bar + AC97_RESET, 0x0000);
                
                // Set Master & PCM Volume to Max (0x0000 = 0dB attenuation)
                outw(nam_bar + AC97_MASTER_VOL, 0x0000);
                outw(nam_bar + AC97_PCM_OUT_VOL, 0x0000);

                // Set Sample Rate to 44100 Hz if variable rate audio is supported
                let ext_id = inw(nam_bar + AC97_EXT_AUDIO_ID);
                if (ext_id & 1) != 0 { // Variable Rate Audio (VRA) supported
                    outw(nam_bar + AC97_EXT_AUDIO_CTRL, inw(nam_bar + AC97_EXT_AUDIO_CTRL) | 1);
                    outw(nam_bar + AC97_PCM_FRONT_DAC_RATE, 44100);
                }
            }

            let total_buf_bytes = BDL_ENTRIES * BUF_SIZE;
            let total_pages = (total_buf_bytes + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;

            // Allocate playback BDL + buffers
            let mut alloc = FRAME_ALLOCATOR.lock();
            let bdl_phys = alloc.alloc_pages(1, PAGE_SIZE).ok()?;
            let bufs_phys = alloc.alloc_pages(total_pages, PAGE_SIZE).ok()?;
            // Allocate capture BDL + buffers
            let capture_bdl_phys = alloc.alloc_pages(1, PAGE_SIZE).ok()?;
            let capture_bufs_phys = alloc.alloc_pages(total_pages, PAGE_SIZE).ok()?;
            drop(alloc);

            let bdl = (HHDM_BASE.0 + bdl_phys.0) as usize;
            let buffers = (HHDM_BASE.0 + bufs_phys.0) as usize;
            let capture_bdl = (HHDM_BASE.0 + capture_bdl_phys.0) as usize;
            let capture_buffers = (HHDM_BASE.0 + capture_bufs_phys.0) as usize;
            let bdl_ptr = bdl as *mut BdlEntry;
            let capture_bdl_ptr = capture_bdl as *mut BdlEntry;

            unsafe {
                core::ptr::write_bytes(bdl as *mut u8, 0, PAGE_SIZE as usize);
                core::ptr::write_bytes(buffers as *mut u8, 0, total_buf_bytes);
                core::ptr::write_bytes(capture_bdl as *mut u8, 0, PAGE_SIZE as usize);
                core::ptr::write_bytes(capture_buffers as *mut u8, 0, total_buf_bytes);

                // Playback BDL
                for i in 0..BDL_ENTRIES {
                    (*bdl_ptr.add(i)).addr = (bufs_phys.0 + (i as u64 * BUF_SIZE as u64)) as u32;
                    (*bdl_ptr.add(i)).len = (BUF_SIZE / 2) as u16; // 1024 samples
                    (*bdl_ptr.add(i)).control = 0x8000; // Interrupt on completion
                }
                // Capture BDL
                for i in 0..BDL_ENTRIES {
                    (*capture_bdl_ptr.add(i)).addr = (capture_bufs_phys.0 + (i as u64 * BUF_SIZE as u64)) as u32;
                    (*capture_bdl_ptr.add(i)).len = (BUF_SIZE / 2) as u16; // 1024 samples
                    (*capture_bdl_ptr.add(i)).control = 0x8000; // Interrupt on completion
                }

                // Set playback BDBAR
                outl(nabm_bar + AC97_PO_BDBAR, bdl_phys.0 as u32);
                // Set capture BDBAR
                outl(nabm_bar + AC97_PI_BDBAR, capture_bdl_phys.0 as u32);

                // Unmute Master Volume (0x02) and PCM Out Volume (0x18) (0 = 0dB max volume)
                outw(nam_bar + 0x02, 0x0000);
                outw(nam_bar + 0x18, 0x0000);

                Some(Ac97Driver {
                    nam_bar,
                    nabm_bar,
                    bdl,
                    buffers,
                    cur_lvi: 0,
                    fill: 0,
                    is_playing: false,
                    channels: 1,
                    fmt_bits: 16,
                    capture_bdl,
                    capture_buffers,
                    capture_cur_lvi: 0,
                    capture_fill: 0,
                    is_capturing: false,
                    committed: 0,
                })
            }
        }

        /// Kick DMA engine to ensure it is actively running and clear completion status.
        pub fn kick_dma(&mut self) {
            unsafe {
                outw(self.nabm_bar + 0x16, 0x1E); // Clear status bits
                let sr = inw(self.nabm_bar + 0x16);
                let cr = inb(self.nabm_bar + AC97_PO_CR);
                if (sr & 0x01) != 0 || (cr & 0x01) == 0 {
                    // QEMU and real hardware require a 0 -> 1 transition to start DMA voice
                    outb(self.nabm_bar + AC97_PO_CR, 0x00);
                    outb(self.nabm_bar + AC97_PO_CR, 0x01);
                }
                self.is_playing = true;
            }
        }

        /// Write PCM sample bytes into the AC97 DMA ring buffer.
        pub fn write_pcm_samples(&mut self, samples: &[u8]) -> Result<usize, u64> {
            if samples.is_empty() {
                return Ok(0);
            }

            if self.is_playing {
                // Check if ring buffer is full (> BDL_ENTRIES-4 descriptors queued).
                // If so, return immediately — the caller (audio write syscall) will
                // be called again on the next frame, by which time DMA has retired
                // at least one buffer.  Never busy-spin here: we hold GLOBAL_AC97
                // (a spinlock), so IF is cleared and any spin will stall the whole core.
                let sr = unsafe { inw(self.nabm_bar + 0x16) };
                if (sr & 0x01) == 0 {
                    let civ = unsafe { inb(self.nabm_bar + AC97_PO_CIV) };
                    let busy = (self.cur_lvi + (BDL_ENTRIES as u8) - civ) % (BDL_ENTRIES as u8);
                    if busy >= (BDL_ENTRIES as u8 - 4) {
                        // Ring is full; discard this chunk rather than burning CPU.
                        // The player's clock sync will pace writes naturally.
                        return Ok(samples.len());
                    }
                }
            }

            let mut src = 0;
            while src < samples.len() {
                let (v_l, v_r, adv) = if self.fmt_bits == 16 && self.channels == 1 {
                    if src + 1 >= samples.len() { break; }
                    let v = samples[src] as u16 | ((samples[src + 1] as u16) << 8);
                    (v, v, 2)
                } else if self.fmt_bits == 16 && self.channels == 2 {
                    if src + 3 >= samples.len() { break; }
                    let vl = samples[src] as u16 | ((samples[src + 1] as u16) << 8);
                    let vr = samples[src + 2] as u16 | ((samples[src + 3] as u16) << 8);
                    (vl, vr, 4)
                } else if self.fmt_bits == 8 && self.channels == 1 {
                    let u8_val = samples[src];
                    let s16_val = ((u8_val as i16) - 128) * 256;
                    let v = s16_val as u16;
                    (v, v, 1)
                } else {
                    if src + 1 >= samples.len() { break; }
                    let s_l = (((samples[src] as i16) - 128) * 256) as u16;
                    let s_r = (((samples[src + 1] as i16) - 128) * 256) as u16;
                    (s_l, s_r, 2)
                };

                let dst = (self.buffers + self.cur_lvi as usize * BUF_SIZE + self.fill) as *mut u8;
                unsafe {
                    dst.write(v_l as u8);
                    dst.add(1).write((v_l >> 8) as u8);
                    dst.add(2).write(v_r as u8);
                    dst.add(3).write((v_r >> 8) as u8);
                }
                self.fill += 4;
                src += adv;

                if self.fill >= BUF_SIZE {
                    self.commit_current();
                }
            }

            Ok(samples.len())
        }

        /// Commit the current descriptor to the ring and advance to the next one.
        fn commit_current(&mut self) {
            let idx = self.cur_lvi as usize;
            unsafe {
                let entry = (self.bdl as *mut BdlEntry).add(idx);
                (*entry).len = (BUF_SIZE / 2) as u16; // 1024 samples (16-bit words)
                (*entry).control = 0x8000;
                outb(self.nabm_bar + AC97_PO_LVI, self.cur_lvi);
            }
            self.kick_dma();
            self.cur_lvi = (self.cur_lvi + 1) % (BDL_ENTRIES as u8);
            self.fill = 0;
            self.committed = self.committed.wrapping_add(BUF_SIZE);
        }

        /// Playback ring occupancy in bytes (queued in the DMA ring but not
        /// yet played), from the same CIV/LVI accounting `write_pcm_samples`
        /// uses to decide whether the ring is full.
        fn queued_bytes(&self) -> usize {
            let civ = unsafe { inb(self.nabm_bar + AC97_PO_CIV) } as usize;
            let busy = (self.cur_lvi as usize + BDL_ENTRIES - civ) % BDL_ENTRIES;
            busy * BUF_SIZE + self.fill
        }

        /// OSS SNDCTL_DSP_GETOSPACE: (fragments free, fragstotal, fragsize,
        /// bytes free) for the playback ring.
        pub fn playback_space(&self) -> (u32, u32, u32, u32) {
            let free = (BDL_ENTRIES * BUF_SIZE).saturating_sub(self.queued_bytes());
            ((free / BUF_SIZE) as u32, BDL_ENTRIES as u32, BUF_SIZE as u32, free as u32)
        }

        /// OSS SNDCTL_DSP_GETISPACE: (fragments ready, fragstotal, fragsize,
        /// bytes ready) for the capture ring.
        pub fn capture_space(&self) -> (u32, u32, u32, u32) {
            let civ = unsafe { inb(self.nabm_bar + AC97_PI_CIV) } as usize;
            let ready = (civ + BDL_ENTRIES - self.capture_cur_lvi as usize) % BDL_ENTRIES;
            (ready as u32, BDL_ENTRIES as u32, BUF_SIZE as u32, (ready * BUF_SIZE) as u32)
        }

        /// OSS SNDCTL_DSP_GETOPTR: count_info { bytes, blocks, ptr }. `bytes`
        /// is the monotonic count of bytes committed to the DMA ring (apps
        /// take deltas), `blocks` its 512-byte block count and `ptr` the
        /// hardware ring position.
        pub fn playback_ptr(&self) -> (u32, u32, u32) {
            let civ = unsafe { inb(self.nabm_bar + AC97_PO_CIV) } as usize;
            let bytes = self.committed;
            (bytes as u32, (bytes / 512) as u32, (civ * BUF_SIZE) as u32)
        }

        /// OSS SNDCTL_DSP_GETIPTR for the capture ring: bytes captured so far
        /// and the hardware ring position.
        pub fn capture_ptr(&self) -> (u32, u32, u32) {
            let civ = unsafe { inb(self.nabm_bar + AC97_PI_CIV) } as usize;
            let bytes = self.capture_cur_lvi as usize * BUF_SIZE + self.capture_fill;
            (bytes as u32, (bytes / 512) as u32, (civ * BUF_SIZE) as u32)
        }

        /// Flush any partial buffer currently in progress by padding with silence
        /// and committing to the DMA ring.
        pub fn flush(&mut self) {
            if self.fill > 0 {
                let remaining = BUF_SIZE - self.fill;
                let dst = (self.buffers + self.cur_lvi as usize * BUF_SIZE + self.fill) as *mut u8;
                unsafe {
                    core::ptr::write_bytes(dst, 0, remaining);
                }
                self.commit_current();
            }
        }

        /// Set master volume level (0..=100).
        pub fn set_volume(&mut self, volume: u8) {
            let atten = ((100 - volume.min(100)) as u16 * 31 / 100) & 0x1F;
            let val = (atten << 8) | atten;
            unsafe {
                outw(self.nam_bar + AC97_MASTER_VOL, val);
            }
        }

        /// Get master volume level (0..=100).
        pub fn get_volume(&self) -> u8 {
            let val = unsafe { inw(self.nam_bar + AC97_MASTER_VOL) };
            let atten = (val & 0x1F) as u8;
            100 - (atten * 100 / 31)
        }

        /// Set the PCM-out (front DAC) volume level (0..=100). The AC97
        /// mixer has one attenuation field per channel; this is the same
        /// mapping as the master register.
        pub fn set_pcm_volume(&mut self, volume: u8) {
            let atten = ((100 - volume.min(100)) as u16 * 31 / 100) & 0x1F;
            let val = (atten << 8) | atten;
            unsafe {
                outw(self.nam_bar + AC97_PCM_OUT_VOL, val);
            }
        }

        /// Get the PCM-out (front DAC) volume level (0..=100).
        pub fn get_pcm_volume(&self) -> u8 {
            let val = unsafe { inw(self.nam_bar + AC97_PCM_OUT_VOL) };
            let atten = (val & 0x1F) as u8;
            100 - (atten * 100 / 31)
        }

        /// Master playback switch: AC97 master volume bit 15 is mute.
        pub fn set_master_switch(&mut self, on: bool) {
            unsafe {
                let val = inw(self.nam_bar + AC97_MASTER_VOL);
                let val = if on { val & !0x8000 } else { val | 0x8000 };
                outw(self.nam_bar + AC97_MASTER_VOL, val);
            }
        }

        /// True when the master output is unmuted.
        pub fn get_master_switch(&self) -> bool {
            unsafe { inw(self.nam_bar + AC97_MASTER_VOL) & 0x8000 == 0 }
        }

        /// Record gain (0x1C): 4-bit gain in 1.5 dB steps, bit 15 mutes.
        /// The 0..=100 surface maps onto the 0..=15 gain field; 0 mutes and
        /// 1..=100 cover gain 0..=15 (0 dB is the 1 endpoint, not mute).
        pub fn set_record_gain(&mut self, volume: u8) {
            let v = volume.min(100) as u16;
            let val = if v == 0 { 0x8000 } else { (v - 1) * 15 / 99 };
            unsafe { outw(self.nam_bar + AC97_RECORD_GAIN, val) };
        }

        /// Inverse of `set_record_gain` (0 when muted).
        pub fn get_record_gain(&self) -> u8 {
            let val = unsafe { inw(self.nam_bar + AC97_RECORD_GAIN) };
            if val & 0x8000 != 0 { 0 } else { 1 + ((val & 0xF) as u8) * 99 / 15 }
        }

        /// Reset buffer filling state.
        pub fn reset(&mut self) {
            self.fill = 0;
        }

        /// Reset capture buffer filling state.
        pub fn reset_capture(&mut self) {
            self.capture_fill = 0;
            self.is_capturing = false;
        }

        /// Kick the capture DMA engine to start capturing.
        pub fn kick_capture_dma(&mut self) {
            unsafe {
                // Clear status bits on capture control register
                let cr = inb(self.nabm_bar + AC97_PI_CR);
                if (cr & 0x01) == 0 {
                    // QEMU requires a 0->1 transition to start DMA voice on capture
                    outb(self.nabm_bar + AC97_PI_CR, 0x00);
                    outb(self.nabm_bar + AC97_PI_CR, 0x01);
                }
                self.is_capturing = true;
            }
        }

        /// Read captured PCM samples from the AC97 DMA ring buffer.
        /// Returns (bytes_read, more_available) where more_available indicates
        /// the caller should call again soon.
        pub fn read_pcm_samples(&mut self, buf: &mut [u8]) -> Result<usize, u64> {
            if buf.is_empty() {
                return Ok(0);
            }

            if !self.is_capturing {
                // Start capture if not already running
                self.kick_capture_dma();
            }

            // Read from capture ring: hardware fills descriptors, we drain them.
            // Similar to write_pcm_samples but reversed — we read from capture_buffers
            // and advance capture_cur_lvi.
            let mut src = 0;
            while src < buf.len() {
                // Check current index value (CIV) from hardware to know which descriptors are filled
                let civ = unsafe { inb(self.nabm_bar + AC97_PI_CIV) };
                let civ_u8 = civ as u8;
                // How many descriptors are ready: descriptors between capture_cur_lvi and civ
                let ready = (civ_u8 as i32 - self.capture_cur_lvi as i32 + BDL_ENTRIES as i32) % (BDL_ENTRIES as i32);
                if ready == 0 {
                    // No data available yet
                    if src > 0 {
                        break;
                    }
                    // Non-blocking: return EAGAIN-equivalent via Ok(0)
                    return Ok(0);
                }

                // Read up to one descriptor worth of data
                let idx = self.capture_cur_lvi as usize;
                let _entry_addr = unsafe {
                    let entry = (self.capture_bdl as *mut BdlEntry).add(idx);
                    let _len = (*entry).len as usize * 2; // len is in 16-bit samples
                    (*entry).addr as usize
                };

                // We don't need entry_addr since we know our buffer layout
                let buffer_offset = idx * BUF_SIZE;
                let available = BUF_SIZE; // full descriptor
                let to_copy = available.min(buf.len() - src);

                unsafe {
                    core::ptr::copy_nonoverlapping(
                        (self.capture_buffers + buffer_offset) as *const u8,
                        buf.as_mut_ptr().add(src),
                        to_copy,
                    );
                }
                src += to_copy;
                self.capture_fill += to_copy;

                if self.capture_fill >= BUF_SIZE {
                    // Mark this descriptor as consumed by advancing LVI
                    unsafe {
                        outb(self.nabm_bar + AC97_PI_LVI, self.capture_cur_lvi);
                    }
                    self.capture_cur_lvi = (self.capture_cur_lvi + 1) % (BDL_ENTRIES as u8);
                    self.capture_fill = 0;
                }
            }

            Ok(src)
        }
    }

}

pub mod hda {
    //! Intel High Definition Audio controller (playback + capture).
    //!
    //! Completion of the old skeleton per `artifacts/hda-driver/DESIGN.md`.
    //! Register offsets and sequences follow the HDA specification as
    //! implemented by Linux's `sound/hda` core. The skeleton's constants were
    //! shifted (CORB/RIRB at 0x18.. instead of 0x40.., SD_LPIB at 0x10 instead
    //! of 0x04, CORBCTL "run" written as bit 0), so they are restated here
    //! against the spec layout rather than patched in place.
    //!
    //! Playback and capture are polled: SD_LPIB is the position register for
    //! both directions, and no stream interrupt is enabled (INTCTL is never
    //! programmed, so no IDT vector is needed either). The PCI interrupt
    //! line/pin are captured at probe (`pci_irq`/`pci_irq_pin`) for
    //! diagnostics, but nothing routes them: the kernel has no generic
    //! device-IRQ registration on this path (see the note in `init_pci`).
    //!
    //! Locking (AGENTS.md §1): `GLOBAL_HDA` is a tier-1 spinlock. Every method
    //! here touches only MMIO and this driver's DMA rings -- never the
    //! scheduler, process locks, the mm lock or the frame allocator. All DMA
    //! memory is allocated in `init_pci` before the driver is published to
    //! `GLOBAL_HDA`.

    use crate::arch::x86_64::pci::PciAddress;
    use crate::memory::FRAME_ALLOCATOR;
    use core::sync::atomic::AtomicBool;
    use shared::boot::boot_info::HHDM_BASE;
    use shared::memory::address::PAGE_SIZE;
    use shared::memory::allocator::FrameAllocator;

    // ---- Controller registers (HDA spec §3.3; Linux hda_register.h) ----
    const REG_GCAP: u16 = 0x00;
    const REG_VMIN: u16 = 0x02;
    const REG_VMAJ: u16 = 0x03;
    const REG_OUTPAY: u16 = 0x04;
    const REG_INPAY: u16 = 0x06;
    const REG_GCTL: u16 = 0x08;
    const REG_STATESTS: u16 = 0x0E;
    const REG_CORBLBASE: u16 = 0x40;
    const REG_CORBUBASE: u16 = 0x44;
    const REG_CORBWP: u16 = 0x48;
    const REG_CORBRP: u16 = 0x4A;
    const REG_CORBCTL: u16 = 0x4C;
    const REG_CORBSIZE: u16 = 0x4E;
    const REG_RIRBLBASE: u16 = 0x50;
    const REG_RIRBUBASE: u16 = 0x54;
    const REG_RIRBWP: u16 = 0x58;
    const REG_RINTCNT: u16 = 0x5A;
    const REG_RIRBCTL: u16 = 0x5C;
    const REG_RIRBSTS: u16 = 0x5D;
    const REG_RIRBSIZE: u16 = 0x5E;

    // ---- Stream descriptor registers, relative to the stream base ----
    // Public: the ALSA HDA backend (drivers/sound/hda.rs) programs the same
    // descriptor through these offsets, so the HDA register layout has one
    // definition site.
    pub const REG_STREAM_BASE: u64 = 0x80;
    pub const REG_STREAM_STRIDE: u64 = 0x20;
    pub const REG_SD_CTL: u16 = 0x00;
    /// Stream status: write-1-to-clear bits (buffer completion/FIFO/desc error).
    pub const REG_SD_STS: u16 = 0x03;
    pub const REG_SD_LPIB: u16 = 0x04;
    pub const REG_SD_CBL: u16 = 0x08;
    pub const REG_SD_LVI: u16 = 0x0C;
    pub const REG_SD_FORMAT: u16 = 0x12;
    pub const REG_SD_BDLPL: u16 = 0x18;
    pub const REG_SD_BDLPU: u16 = 0x1C;
    /// SD_STS bits cleared in one write: buffer completion | FIFO error |
    /// descriptor error.
    pub const SD_STS_CLEAR: u8 = 0x1C;

    // ---- Register bits ----
    const GCTL_CRST: u32 = 1 << 0;
    const CORBCTL_RUN: u8 = 1 << 1;
    const RIRBCTL_IRQ_EN: u8 = 1 << 0;
    const RIRBCTL_DMA_EN: u8 = 1 << 1;
    const RIRBSTS_IRQ: u8 = 1 << 0;
    const RIRBSTS_OVERRUN: u8 = 1 << 2;
    const CORBRP_RST: u16 = 1 << 15;
    const RIRBWP_RST: u16 = 1 << 15;
    /// CORBSIZE/RIRBSIZE entry-count encoding: 0 = 2, 1 = 16, 2 = 256.
    const SIZE_CODE_256: u8 = 0x02;
    pub const SD_CTL_STREAM_RESET: u32 = 1 << 0;
    pub const SD_CTL_RUN: u32 = 1 << 1;
    pub const SD_CTL_IOCE: u32 = 1 << 2;
    pub const SD_CTL_STREAM_TAG_SHIFT: u32 = 20;

    // ---- Codec verbs and parameters (HDA spec §7; intel-hda-defs.h) ----
    const VERB_SET_STREAM_FORMAT: u16 = 0x200;
    const VERB_SET_AMP_GAIN_MUTE: u16 = 0x300;
    const VERB_GET_AMP_GAIN_MUTE: u16 = 0xB00;
    const VERB_GET_PARAMETER: u16 = 0xF00;
    const VERB_GET_CONNECTION_LIST_ENTRY: u16 = 0xF02;
    const VERB_GET_PIN_SENSE: u16 = 0xF09;
    const VERB_GET_CONFIG_DEFAULT: u16 = 0xF1C;
    /// HDMI ELD buffer size (bits 15:8 = bytes) and ELD byte readback
    /// (payload = byte offset; response bits 7:0 = data, bit 31 = valid).
    const VERB_GET_HDMI_DIP_SIZE: u16 = 0xF2E;
    const VERB_GET_HDMI_ELDD: u16 = 0xF2F;
    const VERB_SET_POWER_STATE: u16 = 0x705;
    const VERB_SET_CHANNEL_STREAMID: u16 = 0x706;
    const VERB_SET_PIN_WIDGET_CONTROL: u16 = 0x707;
    const VERB_SET_UNSOLICITED_ENABLE: u16 = 0x708;

    const PARAM_VENDOR_ID: u8 = 0x00;
    const PARAM_NODE_COUNT: u8 = 0x04;
    const PARAM_FUNCTION_TYPE: u8 = 0x05;
    const PARAM_WIDGET_CAPABILITIES: u8 = 0x09;
    const PARAM_PIN_CAPABILITIES: u8 = 0x0C;
    const PARAM_CONNECTION_LIST_LEN: u8 = 0x0E;

    /// Linux's ELD_MAX_SIZE (sound/pcm_drm_eld.h): the ELD element always
    /// reports this many bytes, zero-padded past the actual ELD length.
    pub const ELD_MAX_SIZE: usize = 256;
    /// Pin sense bits (HDA spec §7.3.4.13): presence and ELD valid.
    const PINSENSE_PRESENCE: u32 = 1 << 31;
    const PINSENSE_ELDV: u32 = 1 << 30;
    /// AC_PINCAP_HDMI: the pin widget can carry HDMI.
    const PINCAP_HDMI: u32 = 1 << 7;

    const FUNCTION_TYPE_AUDIO: u32 = 0x01;
    const WIDGET_TYPE_AUDIO_OUT: u32 = 0x0;
    const WIDGET_TYPE_AUDIO_IN: u32 = 0x1;
    const WIDGET_TYPE_PIN: u32 = 0x4;

    // ---- Amp payload (HDA spec §7.3.4.10; intel-hda-defs.h) ----
    const AMP_SET_OUTPUT: u16 = 1 << 15;
    const AMP_SET_INPUT: u16 = 1 << 14;
    const AMP_SET_LEFT: u16 = 1 << 13;
    const AMP_SET_RIGHT: u16 = 1 << 12;
    const AMP_GET_OUTPUT_LEFT: u16 = (1 << 15) | (1 << 13);
    const AMP_MUTE: u16 = 1 << 7;
    const AMP_GAIN_MASK: u16 = 0x7F;

    const PIN_CTL_OUT_ENABLE: u16 = 0x40;
    const PIN_CTL_IN_ENABLE: u16 = 0x20;
    /// 48 kHz, 16-bit, 2 channels (HDA stream format word).
    pub const FORMAT_48K_16_2CH: u16 = 0x0011;
    const DEFAULT_VOLUME: u8 = 80;

    const CORB_SIZE: usize = 256;
    const RIRB_SIZE: usize = 256;
    const BDL_ENTRIES: usize = 32;
    const BUF_SIZE: usize = 2048;
    const MAX_STREAMS: usize = 8;

    /// Spin budgets. Every wait in this driver is bounded: a wedged controller
    /// must fail the init (or the write) instead of hanging a core with
    /// interrupts disabled under `GLOBAL_HDA`.
    const REGISTER_TIMEOUT_SPINS: u32 = 10_000;
    const COMMAND_TIMEOUT_SPINS: u32 = 1_000_000;

    // ---- MMIO accessors -------------------------------------------------
    //
    // `base` is always `HdaDriver::mmio_virt`, the BAR0 mapping created by
    // `mmio::map_device_memory`; `off` is a controller register offset inside
    // it. Volatile so the compiler can neither cache nor elide device access.

    fn mmio_read8(base: u64, off: u16) -> u8 {
        // SAFETY: `base + off` is inside the live BAR0 mapping and naturally
        // aligned for an 8-bit access; volatile preserves the device read.
        unsafe { ((base + off as u64) as *const u8).read_volatile() }
    }

    fn mmio_read16(base: u64, off: u16) -> u16 {
        // SAFETY: as `mmio_read8`; the register is 16-bit and 2-byte aligned.
        unsafe { ((base + off as u64) as *const u16).read_volatile() }
    }

    fn mmio_read32(base: u64, off: u16) -> u32 {
        // SAFETY: as `mmio_read8`; the register is 32-bit and 4-byte aligned.
        unsafe { ((base + off as u64) as *const u32).read_volatile() }
    }

    fn mmio_write8(base: u64, off: u16, value: u8) {
        // SAFETY: as `mmio_read8`; the register is writable by design.
        unsafe { ((base + off as u64) as *mut u8).write_volatile(value) }
    }

    fn mmio_write16(base: u64, off: u16, value: u16) {
        // SAFETY: as `mmio_read8`; the register is 16-bit and 2-byte aligned.
        unsafe { ((base + off as u64) as *mut u16).write_volatile(value) }
    }

    fn mmio_write32(base: u64, off: u16, value: u32) {
        // SAFETY: as `mmio_read8`; the register is 32-bit and 4-byte aligned.
        unsafe { ((base + off as u64) as *mut u32).write_volatile(value) }
    }

    /// Bounded poll of a stream descriptor register until `(value & mask)`
    /// matches `set`.
    fn poll_stream(base: u64, mask: u32, set: bool) -> bool {
        for _ in 0..REGISTER_TIMEOUT_SPINS {
            let value = mmio_read32(base, REG_SD_CTL) & mask;
            if (value != 0) == set {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    /// Map a 0..=100 volume onto the HDA amp gain field. The gain is
    /// attenuation (0 = 0 dB = loudest), so the mapping is inverted.
    fn amp_gain(volume: u8) -> u16 {
        let volume = volume.min(100) as u32;
        (((100 - volume) * AMP_GAIN_MASK as u32) / 100) as u16
    }

    #[repr(C, packed)]
    #[derive(Clone, Copy, Default)]
    pub struct CorbEntry {
        pub dword0: u32,
        pub dword1: u32,
    }

    #[repr(C, packed)]
    #[derive(Clone, Copy, Default)]
    pub struct RirbEntry {
        pub response: u32,
        pub resp_ex: u32,
    }

    /// One 16-byte HDA buffer descriptor. Unlike the old `{len: u16, ioc: u16}`
    /// shape, the length and flags fields are 32-bit (HDA spec §3.6.2); IOC is
    /// bit 0 of `flags`.
    #[repr(C, packed)]
    #[derive(Clone, Copy, Default)]
    pub struct BdlEntry {
        pub addr_lo: u32,
        pub addr_hi: u32,
        pub len: u32,
        pub flags: u32,
    }

    /// One DMA stream. Playback and capture each own one (separate BDL page,
    /// buffer and stream descriptor).
    pub struct Stream {
        pub active: bool,
        /// Kernel virtual (HHDM) address of the BDL.
        pub bdl: usize,
        pub bdl_phys: u64,
        /// Kernel virtual (HHDM) address of the contiguous DMA buffer.
        pub buffers: usize,
        pub buffers_phys: u64,
        /// Cyclic buffer length in bytes.
        pub cbl: usize,
        /// Number of BDL entries.
        pub buf_count: usize,
        /// Bytes handed to the device so far (the "appl" pointer of §8).
        pub applied: usize,
        pub running: bool,
    }

    impl Stream {
        pub const fn new() -> Self {
            Self {
                active: false,
                bdl: 0,
                bdl_phys: 0,
                buffers: 0,
                buffers_phys: 0,
                cbl: 0,
                buf_count: 0,
                applied: 0,
                running: false,
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum HdaError {
        Timeout,
        NoCodec,
        NoFunctionGroup,
        NoOutputConverter,
        NoPinComplex,
        NoStream,
    }

    impl HdaError {
        pub fn as_str(&self) -> &'static str {
            match self {
                HdaError::Timeout => "timeout",
                HdaError::NoCodec => "no codec",
                HdaError::NoFunctionGroup => "no audio function group",
                HdaError::NoOutputConverter => "no output converter",
                HdaError::NoPinComplex => "no pin complex",
                HdaError::NoStream => "no output stream",
            }
        }
    }

    pub struct HdaDriver {
        pub mmio_virt: u64,
        pub mmio_phys: u64,
        pub mmio_size: usize,
        pub corb: usize,
        pub corb_phys: u64,
        /// Last CORB entry written (mirror of the controller's CORBWP).
        pub corb_wp: usize,
        pub rirb: usize,
        pub rirb_phys: u64,
        /// Last RIRB entry consumed.
        pub rirb_wp: usize,
        pub codec_mask: u16,
        pub cad: u8,
        pub afg: Option<u8>,
        pub dac: Option<u8>,
        pub pin: Option<u8>,
        pub adc: Option<u8>,
        pub in_pin: Option<u8>,
        pub out_stream: Option<u8>,
        pub in_stream: Option<u8>,
        /// Codec power state (HDA D-state, 0 = D0). Tracked so a widget is
        /// only woken when it is actually asleep.
        pub power_state: u8,
        pub sample_rate: u32,
        pub volume: u8,
        pub muted: bool,
        pub playback: Stream,
        pub capture: Stream,
        pub channels: u8,
        pub fmt_bits: u8,
        /// Selected pin is an HDMI/display pin (config device type 3 or the
        /// pin advertises AC_PINCAP_HDMI): gates the HDMI ELD element.
        pub pin_hdmi: bool,
        /// PCI interrupt line/pin from config space 0x3C/0x3D. Captured for
        /// diagnostics only: no IDT vector is routed to the controller yet,
        /// so stream interrupts stay disabled (INTCTL = 0) and playback and
        /// capture keep polling SD_LPIB.
        pub pci_irq: u8,
        pub pci_irq_pin: u8,
    }

    impl HdaDriver {
        pub const fn new() -> Self {
            Self {
                mmio_virt: 0,
                mmio_phys: 0,
                mmio_size: 0,
                corb: 0,
                corb_phys: 0,
                corb_wp: 0,
                rirb: 0,
                rirb_phys: 0,
                rirb_wp: 0,
                codec_mask: 0,
                cad: 0,
                afg: None,
                dac: None,
                pin: None,
                adc: None,
                in_pin: None,
                out_stream: None,
                in_stream: None,
                power_state: 0,
                sample_rate: 48000,
                volume: DEFAULT_VOLUME,
                muted: false,
                playback: Stream::new(),
                capture: Stream::new(),
                channels: 2,
                fmt_bits: 16,
                pin_hdmi: false,
                pci_irq: 0,
                pci_irq_pin: 0,
            }
        }

        pub fn init_pci(bus: u8, device: u8, function: u8) -> Option<Self> {
            let pci = PciAddress::new(bus, device, function);
            pci.enable_memory_and_master();

            // Capture the PCI interrupt line/pin (config space 0x3C/0x3D).
            // Routing it needs an IDT vector plus IOAPIC/MSI-X programming,
            // and the kernel has no generic device-IRQ path yet
            // (linuxkpi/irq.rs has the registry, but its IDT hooks are
            // installed by interrupts.rs, which this driver does not own).
            // Stream interrupts therefore stay disabled and the streams keep
            // polling SD_LPIB; the line is kept for diagnostics.
            // SAFETY: `pci` is a present device address and 0x3C/0x3D are the
            // standard 1-byte interrupt line/pin config-space registers.
            let (irq_line, irq_pin) = unsafe { (pci.read_config_u8(0x3C), pci.read_config_u8(0x3D)) };

            let mmio_bar = pci.read_bar(0)?;
            let (mmio_phys, mmio_size) = mmio_bar;
            let mmio_virt = crate::memory::mmio::map_device_memory(mmio_phys, mmio_size)
                .ok()?
                .0;

            crate::println!(
                "HDA Audio: found at {:02x}:{:02x}.{}, MMIO={:#x} size={}",
                bus,
                device,
                function,
                mmio_virt,
                mmio_size
            );

            let mut drv = Self::new();
            drv.mmio_virt = mmio_virt;
            drv.mmio_phys = mmio_phys.0;
            drv.mmio_size = mmio_size;
            drv.pci_irq = irq_line;
            drv.pci_irq_pin = irq_pin;
            crate::println!("[hda] pci irq line={} pin={}", irq_line, irq_pin);

            // 3. Controller reset (DESIGN §3 step 3, fixing D1).
            if drv.reset_controller().is_err() {
                crate::println!("[hda] controller reset timed out");
                return None;
            }

            let gcap = mmio_read16(mmio_virt, REG_GCAP);
            let vmin = mmio_read8(mmio_virt, REG_VMIN);
            let vmaj = mmio_read8(mmio_virt, REG_VMAJ);
            let outpay = mmio_read16(mmio_virt, REG_OUTPAY);
            let inpay = mmio_read16(mmio_virt, REG_INPAY);
            crate::println!(
                "[hda] version {}.{} gcap={:#06x} outpay={:#06x} inpay={:#06x}",
                vmaj,
                vmin,
                gcap,
                outpay,
                inpay
            );

            // 5. Codec bitmap (bits 14:0, one per codec address).
            drv.codec_mask = mmio_read16(mmio_virt, REG_STATESTS) & 0x7FFF;
            crate::println!("[hda] codecs={:#06x}", drv.codec_mask);
            if drv.codec_mask == 0 {
                return None;
            }

            // 9. Stream slot selection (fixing D8). GCAP splits the stream
            // descriptors into ISS input streams followed by OSS output
            // streams; OUTPAY is a payload size, not a slot bitmap, so the
            // authoritative split is GCAP. Playback uses the first output
            // stream (index ISS).
            let iss = ((gcap >> 8) & 0xF) as u8;
            let oss = ((gcap >> 12) & 0xF) as u8;
            if oss == 0 || iss as usize + oss as usize > MAX_STREAMS {
                crate::println!("[hda] no usable output stream (gcap={:#06x})", gcap);
                return None;
            }
            drv.out_stream = Some(iss);
            // Input stream descriptors come first (0..ISS). Capture reuses
            // the first input stream; with ISS == 0 the controller has no
            // capture engine and the capture path stays disabled.
            drv.in_stream = if iss > 0 { Some(0) } else { None };

            // 6. DMA memory: CORB/RIRB pages, playback BDL page and the
            // contiguous playback buffer. Allocated once, before the driver is
            // published; never under GLOBAL_HDA at runtime (§1).
            let total_bytes = BDL_ENTRIES * BUF_SIZE;
            let total_pages = (total_bytes + PAGE_SIZE as usize - 1) / PAGE_SIZE as usize;

            let mut alloc = FRAME_ALLOCATOR.lock();
            let corb_phys = alloc.alloc_pages(1, PAGE_SIZE).ok()?;
            let rirb_phys = alloc.alloc_pages(1, PAGE_SIZE).ok()?;
            let bdl_phys = alloc.alloc_pages(1, PAGE_SIZE).ok()?;
            let buf_phys = alloc.alloc_pages(total_pages, PAGE_SIZE).ok()?;
            // Capture gets its own BDL page and cyclic buffer: the engine
            // writes into them while playback reads the other pair, so they
            // must never alias.
            let cap_bdl_phys = alloc.alloc_pages(1, PAGE_SIZE).ok()?;
            let cap_buf_phys = alloc.alloc_pages(total_pages, PAGE_SIZE).ok()?;
            drop(alloc);

            let corb = (HHDM_BASE.0 + corb_phys.0) as usize;
            let rirb = (HHDM_BASE.0 + rirb_phys.0) as usize;
            let bdl = (HHDM_BASE.0 + bdl_phys.0) as usize;
            let buffers = (HHDM_BASE.0 + buf_phys.0) as usize;
            let cap_bdl = (HHDM_BASE.0 + cap_bdl_phys.0) as usize;
            let cap_buffers = (HHDM_BASE.0 + cap_buf_phys.0) as usize;

            // Zero the rings and lay out the cyclic BDL: all descriptors are
            // always BUF_SIZE long, so the ring is described exactly once and
            // never rewritten at runtime (DESIGN §8).
            // SAFETY: the regions were just allocated above with at least
            // one page each (the buffers are `total_pages` pages), are
            // HHDM-mapped kernel memory and are not aliased by anything else.
            unsafe {
                core::ptr::write_bytes(corb as *mut u8, 0, PAGE_SIZE as usize);
                core::ptr::write_bytes(rirb as *mut u8, 0, PAGE_SIZE as usize);
                core::ptr::write_bytes(bdl as *mut u8, 0, PAGE_SIZE as usize);
                core::ptr::write_bytes(buffers as *mut u8, 0, total_bytes);
                core::ptr::write_bytes(cap_bdl as *mut u8, 0, PAGE_SIZE as usize);
                core::ptr::write_bytes(cap_buffers as *mut u8, 0, total_bytes);
            }
            for i in 0..BDL_ENTRIES {
                let entry_addr = buf_phys.0 + i as u64 * BUF_SIZE as u64;
                let cap_entry_addr = cap_buf_phys.0 + i as u64 * BUF_SIZE as u64;
                // SAFETY: `bdl`/`cap_bdl` are one DMA page each and 32 entries
                // * 16 bytes fit; `i < BDL_ENTRIES`.
                unsafe {
                    let entry = (bdl as *mut BdlEntry).add(i);
                    (*entry).addr_lo = entry_addr as u32;
                    (*entry).addr_hi = (entry_addr >> 32) as u32;
                    (*entry).len = BUF_SIZE as u32;
                    // IOC is bit 0 of the flags dword. Stream interrupts stay
                    // disabled (INTCTL = 0), so no completion bit is needed.
                    (*entry).flags = 0;

                    let centry = (cap_bdl as *mut BdlEntry).add(i);
                    (*centry).addr_lo = cap_entry_addr as u32;
                    (*centry).addr_hi = (cap_entry_addr >> 32) as u32;
                    (*centry).len = BUF_SIZE as u32;
                    (*centry).flags = 0;
                }
            }

            drv.corb = corb;
            drv.corb_phys = corb_phys.0;
            drv.rirb = rirb;
            drv.rirb_phys = rirb_phys.0;
            drv.playback = Stream {
                active: true,
                bdl,
                bdl_phys: bdl_phys.0,
                buffers,
                buffers_phys: buf_phys.0,
                cbl: total_bytes,
                buf_count: BDL_ENTRIES,
                applied: 0,
                running: false,
            };
            // The capture engine is only described once a converter was
            // found (`configure_codec`); the buffers/BDL exist either way so
            // the fields are never dangling.
            drv.capture = Stream {
                active: drv.in_stream.is_some(),
                bdl: cap_bdl,
                bdl_phys: cap_bdl_phys.0,
                buffers: cap_buffers,
                buffers_phys: cap_buf_phys.0,
                cbl: total_bytes,
                buf_count: BDL_ENTRIES,
                applied: 0,
                running: false,
            };

            // 7. Command rings (fixing D2/D3).
            if let Err(e) = drv.init_command_ring() {
                crate::println!("[hda] command ring init failed: {}", e.as_str());
                return None;
            }

            // 8. Probe every codec the controller reports and keep the first
            // that has a usable audio function group with an output
            // converter. A controller may expose several codecs (for example
            // one per HDMI pin); v1 drives the first usable one, and the
            // others stay enumerated-but-idle (see the report).
            let mut codecs = drv.codec_mask;
            let mut chosen: Option<u8> = None;
            while codecs != 0 {
                let cad = codecs.trailing_zeros() as u8;
                codecs &= codecs - 1;
                drv.cad = cad;
                drv.afg = None;
                drv.dac = None;
                drv.pin = None;
                drv.adc = None;
                drv.in_pin = None;
                let vendor = match drv.get_parameter(cad, 0, PARAM_VENDOR_ID) {
                    Ok(v) => v,
                    Err(e) => {
                        crate::println!("[hda] codec {} ping failed: {}", cad, e.as_str());
                        continue;
                    }
                };
                if vendor == 0 || vendor == 0xFFFF_FFFF {
                    crate::println!(
                        "[hda] codec {} ping failed ({}): {:#010x}",
                        cad,
                        HdaError::NoCodec.as_str(),
                        vendor
                    );
                    continue;
                }
                crate::println!("[hda] codec cad={} vendor={:#010x}", cad, vendor);

                // Codec discovery + converter/pin setup (DESIGN §5-§6, D7).
                if let Err(e) = drv.discover() {
                    crate::println!("[hda] codec {} discovery failed: {}", cad, e.as_str());
                    continue;
                }
                if let Err(e) = drv.configure_codec() {
                    crate::println!("[hda] codec {} converter/pin setup failed: {}", cad, e.as_str());
                    continue;
                }
                chosen = Some(cad);
                break;
            }
            let Some(cad) = chosen else {
                crate::println!("[hda] no usable codec (mask={:#06x})", drv.codec_mask);
                return None;
            };
            drv.cad = cad;

            // HDMI ELD: best effort, only on a display pin with a present,
            // ELD-capable sink. The blob is also exposed through the read-only
            // "HDMI ELD" BYTES mixer element (drivers/sound/hda.rs).
            if drv.pin_hdmi {
                let mut eld = [0u8; ELD_MAX_SIZE];
                let n = drv.read_eld_into(&mut eld);
                match parse_eld(&eld[..n]) {
                    Some(info) if n > 0 => crate::println!(
                        "[hda] eld ver={} conn={} sad={} spk={:#04x} monitor=\"{}\"",
                        info.version,
                        info.connection,
                        info.sad_count,
                        info.speaker_alloc,
                        core::str::from_utf8(&info.monitor_name[..info.monitor_name_len]).unwrap_or("?")
                    ),
                    _ => crate::println!("[hda] hdmi pin without ELD (no monitor or no ELD buffer)"),
                }
            }

            // Stream DMA (DESIGN §7-§8, D9/D6).
            if let Err(e) = drv.setup_playback_stream() {
                crate::println!("[hda] playback stream setup failed: {}", e.as_str());
                return None;
            }
            // Capture is best effort: a duplex codec exposes an input
            // converter, a playback-only one does not, and playback must
            // keep working either way.
            if drv.in_stream.is_some() && drv.adc.is_some() {
                if let Err(e) = drv.setup_capture_stream() {
                    crate::println!("[hda] capture stream setup failed: {}", e.as_str());
                }
            }
            drv.set_volume(DEFAULT_VOLUME);
            // Best effort: pin presence changes then reach the RIRB (which
            // discards unsolicited entries until an IRQ path exists).
            let _ = drv.enable_jack_unsol();

            // Codec bitmap is write-1-to-clear; drop the stale bits now that
            // enumeration is done (DESIGN §3 step 5).
            mmio_write16(mmio_virt, REG_STATESTS, drv.codec_mask);

            // Expose the same stream to user space through the ALSA sound
            // core (drivers/sound/hda.rs) as well as the legacy /dev/dsp
            // path. Registration touches only in-memory driver facts, no
            // device registers, so it runs before the driver is published
            // to GLOBAL_HDA (the mixer elements resolve the driver lazily
            // at ioctl time, when PCI init has stored it).
            crate::drivers::sound::hda::register_card(&drv);

            Some(drv)
        }

        /// Reset the controller link, ending in the operational state.
        ///
        /// CRST is a link-reset bit whose asserted level is 0: Linux's
        /// `snd_hdac_bus_enter_link_reset` clears it and waits for the
        /// read-back to become 0, `snd_hdac_bus_exit_link_reset` sets it and
        /// waits for GCTL to become nonzero, and `snd_hdac_bus_reset_link`
        /// fails with -EBUSY when GCTL still reads 0 ("controller not
        /// ready"). DESIGN D1's "must end at 1" is therefore correct; the
        /// skeleton's actual defect was the missing read-back waits. Pulse
        /// reset (enter, settle, exit) and finish with CRST set.
        fn reset_controller(&mut self) -> Result<(), HdaError> {
            let base = self.mmio_virt;
            // Enter link reset: CRST = 0, wait until it reads back 0.
            let gctl = mmio_read32(base, REG_GCTL);
            mmio_write32(base, REG_GCTL, gctl & !GCTL_CRST);
            self.poll_controller(REG_GCTL, GCTL_CRST, false)?;
            // Codec PLL settle: the spec asks for >= 100 us before leaving
            // reset. A bounded busy-wait is fine during single-core PCI
            // enumeration.
            for _ in 0..100_000 {
                core::hint::spin_loop();
            }
            // Exit link reset: CRST = 1, wait until GCTL is nonzero.
            let gctl = mmio_read32(base, REG_GCTL);
            mmio_write32(base, REG_GCTL, gctl | GCTL_CRST);
            self.poll_controller(REG_GCTL, GCTL_CRST, true)
        }

        /// Bounded poll of a 32-bit controller register until `(value & mask)`
        /// matches `set`.
        fn poll_controller(&self, off: u16, mask: u32, set: bool) -> Result<(), HdaError> {
            for _ in 0..REGISTER_TIMEOUT_SPINS {
                let value = mmio_read32(self.mmio_virt, off) & mask;
                if (value != 0) == set {
                    return Ok(());
                }
                core::hint::spin_loop();
            }
            Err(HdaError::Timeout)
        }

        /// Program CORB/RIRB (DESIGN §3 step 7, fixing D2/D3).
        fn init_command_ring(&mut self) -> Result<(), HdaError> {
            let base = self.mmio_virt;

            // CORB. The base registers mask off the low 7 bits: the rings are
            // page aligned, which frame allocations are.
            mmio_write32(base, REG_CORBLBASE, self.corb_phys as u32);
            mmio_write32(base, REG_CORBUBASE, (self.corb_phys >> 32) as u32);
            // Sizes encode entry counts (0 = 2, 1 = 16, 2 = 256), not
            // entries/2: the old `(256/2-1) = 127` selected nothing.
            mmio_write8(base, REG_CORBSIZE, SIZE_CODE_256);
            mmio_write16(base, REG_CORBWP, 0);
            // CORBRP reset: write 1, then 0 (the bit may not self-clear).
            mmio_write16(base, REG_CORBRP, CORBRP_RST);
            for _ in 0..REGISTER_TIMEOUT_SPINS {
                if (mmio_read16(base, REG_CORBRP) & CORBRP_RST) == 0 {
                    break;
                }
                core::hint::spin_loop();
            }
            mmio_write16(base, REG_CORBRP, 0);
            let mut corbrp_cleared = false;
            for _ in 0..REGISTER_TIMEOUT_SPINS {
                if mmio_read16(base, REG_CORBRP) == 0 {
                    corbrp_cleared = true;
                    break;
                }
                core::hint::spin_loop();
            }
            if !corbrp_cleared {
                return Err(HdaError::Timeout);
            }

            // RIRB.
            mmio_write32(base, REG_RIRBLBASE, self.rirb_phys as u32);
            mmio_write32(base, REG_RIRBUBASE, (self.rirb_phys >> 32) as u32);
            mmio_write8(base, REG_RIRBSIZE, SIZE_CODE_256);
            // RIRBWP is write-1-to-reset; the controller clears it to 0.
            mmio_write16(base, REG_RIRBWP, RIRBWP_RST);
            for _ in 0..REGISTER_TIMEOUT_SPINS {
                if (mmio_read16(base, REG_RIRBWP) & RIRBWP_RST) == 0 {
                    break;
                }
                core::hint::spin_loop();
            }
            mmio_write16(base, REG_RINTCNT, 1);

            // DMA enable last (DESIGN §3 step 7). No CPU interrupt: INTCTL is
            // never programmed, so INTx/MSI stay masked. RIRBCTL.IRQ_EN is
            // still set on purpose -- the response-interrupt status bit is the
            // completion counter that `wait_response` write-1-clears. With
            // IRQ_EN clear, a controller (QEMU's included) stops feeding CORB
            // entries once `RINTCNT` responses have arrived, because the
            // counter is only reset by clearing that status.
            mmio_write8(base, REG_CORBCTL, CORBCTL_RUN);
            mmio_write8(base, REG_RIRBCTL, RIRBCTL_DMA_EN | RIRBCTL_IRQ_EN);
            Ok(())
        }

        /// Encode and queue one verb (DESIGN §4, fixing D5).
        ///
        /// Both payload forms share one layout: the 12-bit verb starts at bit
        /// 8 of the command's low 20-bit field, so an 8-bit-payload verb
        /// (0x7xx) writes its payload into bits 7:0 and a 16-bit-payload verb
        /// (0x2xx/0x3xx) fills bits 15:0. The codec distinguishes the forms
        /// from the verb's high nibble.
        fn send_verb(
            &mut self,
            cad: u8,
            nid: u8,
            verb: u16,
            payload: u16,
        ) -> Result<(), HdaError> {
            let command = ((cad as u32) << 28)
                | ((nid as u32) << 20)
                | ((verb as u32) << 8)
                | payload as u32;

            // Mirror the controller's write pointer: it is the source of
            // truth and a reset may have moved it. The controller consumes
            // (read pointer + 1), so the entry is written *after* incrementing.
            let hw_wp = mmio_read16(self.mmio_virt, REG_CORBWP) as usize % CORB_SIZE;
            let wp = (hw_wp + 1) % CORB_SIZE;
            // SAFETY: `self.corb` is a page-sized DMA ring allocated in
            // init_pci and `wp < CORB_SIZE` (256 entries * 8 bytes fit in the
            // page), so the entry is in bounds and 8-byte aligned.
            unsafe {
                let entry = (self.corb as *mut CorbEntry).add(wp);
                (*entry).dword0 = command;
                (*entry).dword1 = 0;
            }
            mmio_write16(self.mmio_virt, REG_CORBWP, wp as u16);
            self.corb_wp = wp;
            Ok(())
        }

        /// Bounded wait for one RIRB response (DESIGN §4). Unsolicited
        /// responses (response-ex bit 0, e.g. a jack-presence change) are
        /// not replies to our verb: they are consumed and discarded so they
        /// can never be returned as the answer to a command.
        fn wait_response(&mut self) -> Result<u32, HdaError> {
            for _ in 0..COMMAND_TIMEOUT_SPINS {
                let hw_wp = (mmio_read16(self.mmio_virt, REG_RIRBWP) & 0xFF) as usize;
                if hw_wp != self.rirb_wp {
                    // RIRBWP names the last entry written; advance our read
                    // pointer before reading it, exactly like the CORB side.
                    self.rirb_wp = (self.rirb_wp + 1) % RIRB_SIZE;
                    // SAFETY: `self.rirb` is a page-sized DMA ring from
                    // init_pci and `rirb_wp < RIRB_SIZE` (256 * 8 bytes fit),
                    // so both response dwords are in bounds and readable;
                    // volatile keeps the DMA-written values fresh.
                    let (response, resp_ex) = unsafe {
                        let entry = (self.rirb
                            + self.rirb_wp * core::mem::size_of::<RirbEntry>())
                            as *const u32;
                        (entry.read_volatile(), entry.add(1).read_volatile())
                    };
                    // Write-1-clear the response status: this resets the
                    // controller's response counter so CORB keeps flowing
                    // (see init_command_ring). No interrupt is delivered.
                    mmio_write8(
                        self.mmio_virt,
                        REG_RIRBSTS,
                        RIRBSTS_IRQ | RIRBSTS_OVERRUN,
                    );
                    if resp_ex & 1 != 0 {
                        // Unsolicited response: keep waiting for the reply.
                        continue;
                    }
                    return Ok(response);
                }
                core::hint::spin_loop();
            }
            // Drop anything still in flight so a later command does not
            // consume a stale response as its own.
            self.rirb_wp = (mmio_read16(self.mmio_virt, REG_RIRBWP) & 0xFF) as usize;
            Err(HdaError::Timeout)
        }

        fn get_parameter(&mut self, cad: u8, nid: u8, param: u8) -> Result<u32, HdaError> {
            self.send_verb(cad, nid, VERB_GET_PARAMETER, param as u16)?;
            match self.wait_response() {
                Ok(v) => Ok(v),
                Err(HdaError::Timeout) => {
                    // `wait_response` resynchronised RIRBWP before failing, so
                    // one retry cannot consume a stale response. A single lost
                    // response must not fail codec discovery for good.
                    self.send_verb(cad, nid, VERB_GET_PARAMETER, param as u16)?;
                    self.wait_response()
                }
                Err(e) => Err(e),
            }
        }

        fn set_verb(
            &mut self,
            cad: u8,
            nid: u8,
            verb: u16,
            payload: u16,
        ) -> Result<u32, HdaError> {
            self.send_verb(cad, nid, verb, payload)?;
            match self.wait_response() {
                Ok(v) => Ok(v),
                Err(HdaError::Timeout) => {
                    self.send_verb(cad, nid, verb, payload)?;
                    self.wait_response()
                }
                Err(e) => Err(e),
            }
        }

        /// Walk root -> function group -> converter/pin (DESIGN §5, D7).
        fn discover(&mut self) -> Result<(), HdaError> {
            let cad = self.cad;

            // Root node: parameter 0x04 packs (first node << 8) | count.
            let root = self.get_parameter(cad, 0, PARAM_NODE_COUNT)?;
            let (first, count) = ((root >> 8) & 0xFF, root & 0xFF);
            let mut afg = None;
            let mut fallback = None;
            for i in 0..count {
                let nid = (first + i) as u8;
                if nid == 0 {
                    continue;
                }
                if fallback.is_none() {
                    fallback = Some(nid);
                }
                // Function groups answer GET_PARAMETER(0x05) with their type;
                // they do not implement widget capabilities.
                let ftype = self
                    .get_parameter(cad, nid, PARAM_FUNCTION_TYPE)
                    .unwrap_or(0);
                if ftype & 0xFF == FUNCTION_TYPE_AUDIO {
                    afg = Some(nid);
                    break;
                }
            }
            let afg = afg.or(fallback).ok_or(HdaError::NoFunctionGroup)?;
            self.afg = Some(afg);

            let children = self.get_parameter(cad, afg, PARAM_NODE_COUNT)?;
            let (first, count) = ((children >> 8) & 0xFF, children & 0xFF);

            // Pass 1: every output converter is a playback DAC. A codec may
            // have several (analog, HDMI, ...); the pin decides which one is
            // actually used.
            let mut dacs = [0u8; 32];
            let mut ndacs = 0usize;
            for i in 0..count {
                let nid = (first + i) as u8;
                let caps = self
                    .get_parameter(cad, nid, PARAM_WIDGET_CAPABILITIES)
                    .unwrap_or(0);
                if (caps >> 20) & 0xF == WIDGET_TYPE_AUDIO_OUT && ndacs < dacs.len() {
                    dacs[ndacs] = nid;
                    ndacs += 1;
                }
            }
            if ndacs == 0 {
                return Err(HdaError::NoOutputConverter);
            }

            // Pass 2: pair each connected pin with the converter it names,
            // preferring line-out over speaker/headphone over HDMI by
            // CONFIG_DEFAULT. Pairing (instead of taking the first DAC and
            // hoping a pin connects to it) is what lets an HDMI pin select
            // the HDMI converter on a codec with several DACs.
            let mut best: Option<(u32, u8, u8, bool)> = None;
            for i in 0..count {
                let nid = (first + i) as u8;
                let caps = self
                    .get_parameter(cad, nid, PARAM_WIDGET_CAPABILITIES)
                    .unwrap_or(0);
                if (caps >> 20) & 0xF != WIDGET_TYPE_PIN {
                    continue;
                }
                let config = self
                    .set_verb(cad, nid, VERB_GET_CONFIG_DEFAULT, 0)
                    .unwrap_or(0);
                // Bits 31:30: 0 = jack, 1 = no physical connection,
                // 2 = fixed function, 3 = both.
                if config >> 30 == 1 {
                    continue;
                }
                let device = (config >> 20) & 0xF;
                let score = match device {
                    0 => 4, // line out
                    1 => 3, // speaker
                    2 => 2, // headphone
                    3 => 1, // HDMI / digital out
                    _ => 0,
                };
                // An HDMI pin is either classified as digital out by the
                // config default or advertises AC_PINCAP_HDMI; either is
                // enough to offer the ELD element.
                let pin_cap = self
                    .get_parameter(cad, nid, PARAM_PIN_CAPABILITIES)
                    .unwrap_or(0);
                let hdmi = device == 3 || pin_cap & PINCAP_HDMI != 0;
                let mut connected = None;
                for j in 0..ndacs {
                    if self.pin_connects_to(cad, nid, dacs[j])? {
                        connected = Some(dacs[j]);
                        break;
                    }
                }
                let Some(connected) = connected else {
                    continue;
                };
                if best.map(|(s, _, _, _)| score > s).unwrap_or(true) {
                    best = Some((score, nid, connected, hdmi));
                }
            }
            let (_, pin, dac, hdmi) = best.ok_or(HdaError::NoPinComplex)?;
            self.dac = Some(dac);
            self.pin = Some(pin);
            self.pin_hdmi = hdmi;

            // Capture pass: the first audio-in converter, then the input pin
            // that feeds it. Direction matters: the ADC's connection list
            // names its source (the pin), unlike the playback pin whose list
            // names the DAC. Best effort -- a playback-only codec simply has
            // no ADC, and playback must not fail for that.
            let mut adc = None;
            for i in 0..count {
                let nid = (first + i) as u8;
                let caps = self
                    .get_parameter(cad, nid, PARAM_WIDGET_CAPABILITIES)
                    .unwrap_or(0);
                if (caps >> 20) & 0xF == WIDGET_TYPE_AUDIO_IN {
                    adc = Some(nid);
                    break;
                }
            }
            let mut in_pin = None;
            let mut in_score = 0;
            if let Some(adc_nid) = adc {
                for i in 0..count {
                    let nid = (first + i) as u8;
                    let caps = self
                        .get_parameter(cad, nid, PARAM_WIDGET_CAPABILITIES)
                        .unwrap_or(0);
                    if (caps >> 20) & 0xF != WIDGET_TYPE_PIN {
                        continue;
                    }
                    let config = self
                        .set_verb(cad, nid, VERB_GET_CONFIG_DEFAULT, 0)
                        .unwrap_or(0);
                    if config >> 30 == 1 {
                        continue;
                    }
                    let device = (config >> 20) & 0xF;
                    // Line in is the usual capture source; mic in next.
                    let score = match device {
                        0 => 2,  // line in
                        0xA => 3, // mic in
                        _ => 0,
                    };
                    if !matches!(self.pin_connects_to(cad, adc_nid, nid), Ok(true)) {
                        continue;
                    }
                    if in_pin.is_none() || score > in_score {
                        in_pin = Some(nid);
                        in_score = score;
                    }
                }
            }
            self.adc = adc;
            self.in_pin = in_pin;
            crate::println!(
                "[hda] codec cad={} afg={} dac={} pin={} adc={} in_pin={}",
                cad,
                afg,
                dac,
                pin,
                self.adc.map(|n| n as i32).unwrap_or(-1),
                self.in_pin.map(|n| n as i32).unwrap_or(-1)
            );
            Ok(())
        }

        /// True when `pin`'s connection list contains `dac` (DESIGN §5 step 3).
        fn pin_connects_to(&mut self, cad: u8, pin: u8, dac: u8) -> Result<bool, HdaError> {
            let len = self.get_parameter(cad, pin, PARAM_CONNECTION_LIST_LEN)?;
            let count = len & 0x7F;
            let long_form = len & 0x80 != 0;
            for i in 0..count {
                self.send_verb(cad, pin, VERB_GET_CONNECTION_LIST_ENTRY, i as u16)?;
                let response = self.wait_response()?;
                // One response packs 4 short entries (2 long ones); entry `i`
                // lives in the matching byte/halfword.
                let entry = if long_form {
                    (response >> ((i % 2) * 16)) & 0xFFFF
                } else {
                    (response >> ((i % 4) * 8)) & 0xFF
                };
                if entry == dac as u32 {
                    return Ok(true);
                }
            }
            Ok(false)
        }

        /// Power up and configure converter + pin (DESIGN §6, D7).
        fn configure_codec(&mut self) -> Result<(), HdaError> {
            let cad = self.cad;
            let afg = self.afg.ok_or(HdaError::NoFunctionGroup)?;
            let dac = self.dac.ok_or(HdaError::NoOutputConverter)?;
            let pin = self.pin.ok_or(HdaError::NoPinComplex)?;
            let out_stream = self.out_stream.ok_or(HdaError::NoStream)?;
            let tag = (out_stream as u16 + 1) << 4;

            // D0 for the function group and both widgets (D3 is the power-on
            // default on real codecs; QEMU ignores it).
            self.set_verb(cad, afg, VERB_SET_POWER_STATE, 0)?;
            self.set_verb(cad, dac, VERB_SET_POWER_STATE, 0)?;
            self.set_verb(cad, pin, VERB_SET_POWER_STATE, 0)?;

            self.set_verb(cad, dac, VERB_SET_STREAM_FORMAT, FORMAT_48K_16_2CH)?;
            // The converter's stream tag (payload bits 7:4) must match the
            // stream descriptor's SD_CTL tag or the codec never requests
            // data; channel 0.
            self.set_verb(cad, dac, VERB_SET_CHANNEL_STREAMID, tag)?;
            self.set_verb(cad, pin, VERB_SET_CHANNEL_STREAMID, tag)?;
            self.set_verb(cad, pin, VERB_SET_PIN_WIDGET_CONTROL, PIN_CTL_OUT_ENABLE)?;

            self.apply_amps()?;

            // Capture path (best effort: playback must not depend on it).
            // Tag = in_stream + 1; with ISS > 0 the playback tag is ISS + 1
            // >= 2, so the two streams never share a tag.
            if let (Some(adc), Some(in_stream)) = (self.adc, self.in_stream) {
                let in_tag = ((in_stream as u16) + 1) << 4;
                let _ = self.set_verb(cad, adc, VERB_SET_POWER_STATE, 0);
                let _ = self.set_verb(cad, adc, VERB_SET_STREAM_FORMAT, FORMAT_48K_16_2CH);
                let _ = self.set_verb(cad, adc, VERB_SET_CHANNEL_STREAMID, in_tag);
                if let Some(in_pin) = self.in_pin {
                    let _ = self.set_verb(cad, in_pin, VERB_SET_POWER_STATE, 0);
                    let _ = self.set_verb(cad, in_pin, VERB_SET_CHANNEL_STREAMID, in_tag);
                    let _ = self.set_verb(cad, in_pin, VERB_SET_PIN_WIDGET_CONTROL, PIN_CTL_IN_ENABLE);
                }
                // Input amp (bit 14), both channels, 0 dB gain.
                let payload = AMP_SET_INPUT | AMP_SET_LEFT | AMP_SET_RIGHT;
                let _ = self.set_verb(cad, adc, VERB_SET_AMP_GAIN_MUTE, payload);
            }

            // Best effort read-back (some widgets have no output amp).
            if let Ok(value) = self.set_verb(cad, dac, VERB_GET_AMP_GAIN_MUTE, AMP_GET_OUTPUT_LEFT) {
                crate::println!("[hda] dac amp readback={:#06x}", value);
            }
            Ok(())
        }

        /// Apply `volume`/`muted` to the DAC and pin output amps.
        fn apply_amps(&mut self) -> Result<(), HdaError> {
            let cad = self.cad;
            let mute = if self.muted { AMP_MUTE } else { 0 };
            // Output amp, index 0, both channels, gain.
            let payload =
                AMP_SET_OUTPUT | AMP_SET_LEFT | AMP_SET_RIGHT | mute | amp_gain(self.volume);
            if let Some(dac) = self.dac {
                self.set_verb(cad, dac, VERB_SET_AMP_GAIN_MUTE, payload)?;
            }
            if let Some(pin) = self.pin {
                self.set_verb(cad, pin, VERB_SET_AMP_GAIN_MUTE, payload)?;
            }
            Ok(())
        }

        /// Set playback volume (0..=100) on the DAC and pin output amps.
        pub fn set_volume(&mut self, volume: u8) {
            self.ensure_powered();
            self.volume = volume.min(100);
            // Best effort: a codec without an amp simply ignores the verb.
            let _ = self.apply_amps();
        }

        /// Mute or unmute the playback amps.
        pub fn mute(&mut self, muted: bool) {
            self.ensure_powered();
            self.muted = muted;
            let _ = self.apply_amps();
        }

        /// Wake the function group and every widget we talk to from D3.
        /// Real codecs power up in D3; QEMU ignores power states, so this is
        /// a no-op there but required before a verb on hardware.
        fn ensure_powered(&mut self) {
            if self.power_state == 0 {
                return;
            }
            let cad = self.cad;
            let nodes = [self.afg, self.dac, self.pin, self.adc, self.in_pin];
            for node in nodes.into_iter().flatten() {
                let _ = self.set_verb(cad, node, VERB_SET_POWER_STATE, 0);
            }
            self.power_state = 0;
        }

        /// Park the codec in D3 when no stream is running. Public for a
        /// future runtime-PM hook: the legacy streams run from init until an
        /// ALSA session stops them, and the next verb-bearing call wakes the
        /// codec again through `ensure_powered`.
        pub fn power_down_when_idle(&mut self) {
            if self.playback.running || self.capture.running {
                return;
            }
            if let Some(afg) = self.afg {
                let _ = self.set_verb(self.cad, afg, VERB_SET_POWER_STATE, 3);
            }
            self.power_state = 3;
        }

        /// Presence detect of the output pin: bit 31 of the pin-sense
        /// response is HDA's presence-detect bit. A codec without pin sense
        /// (or a timed-out verb) reports "connected" rather than muting
        /// audio on a guess.
        pub fn jack_present(&mut self) -> bool {
            self.ensure_powered();
            let Some(pin) = self.pin else { return true };
            match self.set_verb(self.cad, pin, VERB_GET_PIN_SENSE, 0) {
                Ok(v) => v & 0x8000_0000 != 0,
                Err(_) => true,
            }
        }

        /// Ask the pin to send an unsolicited response on presence change.
        /// The controller has no IRQ handler in this kernel (INTCTL is never
        /// programmed), so the response is only observable by polling the
        /// RIRB; the enable is still useful for a future interrupt path and
        /// costs one verb. Returns whether the verb was answered.
        pub fn enable_jack_unsol(&mut self) -> bool {
            let Some(pin) = self.pin else { return false };
            // AC_USRSP_EN (bit 7) | tag 1.
            self.set_verb(self.cad, pin, VERB_SET_UNSOLICITED_ENABLE, 0x0081).is_ok()
        }

        /// ELD buffer size in bytes for an HDMI pin, from GET_HDMI_DIP_SIZE
        /// bits 15:8 (the field hda_eld.c reads), clamped to `ELD_MAX_SIZE`.
        /// None when the pin is not HDMI, is unplugged without a valid ELD,
        /// or the verb times out.
        fn eld_buffer_size(&mut self) -> Option<usize> {
            if !self.pin_hdmi {
                return None;
            }
            let pin = self.pin?;
            let sense = self.set_verb(self.cad, pin, VERB_GET_PIN_SENSE, 0).ok()?;
            // Presence and ELD valid: an unplugged HDMI pin has neither.
            if sense & PINSENSE_PRESENCE == 0 || sense & PINSENSE_ELDV == 0 {
                return None;
            }
            match self.set_verb(self.cad, pin, VERB_GET_HDMI_DIP_SIZE, 0) {
                Ok(v) => {
                    let size = ((v >> 8) & 0xFF) as usize;
                    if size == 0 { None } else { Some(size.min(ELD_MAX_SIZE)) }
                }
                Err(_) => None,
            }
        }

        /// Read the HDMI ELD into `out` (zero-padded) and return its length.
        /// Each GET_HDMI_ELDD response carries one ELD byte in bits 7:0 with
        /// bit 31 as its valid flag. Bounded: at most `ELD_MAX_SIZE` verbs,
        /// each under the driver's verb timeout, so a wedged codec cannot
        /// hang the caller.
        pub fn read_eld_into(&mut self, out: &mut [u8]) -> usize {
            out.fill(0);
            // A verb on a parked codec (D3) may time out; wake it first.
            self.ensure_powered();
            let Some(size) = self.eld_buffer_size() else { return 0 };
            let Some(pin) = self.pin else { return 0 };
            let size = size.min(out.len());
            for i in 0..size {
                match self.set_verb(self.cad, pin, VERB_GET_HDMI_ELDD, i as u16) {
                    Ok(v) => {
                        if i == 0 && v & (1 << 31) == 0 {
                            // ELD not valid after all: keep the buffer zeroed.
                            out.fill(0);
                            return 0;
                        }
                        out[i] = (v & 0xFF) as u8;
                    }
                    Err(_) => {
                        out.fill(0);
                        return 0;
                    }
                }
            }
            size
        }

        /// Reset and program the playback stream descriptor (DESIGN §7-§8).
        fn setup_playback_stream(&mut self) -> Result<(), HdaError> {
            let index = self.out_stream.ok_or(HdaError::NoStream)?;
            let base = self.stream_base(index).ok_or(HdaError::NoStream)?;

            // 1. Stream reset protocol: SRST set, read back 1, clear, read
            //    back 0 (D9).
            mmio_write32(base, REG_SD_CTL, SD_CTL_STREAM_RESET);
            if !poll_stream(base, SD_CTL_STREAM_RESET, true) {
                return Err(HdaError::Timeout);
            }
            mmio_write32(base, REG_SD_CTL, 0);
            if !poll_stream(base, SD_CTL_STREAM_RESET, false) {
                return Err(HdaError::Timeout);
            }

            // 2. Descriptor registers.
            mmio_write32(base, REG_SD_BDLPL, self.playback.bdl_phys as u32);
            mmio_write32(base, REG_SD_BDLPU, (self.playback.bdl_phys >> 32) as u32);
            mmio_write32(base, REG_SD_CBL, self.playback.cbl as u32);
            mmio_write8(base, REG_SD_LVI, (self.playback.buf_count - 1) as u8);
            mmio_write16(base, REG_SD_FORMAT, FORMAT_48K_16_2CH);

            // 3. Run. SD_CTL bits 23:20 carry the stream tag, which must equal
            //    the converter's SET_CHANNEL_STREAMID tag.
            let tag = index as u32 + 1;
            mmio_write32(
                base,
                REG_SD_CTL,
                (tag << SD_CTL_STREAM_TAG_SHIFT) | SD_CTL_RUN | SD_CTL_IOCE,
            );
            self.playback.running = true;
            crate::println!(
                "[hda] stream idx={} tag={} fmt={:#06x} cbl={} bdl_entries={}",
                index,
                tag,
                FORMAT_48K_16_2CH,
                self.playback.cbl,
                self.playback.buf_count
            );
            Ok(())
        }

        /// Reset and program the capture stream descriptor: the mirror of
        /// `setup_playback_stream` on the first input stream.
        fn setup_capture_stream(&mut self) -> Result<(), HdaError> {
            let index = self.in_stream.ok_or(HdaError::NoStream)?;
            let base = self.stream_base(index).ok_or(HdaError::NoStream)?;

            mmio_write32(base, REG_SD_CTL, SD_CTL_STREAM_RESET);
            if !poll_stream(base, SD_CTL_STREAM_RESET, true) {
                return Err(HdaError::Timeout);
            }
            mmio_write32(base, REG_SD_CTL, 0);
            if !poll_stream(base, SD_CTL_STREAM_RESET, false) {
                return Err(HdaError::Timeout);
            }

            mmio_write32(base, REG_SD_BDLPL, self.capture.bdl_phys as u32);
            mmio_write32(base, REG_SD_BDLPU, (self.capture.bdl_phys >> 32) as u32);
            mmio_write32(base, REG_SD_CBL, self.capture.cbl as u32);
            mmio_write8(base, REG_SD_LVI, (self.capture.buf_count - 1) as u8);
            mmio_write16(base, REG_SD_FORMAT, FORMAT_48K_16_2CH);

            let tag = index as u32 + 1;
            mmio_write32(
                base,
                REG_SD_CTL,
                (tag << SD_CTL_STREAM_TAG_SHIFT) | SD_CTL_RUN | SD_CTL_IOCE,
            );
            self.capture.running = true;
            crate::println!(
                "[hda] capture stream idx={} tag={} cbl={} bdl_entries={}",
                index,
                tag,
                self.capture.cbl,
                self.capture.buf_count
            );
            Ok(())
        }

        pub fn stream_base(&self, index: u8) -> Option<u64> {
            if index as usize >= MAX_STREAMS {
                return None;
            }
            Some(self.mmio_virt + REG_STREAM_BASE + index as u64 * REG_STREAM_STRIDE)
        }

        /// Queue playback data into the cyclic DMA ring (DESIGN §8, fixing D6).
        ///
        /// Returns the number of bytes accepted. The hardware read position is
        /// SD_LPIB; CBL is the ring length, not a position (the old defect).
        /// One `BUF_SIZE` of the ring is kept free as slack so a descriptor the
        /// DMA engine is reading is never overwritten while the position is
        /// stale.
        pub fn write_stream(&mut self, data: &[u8]) -> Result<usize, u64> {
            if !self.playback.active || data.is_empty() {
                return Ok(0);
            }
            self.ensure_powered();
            let Some(index) = self.out_stream else {
                return Ok(0);
            };
            let Some(base) = self.stream_base(index) else {
                return Ok(0);
            };
            let cbl = self.playback.cbl;
            if cbl == 0 {
                return Ok(0);
            }

            // LPIB bit 31 is a FIFO-wrap flag on some controllers; the low 31
            // bits are the byte position (HDA spec §3.3.41).
            let pos = (mmio_read32(base, REG_SD_LPIB) as usize & 0x7FFF_FFFF) % cbl;
            let appl = self.playback.applied % cbl;
            // Occupancy: bytes handed to the device (appl) that the DMA
            // engine has not played yet (pos). Its complement is free ring
            // space; subtracting the slack keeps the descriptor under the
            // read pointer untouched.
            let used = (appl + cbl - pos) % cbl;
            let writable = (cbl - used).saturating_sub(BUF_SIZE);
            if writable == 0 {
                return Ok(0);
            }
            let count = writable.min(data.len());
            let offset = appl;
            let first = count.min(cbl - offset);
            // SAFETY: `playback.buffers` is the contiguous DMA buffer of `cbl`
            // bytes allocated in init_pci (BDL_ENTRIES * BUF_SIZE, 16 pages).
            // `offset + first <= cbl`; the wrapped remainder starts at 0 and is
            // `count - first <= cbl` bytes. Source and destination do not
            // overlap (the DMA buffer is kernel memory).
            unsafe {
                core::ptr::copy_nonoverlapping(
                    data.as_ptr(),
                    (self.playback.buffers + offset) as *mut u8,
                    first,
                );
                if first < count {
                    core::ptr::copy_nonoverlapping(
                        data.as_ptr().add(first),
                        self.playback.buffers as *mut u8,
                        count - first,
                    );
                }
            }
            // No BDL length or LVI rewrite: every descriptor always spans
            // BUF_SIZE, so the ring is fully described once (DESIGN §8).
            self.playback.applied = self.playback.applied.wrapping_add(count);
            Ok(count)
        }

        /// Drain captured PCM from the capture DMA ring.
        ///
        /// Polled like playback: the engine runs continuously and the read
        /// pointer is `capture.applied`. SD_LPIB is the engine's write
        /// position, so the bytes available are the ring distance between
        /// them. No wait is performed here -- this runs under `GLOBAL_HDA`
        /// (a spinlock), so a caller that wants to block retries in user
        /// space or waits in the PCM core, whose waits are bounded.
        pub fn read_stream(&mut self, buf: &mut [u8]) -> Result<usize, u64> {
            if !self.capture.active || buf.is_empty() {
                return Ok(0);
            }
            self.ensure_powered();
            let Some(index) = self.in_stream else {
                return Ok(0);
            };
            let Some(base) = self.stream_base(index) else {
                return Ok(0);
            };
            let cbl = self.capture.cbl;
            if cbl == 0 {
                return Ok(0);
            }
            // LPIB bit 31 is a FIFO-wrap flag; the low bits are the byte
            // position the engine has written (HDA spec §3.3.41).
            let pos = (mmio_read32(base, REG_SD_LPIB) as usize & 0x7FFF_FFFF) % cbl;
            let rd = self.capture.applied % cbl;
            let avail = (pos + cbl - rd) % cbl;
            if avail == 0 {
                return Ok(0);
            }
            let count = avail.min(buf.len());
            let first = count.min(cbl - rd);
            // SAFETY: `capture.buffers` is the contiguous DMA buffer of `cbl`
            // bytes allocated in init_pci; `rd + first <= cbl` and the
            // wrapped remainder is `count - first <= cbl` bytes from offset
            // 0. The destination is the caller's slice of `count` bytes.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (self.capture.buffers + rd) as *const u8,
                    buf.as_mut_ptr(),
                    first,
                );
                if first < count {
                    core::ptr::copy_nonoverlapping(
                        self.capture.buffers as *const u8,
                        buf.as_mut_ptr().add(first),
                        count - first,
                    );
                }
            }
            self.capture.applied = self.capture.applied.wrapping_add(count);
            Ok(count)
        }

        /// Bytes handed to the playback engine but not yet played.
        fn playback_queued(&self) -> usize {
            let Some(index) = self.out_stream else { return 0 };
            let Some(base) = self.stream_base(index) else { return 0 };
            let cbl = self.playback.cbl;
            if cbl == 0 {
                return 0;
            }
            let pos = (mmio_read32(base, REG_SD_LPIB) as usize & 0x7FFF_FFFF) % cbl;
            let appl = self.playback.applied % cbl;
            (appl + cbl - pos) % cbl
        }

        /// OSS SNDCTL_DSP_GETOSPACE numbers: (fragments free, fragstotal,
        /// fragsize, bytes free) for the playback ring.
        pub fn playback_space(&self) -> (u32, u32, u32, u32) {
            let free = self.playback.cbl.saturating_sub(self.playback_queued());
            ((free / BUF_SIZE) as u32, BDL_ENTRIES as u32, BUF_SIZE as u32, free as u32)
        }

        /// OSS SNDCTL_DSP_GETISPACE numbers for the capture ring.
        pub fn capture_space(&self) -> (u32, u32, u32, u32) {
            let Some(index) = self.in_stream else { return (0, 0, 0, 0) };
            let Some(base) = self.stream_base(index) else { return (0, 0, 0, 0) };
            let cbl = self.capture.cbl;
            if cbl == 0 {
                return (0, 0, 0, 0);
            }
            let pos = (mmio_read32(base, REG_SD_LPIB) as usize & 0x7FFF_FFFF) % cbl;
            let rd = self.capture.applied % cbl;
            let ready = (pos + cbl - rd) % cbl;
            ((ready / BUF_SIZE) as u32, BDL_ENTRIES as u32, BUF_SIZE as u32, ready as u32)
        }

        /// OSS SNDCTL_DSP_GETOPTR: count_info { bytes, blocks, ptr }.
        pub fn playback_ptr(&self) -> (u32, u32, u32) {
            let bytes = self.playback.applied;
            let ptr = self
                .out_stream
                .and_then(|i| self.stream_base(i))
                .map(|b| mmio_read32(b, REG_SD_LPIB))
                .unwrap_or(0);
            (bytes as u32, (bytes / 512) as u32, ptr)
        }

        /// OSS SNDCTL_DSP_GETIPTR for the capture ring.
        pub fn capture_ptr(&self) -> (u32, u32, u32) {
            let bytes = self.capture.applied;
            let ptr = self
                .in_stream
                .and_then(|i| self.stream_base(i))
                .map(|b| mmio_read32(b, REG_SD_LPIB))
                .unwrap_or(0);
            (bytes as u32, (bytes / 512) as u32, ptr)
        }
    }

    /// Parsed fixed fields of an ELD (CEA-861 layout, see the ELD header in
    /// Linux's include/drm/drm_eld.h): header at 0, baseline at 4, monitor
    /// name at 20, SADs after it.
    pub struct EldInfo {
        pub version: u8,
        pub monitor_name: [u8; 16],
        pub monitor_name_len: usize,
        pub sad_count: usize,
        /// 0 = HDMI, 1 = DisplayPort.
        pub connection: u8,
        pub speaker_alloc: u8,
    }

    /// Parse the fixed ELD fields. None when the buffer is shorter than the
    /// fixed block, the version is not a known one (2 = CEA-861D, 31 =
    /// partial/canned), or the monitor-name length exceeds the 16-byte max.
    pub fn parse_eld(eld: &[u8]) -> Option<EldInfo> {
        if eld.len() < 20 {
            return None;
        }
        let version = (eld[0] >> 3) & 0x1F;
        if version != 2 && version != 31 {
            return None;
        }
        let mnl = (eld[4] & 0x1F) as usize;
        if mnl > 16 {
            return None;
        }
        let mut monitor_name = [0u8; 16];
        let avail = eld.len().saturating_sub(20).min(mnl);
        monitor_name[..avail].copy_from_slice(&eld[20..20 + avail]);
        Some(EldInfo {
            version,
            monitor_name,
            monitor_name_len: avail,
            sad_count: ((eld[5] >> 4) & 0xF) as usize,
            connection: (eld[5] >> 2) & 0x3,
            speaker_alloc: eld[7] & 0x7F,
        })
    }

    pub static GLOBAL_HDA: crate::sync::spinlock::SpinLock<Option<HdaDriver>> =
        crate::sync::spinlock::SpinLock::new(None);
    pub static HDA_PRESENT: AtomicBool = AtomicBool::new(false);
}

pub use hda::GLOBAL_HDA;
pub use hda::HDA_PRESENT;

pub mod vfs_node {
    pub fn pcspeaker_write(buf: &[u8]) -> Result<usize, u64> {
        if buf.len() >= 4 {
            let freq = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
            super::pcspeaker::play_tone(freq);
            Ok(buf.len())
        } else if buf.len() >= 2 {
            let freq = u16::from_le_bytes([buf[0], buf[1]]) as u32;
            super::pcspeaker::play_tone(freq);
            Ok(buf.len())
        } else if !buf.is_empty() && buf[0] == 0 {
            super::pcspeaker::stop_tone();
            Ok(buf.len())
        } else {
            Ok(buf.len())
        }
    }

    pub fn dsp_write(buf: &[u8]) -> Result<usize, u64> {
        // Prefer the HDA controller when one was brought up. The AC97
        // legacy path below is untouched when HDA is absent (the default
        // QEMU configuration), so existing audio tests keep their device.
        if super::hda::HDA_PRESENT.load(core::sync::atomic::Ordering::Relaxed) {
            return hda_write_stream(buf);
        }
        let mut guard = super::ac97::GLOBAL_AC97.lock();
        if let Some(ac97) = guard.as_mut() {
            ac97.write_pcm_samples(buf)
        } else {
            Ok(buf.len())
        }
    }

    pub fn dsp_read(buf: &mut [u8]) -> Result<usize, u64> {
        // Mirror dsp_write: the controller that drives playback also owns
        // capture when one was brought up.
        if super::hda::HDA_PRESENT.load(core::sync::atomic::Ordering::Relaxed) {
            return hda_read_stream(buf);
        }
        let mut guard = super::ac97::GLOBAL_AC97.lock();
        if let Some(ac97) = guard.as_mut() {
            ac97.read_pcm_samples(buf)
        } else {
            Ok(0)
        }
    }

    pub fn hda_write_stream(buf: &[u8]) -> Result<usize, u64> {
        let mut guard = super::hda::GLOBAL_HDA.lock();
        if let Some(hda) = guard.as_mut() {
            hda.write_stream(buf)
        } else {
            Ok(buf.len())
        }
    }

    pub fn hda_read_stream(buf: &mut [u8]) -> Result<usize, u64> {
        let mut guard = super::hda::GLOBAL_HDA.lock();
        if let Some(hda) = guard.as_mut() {
            hda.read_stream(buf)
        } else {
            Ok(0)
        }
    }

    pub fn hda_ioctl(cmd: u64, arg: u64) -> u64 {
        use crate::memory::space::validate_user_write_range;
        let masked = cmd & 0xFFFF;

        // ---- device-specific OSS controls: answer from the HDA driver ----
        //
        // These used to be served by dsp_ioctl's AC97 table, which meant a
        // query on /dev/dsp with HDA present reported the AC97 mixer and
        // "set" wrote the AC97 registers. Each arm below owns GLOBAL_HDA
        // only for its own register access and returns before any
        // delegation, so the two device locks are never held together.
        if (cmd & 0xFF00) == 0x4d00 || masked == 0x4d00 || masked == 0x4d04 {
            if arg != 0 && validate_user_write_range(arg, 4) {
                let ptr = arg as *mut u32;
                let mut guard = super::hda::GLOBAL_HDA.lock();
                let Some(hda) = guard.as_mut() else { return 0 };
                // SAFETY: `ptr` was range-checked as a writable 4-byte user
                // word above; the driver lock is held for the codec verb.
                unsafe {
                    if (cmd >> 30) & 1 != 0 {
                        hda.set_volume((*ptr & 0xFF) as u8);
                    }
                    let vol = hda.volume as u32;
                    *ptr = vol | (vol << 8);
                }
            }
            return 0;
        }

        // Sample rate / channels / format: the HDA stream format is fixed at
        // 48 kHz, 16-bit, 2 channels (FORMAT_48K_16_2CH). Requests for
        // anything else are answered with the actual value instead of a
        // fictitious success.
        if masked == 0x5002 || masked == 0x5003 || masked == 0x5005 || masked == 0x5006 || masked == 0x5004 {
            if arg != 0 && validate_user_write_range(arg, 4) {
                let ptr = arg as *mut u32;
                let guard = super::hda::GLOBAL_HDA.lock();
                let (rate, channels, bits, cbl) = match guard.as_ref() {
                    Some(h) => (h.sample_rate, h.channels as u32, h.fmt_bits as u32, h.playback.cbl as u32),
                    None => (48000, 2, 16, 0),
                };
                drop(guard);
                // SAFETY: `ptr` was range-checked as a writable 4-byte user
                // word above.
                unsafe {
                    *ptr = match masked {
                        0x5002 => rate,
                        0x5004 => cbl,
                        0x5005 => bits,
                        _ => channels,
                    };
                }
            }
            return 0;
        }

        // OSS space/pointer queries on the HDA rings. These must be answered
        // here: the AC97 table would otherwise report the other codec's ring
        // state for a device HDA is actually driving.
        if masked == 0x500C || masked == 0x500D || masked == 0x5014 || masked == 0x5015 {
            if masked == 0x500C || masked == 0x500D {
                // struct audio_buf_info { int fragments, fragstotal, fragsize, bytes; }
                if arg != 0 && validate_user_write_range(arg, 16) {
                    let ptr = arg as *mut u32;
                    let guard = super::hda::GLOBAL_HDA.lock();
                    let (fragments, fragstotal, fragsize, bytes) = match guard.as_ref() {
                        Some(h) if masked == 0x500C => h.playback_space(),
                        Some(h) => h.capture_space(),
                        None => (0, 0, 0, 0),
                    };
                    drop(guard);
                    // SAFETY: `ptr` was range-checked as a writable 16-byte
                    // user buffer above; four u32 fields fill exactly that.
                    unsafe {
                        ptr.write(fragments);
                        ptr.add(1).write(fragstotal);
                        ptr.add(2).write(fragsize);
                        ptr.add(3).write(bytes);
                    }
                }
            } else if arg != 0 && validate_user_write_range(arg, 12) {
                // struct count_info { int bytes, blocks, ptr; }
                let ptr = arg as *mut u32;
                let guard = super::hda::GLOBAL_HDA.lock();
                let (bytes, blocks, ring_ptr) = match guard.as_ref() {
                    Some(h) if masked == 0x5014 => h.playback_ptr(),
                    Some(h) => h.capture_ptr(),
                    None => (0, 0, 0),
                };
                drop(guard);
                // SAFETY: `ptr` was range-checked as a writable 12-byte user
                // buffer above; three u32 fields fill exactly that.
                unsafe {
                    ptr.write(bytes);
                    ptr.add(1).write(blocks);
                    ptr.add(2).write(ring_ptr);
                }
            }
            return 0;
        }

        // Transport verbs: the HDA playback stream runs from init until a
        // caller stops it. PREPARE/START/SYNC (and the pause/drop aliases)
        // have no separate legacy-engine state here, so they are accepted
        // as no-ops rather than faking an AC97 reset.
        if masked == 0x4140 || masked == 0x4142 || masked == 0x5008
            || masked == 0x4143 || masked == 0x4144 || masked == 0x5001
            || masked == 0x5000
        {
            return 0;
        }

        // Identity queries on /dev/dsp describe the device that is actually
        // playing, so answer them for HDA instead of letting the AC97 table
        // name a codec that may not exist.
        if cmd == 0x81204101 {
            if arg != 0 && validate_user_write_range(arg, 288) {
                let ptr = arg as *mut u8;
                // SAFETY: `ptr` names a validated 288-byte writable user
                // buffer (sizeof(struct snd_pcm_info)).
                unsafe {
                    core::ptr::write_bytes(ptr, 0, 288);
                    let id = b"HDA\0";
                    core::ptr::copy_nonoverlapping(id.as_ptr(), ptr.add(16), id.len());
                    let name = b"Intel High Definition Audio\0";
                    core::ptr::copy_nonoverlapping(name.as_ptr(), ptr.add(80), name.len());
                }
            }
            return 0;
        }
        if cmd == 0x81785501 {
            if arg != 0 && validate_user_write_range(arg, 376) {
                let ptr = arg as *mut u8;
                // SAFETY: `ptr` names a validated 376-byte writable user
                // buffer (sizeof(struct snd_ctl_card_info)).
                unsafe {
                    core::ptr::write_bytes(ptr, 0, 376);
                    let id = b"HDA\0";
                    core::ptr::copy_nonoverlapping(id.as_ptr(), ptr.add(4), id.len());
                    let driver = b"HDA\0";
                    core::ptr::copy_nonoverlapping(driver.as_ptr(), ptr.add(20), driver.len());
                    let name = b"DragOS HDA\0";
                    core::ptr::copy_nonoverlapping(name.as_ptr(), ptr.add(36), name.len());
                    let longname = b"Intel High Definition Audio Controller\0";
                    core::ptr::copy_nonoverlapping(longname.as_ptr(), ptr.add(116), longname.len());
                }
            }
            return 0;
        }

        // Everything else (version queries and the remaining ALSA-encoded
        // controls) keeps its existing encoding in the AC97 table.
        super::vfs_node::dsp_ioctl_ac97(cmd, arg)
    }

    pub fn dsp_flush() -> Result<usize, u64> {
        let mut guard = super::ac97::GLOBAL_AC97.lock();
        if let Some(ac97) = guard.as_mut() {
            ac97.flush();
        }
        Ok(0)
    }

    #[repr(C)]
    struct SndXferi {
        result: i64,
        buf: u64,
        frames: u64,
    }

    /// `/dev/dsp` ioctl entry: route to the device that is actually driving
    /// playback (HDA when a controller was brought up, AC97 otherwise), so a
    /// mixer query never reports the other codec.
    pub fn dsp_ioctl(cmd: u64, arg: u64) -> u64 {
        if super::hda::HDA_PRESENT.load(core::sync::atomic::Ordering::Relaxed) {
            return hda_ioctl(cmd, arg);
        }
        dsp_ioctl_ac97(cmd, arg)
    }

    /// The AC97 (and generic) half of the legacy OSS ioctl table.
    pub fn dsp_ioctl_ac97(cmd: u64, arg: u64) -> u64 {
        let masked_cmd = cmd & 0xFFFF;
        let mut guard = super::ac97::GLOBAL_AC97.lock();

        if cmd == 0x40184150 || masked_cmd == 0x4150 {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, core::mem::size_of::<SndXferi>()) {
                let xferi = unsafe { &mut *(arg as *mut SndXferi) };
                let channels = guard.as_ref().map(|a| a.channels as u64).unwrap_or(2);
                let bytes_per_sample = guard.as_ref().map(|a| (a.fmt_bits as u64) / 8).unwrap_or(2);
                let frame_size = (channels * bytes_per_sample).max(1);
                let total_bytes = (xferi.frames * frame_size) as usize;
                if total_bytes > 0 && crate::memory::space::validate_user_read_range(xferi.buf, total_bytes) {
                    let slice = unsafe { core::slice::from_raw_parts(xferi.buf as *const u8, total_bytes) };
                    if let Some(ac97) = guard.as_mut() {
                        let _ = ac97.write_pcm_samples(slice);
                    }
                    xferi.result = xferi.frames as i64;
                } else {
                    xferi.result = 0;
                }
            }
            return 0;
        }

        if cmd == 0x81204101 || masked_cmd == 0x4101 {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 288) {
                let ptr = arg as *mut u8;
                unsafe {
                    core::ptr::write_bytes(ptr, 0, 288);
                    let id_bytes = b"AC97\0";
                    core::ptr::copy_nonoverlapping(id_bytes.as_ptr(), ptr.add(16), id_bytes.len());
                    let name_bytes = b"DragOS AC97 Audio\0";
                    core::ptr::copy_nonoverlapping(name_bytes.as_ptr(), ptr.add(80), name_bytes.len());
                }
            }
            return 0;
        }

        if cmd == 0x81785501 || masked_cmd == 0x5501 {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 376) {
                let ptr = arg as *mut u8;
                unsafe {
                    core::ptr::write_bytes(ptr, 0, 376);
                    let id_bytes = b"AC97\0";
                    core::ptr::copy_nonoverlapping(id_bytes.as_ptr(), ptr.add(4), id_bytes.len());
                    let driver_bytes = b"ac97\0";
                    core::ptr::copy_nonoverlapping(driver_bytes.as_ptr(), ptr.add(20), driver_bytes.len());
                    let name_bytes = b"DragOS AC97\0";
                    core::ptr::copy_nonoverlapping(name_bytes.as_ptr(), ptr.add(36), name_bytes.len());
                    let longname_bytes = b"Intel 82801 AC97 Audio Controller\0";
                    core::ptr::copy_nonoverlapping(longname_bytes.as_ptr(), ptr.add(116), longname_bytes.len());
                }
            }
            return 0;
        }

        if cmd == 0x80044100 || masked_cmd == 0x4100 || cmd == 0x80045500 || masked_cmd == 0x5500 {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 4) {
                unsafe {
                    *(arg as *mut u32) = 0x0002000f;
                }
            }
            return 0;
        }

        if cmd == 0xc2604110 || cmd == 0xc2604111 || cmd == 0xc0684113 || masked_cmd == 0x4110 || masked_cmd == 0x4111 || masked_cmd == 0x4113 {
            return 0;
        }

        if cmd == 0xc0505510 || masked_cmd == 0x5510 {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 80) {
                unsafe {
                    let ptr = arg as *mut u8;
                    core::ptr::write_bytes(ptr, 0, 80);
                }
            }
            return 0;
        }

        if cmd == 0xc1105511 || masked_cmd == 0x5511 {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 272) {
                unsafe {
                    core::ptr::write_bytes(arg as *mut u8, 0, 272);
                }
            }
            return 0;
        }

        if cmd == 0xc4c85512 || masked_cmd == 0x5512 {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 1224) {
                unsafe {
                    core::ptr::write_bytes(arg as *mut u8, 0, 1224);
                }
            }
            return 0;
        }

        if cmd == 0xc4c85513 || masked_cmd == 0x5513 {
            return 0;
        }

        if cmd == 0x80984120 {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 152) {
                unsafe {
                    let ptr = arg as *mut u8;
                    core::ptr::write_bytes(ptr, 0, 152);
                    *(ptr as *mut u32) = 3;
                }
            }
            return 0;
        }

        if masked_cmd == 0x4122 {
            return 0;
        }

        if cmd == 0x80184132 || masked_cmd == 0x4132 {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 24) {
                unsafe {
                    let ptr = arg as *mut u8;
                    core::ptr::write_bytes(ptr, 0, 24);
                    *(ptr.add(4) as *mut u32) = 1;
                }
            }
            return 0;
        }

        if masked_cmd == 0x4140 || masked_cmd == 0x4142 {
            if let Some(ac97) = guard.as_mut() {
                ac97.kick_dma();
            }
            return 0;
        }

        if masked_cmd == 0x4143 || masked_cmd == 0x4144 || masked_cmd == 0x5001 {
            if let Some(ac97) = guard.as_mut() {
                ac97.flush();
            }
            return 0;
        }

        if masked_cmd == 0x5000 {
            if let Some(ac97) = guard.as_mut() {
                ac97.reset();
            }
            return 0;
        }

        if masked_cmd == 0x5008 {
            if let Some(ac97) = guard.as_mut() {
                ac97.kick_dma();
            }
            return 0;
        }

        // OSS space/pointer queries, answered from the bus-master ring.
        if masked_cmd == 0x500C || masked_cmd == 0x500D {
            // struct audio_buf_info { int fragments, fragstotal, fragsize, bytes; }
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 16) {
                let (fragments, fragstotal, fragsize, bytes) = match &*guard {
                    Some(a) if masked_cmd == 0x500C => a.playback_space(),
                    Some(a) => a.capture_space(),
                    None => (0, 0, 0, 0),
                };
                let ptr = arg as *mut u32;
                // SAFETY: `ptr` was range-checked as a writable 16-byte user
                // buffer above; four u32 fields fill exactly that.
                unsafe {
                    ptr.write(fragments);
                    ptr.add(1).write(fragstotal);
                    ptr.add(2).write(fragsize);
                    ptr.add(3).write(bytes);
                }
            }
            return 0;
        }
        if masked_cmd == 0x5014 || masked_cmd == 0x5015 {
            // struct count_info { int bytes, blocks, ptr; }
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 12) {
                let (bytes, blocks, ring_ptr) = match &*guard {
                    Some(a) if masked_cmd == 0x5014 => a.playback_ptr(),
                    Some(a) => a.capture_ptr(),
                    None => (0, 0, 0),
                };
                let ptr = arg as *mut u32;
                // SAFETY: `ptr` was range-checked as a writable 12-byte user
                // buffer above; three u32 fields fill exactly that.
                unsafe {
                    ptr.write(bytes);
                    ptr.add(1).write(blocks);
                    ptr.add(2).write(ring_ptr);
                }
            }
            return 0;
        }

        // Query-type OSS commands that the generic block would otherwise
        // leave unwritten: capabilities (none beyond plain playback/
        // capture) and the trigger state. SETTRIGGER is still a no-op --
        // the engine is always primed and a write restarts it.
        if masked_cmd == 0x500F || (masked_cmd == 0x5010 && (cmd >> 30) & 2 != 0) {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 4) {
                let value: u32 = if masked_cmd == 0x500F { 0 } else { 1 };
                // SAFETY: `arg` was range-checked as a writable 4-byte user
                // word above.
                unsafe { *(arg as *mut u32) = value; }
            }
            return 0;
        }

        if (cmd & 0xFF00) == 0x4d00 || masked_cmd == 0x4d00 || masked_cmd == 0x4d04 {
            if arg != 0 && crate::memory::space::validate_user_write_range(arg, 4) {
                unsafe {
                    let ptr = arg as *mut u32;
                    if (cmd >> 30) & 1 != 0 {
                        let val = (*ptr & 0xFF) as u8;
                        if let Some(ac97) = guard.as_mut() {
                            ac97.set_volume(val);
                        }
                    }
                    let vol = guard.as_ref().map(|a| a.get_volume()).unwrap_or(100);
                    *ptr = (vol as u32) | ((vol as u32) << 8);
                }
            }
            return 0;
        }

        if arg != 0 && crate::memory::space::validate_user_write_range(arg, 4) {
            unsafe {
                let ptr = arg as *mut u32;
                if masked_cmd == 0x5002 {
                    *ptr = 44100;
                } else if masked_cmd == 0x5003 || masked_cmd == 0x5006 {
                    let val = *ptr;
                    if let Some(ac97) = guard.as_mut() {
                        if val == 1 || val == 2 {
                            ac97.channels = val as u8;
                        }
                    }
                    *ptr = guard.as_ref().map(|a| a.channels as u32).unwrap_or(1);
                } else if masked_cmd == 0x5004 {
                    *ptr = 4096;
                } else if masked_cmd == 0x5005 {
                    let val = *ptr;
                    if let Some(ac97) = guard.as_mut() {
                        if val == 8 {
                            ac97.fmt_bits = 8;
                        } else {
                            ac97.fmt_bits = 16;
                        }
                    }
                    *ptr = guard.as_ref().map(|a| a.fmt_bits as u32).unwrap_or(16);
                }
            }
        }
        0
    }
}

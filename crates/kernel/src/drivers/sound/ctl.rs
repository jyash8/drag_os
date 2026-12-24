//! /dev/snd/controlC<n>: the control device (sound/core/control.c plus the
//! PCM ioctls pcm.c registers on it).
//!
//! Mixer elements are the driver-declared list on `Card::elements`; each
//! element's value is read from or written to the hardware through its
//! `ElementKind` (the HDA codec, the AC97 mixer or a virtio-snd jack/
//! control). A write that changes the value also queues an ELEM event for
//! `/dev/snd/controlC<n>` readers; a driver with an out-of-band hardware
//! event (a jack plug from the virtio event queue) queues one through
//! `notify_elem` instead of reaching into the private FIFO.
//!
//! Event delivery caveat: both VFS read arms (fs/vfs.rs:813 in
//! `VNode::read`, fs/vfs.rs:1529 in `OpenFile::read_file`) pass only the
//! buffer *length* to `read_event`, so an event can be queued but not
//! copied out. `read_event_into` is the correct entry point and is ready
//! for that call-site change; `read_event` keeps the historical contract.
//! The VFS node also carries no per-open state (`SndControlDevice { card }`),
//! so the subscription and the event FIFO are global rather than per control
//! fd; with one mixer reader open that is indistinguishable, with several it
//! is the last subscriber's mask shared by all of them (documented limit).
use alloc::collections::VecDeque;
use core::sync::atomic::{AtomicU32, Ordering};
use crate::sync::spinlock::SpinLock;
use crate::errno::*;
use super::uaccess;
use super::wait::wait_until;
use super::{now_ns, Card, WaitQueue};

pub const CTL_VERSION: u32 = 0x0002000a;

const PVERSION: u32 = 0x80045500;
const CARD_INFO: u32 = 0x81785501;
const ELEM_LIST: u32 = 0xc0505510;
const ELEM_INFO: u32 = 0xc1105511;
const ELEM_READ: u32 = 0xc4c85512;
const ELEM_WRITE: u32 = 0xc4c85513;
const SUBSCRIBE_EVENTS: u32 = 0xc0045516;
const TLV_READ: u32 = 0xc008551a;
const HWDEP_NEXT_DEVICE: u32 = 0xc0045520;
const PCM_NEXT_DEVICE: u32 = 0x80045530;
const PCM_INFO: u32 = 0xc1205531;
const PCM_PREFER_SUBDEVICE: u32 = 0x40045532;
const RAWMIDI_NEXT_DEVICE: u32 = 0xc0045540;
const UMP_NEXT_DEVICE: u32 = 0xc0045543;
const POWER: u32 = 0xc00455d0;
const POWER_STATE: u32 = 0x800455d1;

/// sizeof(struct snd_ctl_event): type(4) + mask(4) + snd_ctl_elem_id(64).
const EVENT_SIZE: usize = 72;
/// sizeof(struct snd_ctl_elem_id)
const ELEM_ID_SIZE: usize = 64;
/// sizeof(struct snd_ctl_elem_info)
const ELEM_INFO_SIZE: usize = 272;
/// sizeof(struct snd_ctl_elem_value)
const ELEM_VALUE_SIZE: usize = 1224;
/// SNDRV_CTL_ELEM_IFACE_MIXER
const IFACE_MIXER: u32 = 2;
/// SNDRV_CTL_ELEM_TYPE_*
const ELEM_TYPE_BOOLEAN: u32 = 1;
const ELEM_TYPE_INTEGER: u32 = 2;
const ELEM_TYPE_BYTES: u32 = 5;
/// SNDRV_CTL_ELEM_ACCESS_READ | _WRITE
const ELEM_ACCESS_READ: u32 = 0x1;
const ELEM_ACCESS_RW: u32 = 0x3;
/// SNDRV_CTL_EVENT_ELEM and the event masks from Linux's asound.h:
/// VALUE/INFO/ADD/TLV are single bits, REMOVE is all-ones so a reader that
/// matches any mask sees a removal. This core only produces VALUE today:
/// ADD/REMOVE come from element creation/removal (this card's elements are
/// static, created at boot), INFO from info changes and TLV from TLV
/// updates -- none of which can happen at runtime here.
pub const EVENT_ELEM: u32 = 2;
pub const EVENT_MASK_VALUE: u32 = 1 << 0;
pub const EVENT_MASK_INFO: u32 = 1 << 1;
pub const EVENT_MASK_ADD: u32 = 1 << 2;
pub const EVENT_MASK_TLV: u32 = 1 << 3;
pub const EVENT_MASK_REMOVE: u32 = !0;

/// Readers of events wait here; signals interrupt.
static CTL_WQ: WaitQueue = WaitQueue::new();
/// Subscribed event mask (Linux's `snd_ctl_file.subscribe`). It is global
/// because the VFS node carries no per-open state; with several control fds
/// open this is the last subscriber's mask, as on a single-reader mixer
/// node. A mask rather than a flag so a reader can subscribe to a subset
/// exactly as SNDRV_CTL_IOCTL_SUBSCRIBE_EVENTS allows; `EVENT_MASK_REMOVE`
/// is all-ones and therefore matches every subscription.
static SUBSCRIBE_MASK: AtomicU32 = AtomicU32::new(0);

struct CtlEvent {
    mask: u32,
    id: [u8; ELEM_ID_SIZE],
}

/// Pending control events (FIFO, bounded). Dropping the oldest on overflow
/// matches the kernel's "events are advisory, the reader re-reads the
/// element" contract.
static EVENTS: SpinLock<VecDeque<CtlEvent>> = SpinLock::new(VecDeque::new());
const EVENT_QUEUE_MAX: usize = 32;

/// Longest a blocking event read parks before returning ETIMEDOUT. Every
/// wait in this kernel is bounded (the park itself is a 5 ms slice); 5 s is
/// long enough for an idle mixer read and short enough that a lost wakeup
/// cannot strand the caller.
const EVENT_WAIT_NS: u64 = 5_000_000_000;

/// Queue one event for subscribers whose mask matches it. This is the single
/// event source: VALUE today from `elem_write`, ADD/REMOVE for a future
/// dynamic element (the queue is mask-generic).
fn push_event(mask: u32, id: [u8; ELEM_ID_SIZE]) {
    if SUBSCRIBE_MASK.load(Ordering::Acquire) & mask == 0 {
        return;
    }
    {
        let mut q = EVENTS.lock();
        if q.len() >= EVENT_QUEUE_MAX {
            q.pop_front();
        }
        q.push_back(CtlEvent { mask, id });
    }
    // Wake after the queue lock is released: the waiter re-takes it to pop
    // (AGENTS.md §1: no lock held across a park or a wake).
    CTL_WQ.wake_all();
}

fn pop_event() -> Option<CtlEvent> {
    EVENTS.lock().pop_front()
}

/// Queue one event for element `numid` (1-based) of card `card_number`.
///
/// Public entry point for a driver-side hardware event (a jack
/// connect/disconnect from the virtio event queue, a control-element
/// notification): the id bytes are resolved from the card's own element
/// list, so callers never hand-build `snd_ctl_elem_id`. Unknown cards or
/// numids are ignored -- events are advisory and the reader re-reads the
/// element anyway. Takes CARDS briefly, then EVENTS inside `push_event`;
/// no path holds EVENTS while taking CARDS.
pub fn notify_elem(card_number: u32, numid: u32, mask: u32) {
    if numid == 0 {
        return;
    }
    let Some(card) = super::card(card_number) else { return };
    let Some(e) = card.elements.get(numid as usize - 1) else { return };
    push_event(mask, e.id_bytes(numid));
}

/// What a mixer element's value is backed by.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ElementKind {
    Ac97MasterVolume,
    Ac97PcmVolume,
    Ac97MasterSwitch,
    Ac97RecordGain,
    HdaMasterVolume,
    HdaMasterSwitch,
    /// Read-only presence detect of the HDA output pin.
    HdaJackPresent,
    /// Read-only HDMI ELD blob of an HDMI/display pin (BYTES element, the
    /// payload is read by `Element::read_bytes`, not `Element::read`).
    HdaHdmiEld,
    /// HDA widget amplifier volume: `nid` is the codec widget, `output`
    /// selects the output (playback) amp over the input (capture) amp, and
    /// `index` is the amp instance inside the widget. Backed by
    /// `sound::hda::widget_volume`/`set_widget_volume`.
    HdaWidgetVolume { nid: u8, output: bool, index: u8 },
    /// HDA widget amplifier switch (mute), same identity as the volume.
    /// Backed by `sound::hda::widget_switch`/`set_widget_switch`.
    HdaWidgetSwitch { nid: u8, output: bool, index: u8 },
    /// Read-only presence detect of a virtio-snd jack. `index` is the
    /// device jack id (the id jack events carry and `jack_present`
    /// matches), not the ALSA element index.
    VirtioJackPresent { index: u32 },
    /// A virtio-snd control element driven as an INTEGER volume. `index`
    /// is the device control-element id; `read`/`write` call
    /// `virtio_snd::ctl_read`/`ctl_write` (`VIRTIO_SND_R_CTL_READ/WRITE`).
    /// `Element` carries one i32, so only single-member 32-bit controls map
    /// onto it; a multi-member or 64-bit/bytes/IEC958 control is not
    /// expressible here (SOUND-CTL-RW §4).
    VirtioCtlVolume { index: u32 },
    /// A virtio-snd control element driven as a BOOLEAN switch (`index`
    /// as for `VirtioCtlVolume`; BOOLEAN values are 32-bit words too).
    VirtioCtlSwitch { index: u32 },
}

/// One mixer element. `index` distinguishes same-named elements of one
/// card; `min`/`max` bound the value (0..=100 for volumes, 0..=1 switches).
#[derive(Clone)]
pub struct Element {
    pub name: &'static str,
    pub index: u32,
    pub kind: ElementKind,
    pub min: i32,
    pub max: i32,
}

impl Element {
    fn is_switch(&self) -> bool {
        matches!(
            self.kind,
            ElementKind::HdaMasterSwitch
                | ElementKind::HdaJackPresent
                | ElementKind::HdaWidgetSwitch { .. }
                | ElementKind::Ac97MasterSwitch
                | ElementKind::VirtioJackPresent { .. }
                | ElementKind::VirtioCtlSwitch { .. }
        )
    }

    /// Elements whose value is hardware state the kernel only observes
    /// (jack presence, the ELD blob) are read-only, as on Linux. Virtio
    /// control elements are not listed: their read/write permission is the
    /// device's VIRTIO_SND_CTL_ACCESS_* bitmap, which `Element` does not
    /// carry -- they stay RW here and a write the device does not allow
    /// fails with the device status (EIO), never a silent success.
    fn is_readonly(&self) -> bool {
        matches!(
            self.kind,
            ElementKind::HdaJackPresent | ElementKind::HdaHdmiEld | ElementKind::VirtioJackPresent { .. }
        )
    }

    /// BYTES elements carry a blob, not an integer value.
    fn is_bytes(&self) -> bool {
        matches!(self.kind, ElementKind::HdaHdmiEld)
    }

    /// Number of values (or bytes) this element reports in ELEM_INFO.
    /// Only the HDA ELD is a BYTES element; every HDA widget and virtio
    /// kind (jack presence, control volume/switch) reports one integer
    /// value.
    fn count(&self) -> u32 {
        if self.is_bytes() {
            crate::drivers::audio::hda::ELD_MAX_SIZE as u32
        } else {
            1
        }
    }

    fn access(&self) -> u32 {
        if self.is_readonly() { ELEM_ACCESS_READ } else { ELEM_ACCESS_RW }
    }

    /// struct snd_ctl_elem_id: numid, iface, device, subdevice, name[44],
    /// index.
    pub fn id_bytes(&self, numid: u32) -> [u8; ELEM_ID_SIZE] {
        let mut b = [0u8; ELEM_ID_SIZE];
        b[0..4].copy_from_slice(&numid.to_le_bytes());
        b[4..8].copy_from_slice(&IFACE_MIXER.to_le_bytes());
        let name = self.name.as_bytes();
        let n = name.len().min(43);
        b[16..16 + n].copy_from_slice(&name[..n]);
        b[60..64].copy_from_slice(&self.index.to_le_bytes());
        b
    }

    /// Current hardware value (0 when the device is absent).
    pub fn read(&self) -> i32 {
        match self.kind {
            ElementKind::Ac97MasterVolume => {
                let g = crate::drivers::audio::ac97::GLOBAL_AC97.lock();
                g.as_ref().map(|a| a.get_volume() as i32).unwrap_or(0)
            }
            ElementKind::Ac97PcmVolume => {
                let g = crate::drivers::audio::ac97::GLOBAL_AC97.lock();
                g.as_ref().map(|a| a.get_pcm_volume() as i32).unwrap_or(0)
            }
            ElementKind::Ac97MasterSwitch => {
                let g = crate::drivers::audio::ac97::GLOBAL_AC97.lock();
                g.as_ref().map(|a| a.get_master_switch() as i32).unwrap_or(0)
            }
            ElementKind::Ac97RecordGain => {
                let g = crate::drivers::audio::ac97::GLOBAL_AC97.lock();
                g.as_ref().map(|a| a.get_record_gain() as i32).unwrap_or(0)
            }
            ElementKind::HdaMasterVolume => {
                let g = crate::drivers::audio::hda::GLOBAL_HDA.lock();
                g.as_ref().map(|h| h.volume as i32).unwrap_or(0)
            }
            ElementKind::HdaMasterSwitch => {
                let g = crate::drivers::audio::hda::GLOBAL_HDA.lock();
                g.as_ref().map(|h| if h.muted { 0 } else { 1 }).unwrap_or(0)
            }
            ElementKind::HdaJackPresent => {
                let mut g = crate::drivers::audio::hda::GLOBAL_HDA.lock();
                g.as_mut().map(|h| h.jack_present() as i32).unwrap_or(0)
            }
            // The ELD is a BYTES payload; ELEM_READ copies it through
            // `read_bytes` and this integer summary is never user-visible
            // (the element is read-only, so the write-change compare in
            // `elem_write` cannot reach it either).
            ElementKind::HdaHdmiEld => 0,
            ElementKind::HdaWidgetVolume { nid, output, index } => {
                super::hda::widget_volume(nid, output, index)
            }
            ElementKind::HdaWidgetSwitch { nid, output, index } => {
                super::hda::widget_switch(nid, output, index)
            }
            ElementKind::VirtioJackPresent { index } => {
                // Same "absent device reads 0" contract as the HDA jack:
                // `jack_present` returns None before registration or for a
                // jack whose info query failed.
                super::virtio_snd::jack_present(index).map(|p| p as i32).unwrap_or(0)
            }
            // A BOOLEAN or INTEGER member is one 32-bit word in
            // `virtio_snd_ctl_value`: `ctl_read` validates the id and the
            // element's value size before sending. `read` returns i32, not
            // KResult, so a failed read reports 0 (the absent-device
            // contract of the jack arms); a multi-member control fails the
            // size check here and reads 0 too (SOUND-CTL-RW §4).
            ElementKind::VirtioCtlVolume { index } | ElementKind::VirtioCtlSwitch { index } => {
                let mut value = [0u8; 4];
                match super::virtio_snd::ctl_read(index, &mut value) {
                    Ok(_) => i32::from_le_bytes(value),
                    Err(_) => 0,
                }
            }
        }
    }

    /// Blob payload for BYTES elements (the HDMI ELD), written into `out`.
    /// Returns the number of valid bytes (0 when the device is absent or no
    /// ELD is available). Takes `GLOBAL_HDA` alone, like every other HDA
    /// element access (AGENTS.md §1).
    pub fn read_bytes(&self, out: &mut [u8]) -> usize {
        match self.kind {
            ElementKind::HdaHdmiEld => {
                let mut g = crate::drivers::audio::hda::GLOBAL_HDA.lock();
                g.as_mut().map(|h| h.read_eld_into(out)).unwrap_or(0)
            }
            _ => 0,
        }
    }

    /// Apply `value` (clamped to the element's range) to the hardware.
    /// No ALSA-internal lock is held across the driver call: the HDA arms
    /// take `GLOBAL_HDA` (a leaf) inside the accessor, and the virtio arms
    /// call `virtio_snd` accessors that take only their own leaf locks, in
    /// order (`VIRTIO_SND` -> `mixer` -> `ctl_mutex`/control queue; the
    /// control wait parks between polls with no spinlock held, process
    /// context only). `elem_write` queues its event afterwards, so `EVENTS`
    /// is never held across a device round trip (AGENTS.md §1).
    pub fn write(&self, value: i32) -> KResult<()> {
        if self.is_readonly() {
            return Err(EPERM);
        }
        let v = value.clamp(self.min, self.max);
        match self.kind {
            ElementKind::Ac97MasterVolume => {
                let mut g = crate::drivers::audio::ac97::GLOBAL_AC97.lock();
                if let Some(a) = g.as_mut() {
                    a.set_volume(v as u8);
                }
            }
            ElementKind::Ac97PcmVolume => {
                let mut g = crate::drivers::audio::ac97::GLOBAL_AC97.lock();
                if let Some(a) = g.as_mut() {
                    a.set_pcm_volume(v as u8);
                }
            }
            ElementKind::Ac97MasterSwitch => {
                let mut g = crate::drivers::audio::ac97::GLOBAL_AC97.lock();
                if let Some(a) = g.as_mut() {
                    a.set_master_switch(v != 0);
                }
            }
            ElementKind::Ac97RecordGain => {
                let mut g = crate::drivers::audio::ac97::GLOBAL_AC97.lock();
                if let Some(a) = g.as_mut() {
                    a.set_record_gain(v as u8);
                }
            }
            ElementKind::HdaMasterVolume => {
                let mut g = crate::drivers::audio::hda::GLOBAL_HDA.lock();
                if let Some(h) = g.as_mut() {
                    h.set_volume(v as u8);
                }
            }
            ElementKind::HdaMasterSwitch => {
                let mut g = crate::drivers::audio::hda::GLOBAL_HDA.lock();
                if let Some(h) = g.as_mut() {
                    h.mute(v == 0);
                }
            }
            ElementKind::HdaWidgetVolume { nid, output, index } => {
                super::hda::set_widget_volume(nid, output, index, v)?
            }
            ElementKind::HdaWidgetSwitch { nid, output, index } => {
                super::hda::set_widget_switch(nid, output, index, v)?
            }
            ElementKind::HdaJackPresent | ElementKind::HdaHdmiEld | ElementKind::VirtioJackPresent { .. } => {
                return Err(EPERM)
            }
            // One 32-bit word, like the read arm; `ctl_write` requires
            // exactly the element's value size, so a multi-member control
            // fails with EINVAL instead of a partial write.
            ElementKind::VirtioCtlVolume { index } | ElementKind::VirtioCtlSwitch { index } => {
                super::virtio_snd::ctl_write(index, &(v as u32).to_le_bytes())?;
            }
        }
        Ok(())
    }
}

/// Find an element by the `numid` stored in a user `snd_ctl_elem_id`
/// (1-based position in the card's list).
fn find<'a>(card: &'a Card, id: &[u8; ELEM_ID_SIZE]) -> Option<(u32, &'a Element)> {
    let numid = u32::from_le_bytes(id[0..4].try_into().unwrap());
    if numid == 0 {
        return None;
    }
    card.elements.get(numid as usize - 1).map(|e| (numid, e))
}

fn card_info(card: &Card, arg: u64) -> KResult<i64> {
    let c = card;
    let mut b = [0u8; 376];
    b[0..4].copy_from_slice(&(c.number as i32).to_le_bytes());
    cpy(&mut b[8..24], &c.id);
    cpy(&mut b[24..40], &c.driver);
    cpy(&mut b[40..72], &c.shortname);
    cpy(&mut b[72..152], &c.longname);
    cpy(&mut b[168..248], &c.mixername);
    cpy(&mut b[248..376], &c.components);
    uaccess::copy_to_user(arg, &b)?;
    Ok(0)
}

/// strscpy into a fixed field: truncated, always NUL-terminated.
pub fn cpy(dst: &mut [u8], s: &str) {
    let n = s.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&s.as_bytes()[..n]);
    dst[n..].fill(0);
}

fn elem_list(card: &Card, arg: u64) -> KResult<i64> {
    // struct snd_ctl_elem_list (80 bytes): offset, space, used, count,
    // struct snd_ctl_elem_id *pids, reserved[50]. The IDs are copied to the
    // caller's `pids` array, not into the header itself.
    let mut hdr = [0u8; 80];
    uaccess::copy_from_user(&mut hdr, arg)?;
    let offset = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
    let space = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    let pids = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
    // pids == NULL means there is nowhere to report IDs: clamp space to 0 so
    // `used` stays 0 and the header (with `count`) is still returned, instead
    // of EFAULTing on the first copy. Count-only enumeration passes rely on
    // this being a successful query.
    let space = if pids == 0 { 0 } else { space };
    let count = card.elements.len();
    let used = space.min(count.saturating_sub(offset));
    hdr[8..12].copy_from_slice(&(used as u32).to_le_bytes());
    hdr[12..16].copy_from_slice(&(count as u32).to_le_bytes());
    uaccess::copy_to_user(arg, &hdr)?;
    for i in 0..used {
        let numid = (offset + i + 1) as u32;
        let id = card.elements[offset + i].id_bytes(numid);
        let addr = pids.checked_add((i * ELEM_ID_SIZE) as u64).ok_or(EFAULT)?;
        uaccess::copy_to_user(addr, &id)?;
    }
    Ok(0)
}

fn elem_info(card: &Card, arg: u64) -> KResult<i64> {
    let mut id = [0u8; ELEM_ID_SIZE];
    uaccess::copy_from_user(&mut id, arg)?;
    let (numid, e) = find(card, &id).ok_or(ENOENT)?;
    let mut b = [0u8; ELEM_INFO_SIZE];
    b[0..ELEM_ID_SIZE].copy_from_slice(&e.id_bytes(numid));
    let ty = if e.is_bytes() {
        ELEM_TYPE_BYTES
    } else if e.is_switch() {
        ELEM_TYPE_BOOLEAN
    } else {
        ELEM_TYPE_INTEGER
    };
    b[64..68].copy_from_slice(&ty.to_le_bytes());
    b[68..72].copy_from_slice(&e.access().to_le_bytes());
    b[72..76].copy_from_slice(&e.count().to_le_bytes()); // count
    if !e.is_bytes() {
        // value.integer.{min,max,step} are `long` fields: 8 bytes each on
        // x86_64, at offsets 80, 88 and 96. Booleans carry 0/1 like Linux's
        // snd_ctl_boolean_*_info helpers.
        b[80..88].copy_from_slice(&(e.min as i64).to_le_bytes());
        b[88..96].copy_from_slice(&(e.max as i64).to_le_bytes());
        b[96..104].copy_from_slice(&1i64.to_le_bytes()); // step
    }
    uaccess::copy_to_user(arg, &b)?;
    Ok(0)
}

fn elem_read(card: &Card, arg: u64) -> KResult<i64> {
    let mut id = [0u8; ELEM_ID_SIZE];
    uaccess::copy_from_user(&mut id, arg)?;
    let (numid, e) = find(card, &id).ok_or(ENOENT)?;
    let mut b = [0u8; ELEM_VALUE_SIZE];
    b[0..ELEM_ID_SIZE].copy_from_slice(&e.id_bytes(numid));
    if e.is_bytes() {
        // union value.bytes.value[] starts at offset 72 and the whole
        // ELEM_VALUE_SIZE payload (1152 bytes) holds it; the ELD is at most
        // ELD_MAX_SIZE (256), so the section is in bounds.
        e.read_bytes(&mut b[72..]);
    } else {
        // union value.integer.value[0] is a `long` (8 bytes) at offset 72.
        b[72..80].copy_from_slice(&(e.read() as i64).to_le_bytes());
    }
    uaccess::copy_to_user(arg, &b)?;
    Ok(0)
}

fn elem_write(card: &Card, arg: u64) -> KResult<i64> {
    let mut id = [0u8; ELEM_ID_SIZE];
    uaccess::copy_from_user(&mut id, arg)?;
    let (numid, e) = find(card, &id).ok_or(ENOENT)?;
    let raw: i64 = uaccess::read(arg.checked_add(72).ok_or(EFAULT)?)?;
    // Linux notifies only when the put callback reports a change; compare
    // the old hardware value first (each access takes its device locks and
    // releases them before returning, so no lock spans the compare).
    let old = e.read();
    e.write(raw as i32)?;
    let new = e.read();
    if old != new {
        push_event(EVENT_MASK_VALUE, e.id_bytes(numid));
    }
    Ok(0)
}

fn tlv_read(card: &Card, arg: u64) -> KResult<i64> {
    let numid: u32 = uaccess::read(arg)?;
    let length: u32 = uaccess::read(arg.checked_add(4).ok_or(EFAULT)?)?;
    if numid == 0 {
        return Err(ENOENT);
    }
    let e = card.elements.get(numid as usize - 1).ok_or(ENOENT)?;
    // Switches and BYTES blobs have no dB TLV.
    if e.is_switch() || e.is_bytes() {
        return Err(ENOENT);
    }
    // SNDRV_CTL_TLVT_DB_SCALE: {type, len, min, step} with the dB values in
    // 0.01 dB units. The 0..=100 volume covers 0 dB down to about -46.5 dB.
    let tlv: [u32; 4] = [1 /* DB_SCALE */, 8, (-4650i32) as u32, 46];
    let bytes = core::mem::size_of_val(&tlv) as u32;
    if length < bytes {
        return Err(ENOSPC);
    }
    let mut out = [0u8; 16];
    for (i, v) in tlv.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    uaccess::copy_to_user(arg.checked_add(8).ok_or(EFAULT)?, &out)?;
    uaccess::write(arg.checked_add(4).ok_or(EFAULT)?, &bytes)?;
    Ok(0)
}

/// snd_ctl_ioctl.
pub fn ioctl(card: &Card, cmd: u32, arg: u64) -> KResult<i64> {
    match cmd {
        PVERSION => {
            uaccess::write(arg, &CTL_VERSION)?;
            Ok(0)
        }
        CARD_INFO => card_info(card, arg),
        ELEM_LIST => elem_list(card, arg),
        ELEM_INFO => elem_info(card, arg),
        ELEM_READ => elem_read(card, arg),
        ELEM_WRITE => elem_write(card, arg),
        TLV_READ => tlv_read(card, arg),
        SUBSCRIBE_EVENTS => {
            let v: i32 = uaccess::read(arg)?;
            if v < 0 {
                // Query: report the current subscription mask.
                let cur = SUBSCRIBE_MASK.load(Ordering::Acquire) as i32;
                uaccess::write(arg, &cur)?;
            } else {
                // Linux stores the mask verbatim; 0 unsubscribes and drops
                // anything still queued for the old subscription.
                SUBSCRIBE_MASK.store(v as u32, Ordering::Release);
                if v == 0 {
                    EVENTS.lock().clear();
                }
            }
            Ok(0)
        }
        POWER => Err(ENOPROTOOPT),
        POWER_STATE => {
            uaccess::write(arg, &0u32)?; // SNDRV_CTL_POWER_D0
            Ok(0)
        }
        PCM_NEXT_DEVICE => {
            let dev: i32 = uaccess::read(arg)?;
            // snd_pcm_next: the lowest device number above `dev`
            let next = card.pcms.iter().map(|p| p.device as i32).filter(|&d| d > dev).min().unwrap_or(-1);
            uaccess::write(arg, &next)?;
            Ok(0)
        }
        PCM_INFO => {
            let mut hdr = [0u8; 12];
            uaccess::copy_from_user(&mut hdr, arg)?;
            let dev = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let sub = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
            let stream = i32::from_le_bytes(hdr[8..12].try_into().unwrap());
            if !(0..=1).contains(&stream) {
                return Err(EINVAL);
            }
            let p = card.pcms.iter().find(|p| p.device == dev).ok_or(ENXIO)?;
            let s = p.streams[stream as usize].as_ref().ok_or(ENOENT)?;
            if sub >= 1 {
                return Err(ENXIO);
            }
            uaccess::copy_to_user(arg, &s.info_bytes())?;
            Ok(0)
        }
        PCM_PREFER_SUBDEVICE => {
            let _v: i32 = uaccess::read(arg)?;
            Ok(0) // one subdevice only
        }
        // snd-hwdep is part of the sound core here: no hwdep devices
        HWDEP_NEXT_DEVICE => {
            uaccess::write(arg, &-1i32)?;
            Ok(0)
        }
        // no rawmidi/ump support: Linux without those modules answers ENOTTY
        RAWMIDI_NEXT_DEVICE | UMP_NEXT_DEVICE => Err(ENOTTY),
        // Timer, sequencer and rawmidi have no backend in this core (no
        // /dev/snd/timer, /dev/snd/seq or rawmidi device node exists);
        // Linux without those modules answers ENOTTY here too.
        _ => Err(ENOTTY),
    }
}

/// snd_ctl_read into a caller buffer: one queued event, blocking unless
/// `nonblock`. This is the correct read arm; the VFS call site does not
/// pass the buffer yet (see the module comment). A blocking wait is bounded
/// by `EVENT_WAIT_NS` and parks in 5 ms slices; no lock is held across the
/// park because `pop_event` takes and releases the queue lock on every
/// probe.
pub fn read_event_into(buf: &mut [u8], nonblock: bool) -> KResult<usize> {
    if buf.len() < EVENT_SIZE {
        return Err(EINVAL);
    }
    let ev = match pop_event() {
        Some(ev) => ev,
        None if nonblock => return Err(EAGAIN),
        None => wait_until(&[&CTL_WQ], Some(now_ns() + EVENT_WAIT_NS), pop_event)?,
    };
    buf[0..4].copy_from_slice(&EVENT_ELEM.to_le_bytes());
    buf[4..8].copy_from_slice(&ev.mask.to_le_bytes());
    buf[8..EVENT_SIZE].copy_from_slice(&ev.id);
    Ok(EVENT_SIZE)
}

/// snd_ctl_read as reached from fs/vfs.rs:831, which passes only the buffer
/// length. Without the buffer an event cannot be copied out, so this keeps
/// the historical behaviour (EAGAIN for non-blocking; a bounded wait for
/// blocking) and leaves queued events for `read_event_into`. The wait is
/// capped by `EVENT_WAIT_NS`, so it can never park forever.
pub fn read_event(buf_len: usize, nonblock: bool) -> KResult<usize> {
    if buf_len < EVENT_SIZE {
        return Err(EINVAL);
    }
    if nonblock {
        return Err(EAGAIN);
    }
    wait_until(&[&CTL_WQ], Some(now_ns() + EVENT_WAIT_NS), || None::<()>)?;
    Err(EAGAIN)
}

/// snd_ctl_poll: readable while events are queued. The VFS poll arm for the
/// control device is still missing (fsio/poll.rs handles SndPcmDevice only),
/// so this has no caller yet.
pub fn poll() -> u32 {
    if EVENTS.lock().is_empty() {
        0
    } else {
        super::pcm::POLLIN | super::pcm::POLLRDNORM
    }
}

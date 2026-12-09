//! /dev/snd/controlC<n>: the control device (sound/core/control.c plus the
//! PCM ioctls pcm.c registers on it). No mixer elements yet: ELEM_LIST
//! reports zero, which alsa-lib and amixer handle as an empty mixer.
use crate::errno::*;
use super::uaccess;
use super::wait::wait_until;
use super::{Card, WaitQueue};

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

/// sizeof(struct snd_ctl_event)
const EVENT_SIZE: usize = 72;

/// Readers of (never-arriving) events wait here; signals interrupt.
static CTL_WQ: WaitQueue = WaitQueue::new();

fn card_info(card: &Card, arg: u64) -> KResult<i64> {
    {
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
}

/// strscpy into a fixed field: truncated, always NUL-terminated.
pub fn cpy(dst: &mut [u8], s: &str) {
    let n = s.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&s.as_bytes()[..n]);
    dst[n..].fill(0);
}

/// snd_ctl_ioctl, stateless (slice 0): no per-open subscribe/prefer
/// state — there is exactly one subdevice and no mixer elements.
pub fn ioctl(card: &Card, cmd: u32, arg: u64) -> KResult<i64> {
        match cmd {
            PVERSION => { uaccess::write(arg, &CTL_VERSION)?; Ok(0) }
            CARD_INFO => card_info(card, arg),
            ELEM_LIST => {
                // offset, space, used, count, pids: no elements
                let mut b = [0u8; 16];
                uaccess::copy_from_user(&mut b, arg)?;
                b[8..16].fill(0);
                uaccess::copy_to_user(arg, &b)?;
                Ok(0)
            }
            ELEM_INFO | ELEM_READ | ELEM_WRITE | TLV_READ => Err(ENOENT),
            SUBSCRIBE_EVENTS => {
                let v: i32 = uaccess::read(arg)?;
                if v < 0 { uaccess::write(arg, &1i32)?; } // report subscribed
                Ok(0)
            }
            POWER => Err(ENOPROTOOPT),
            POWER_STATE => { uaccess::write(arg, &0u32)?; Ok(0) } // SNDRV_CTL_POWER_D0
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
                if !(0..=1).contains(&stream) { return Err(EINVAL) }
                let p = card.pcms.iter().find(|p| p.device == dev).ok_or(ENXIO)?;
                let s = p.streams[stream as usize].as_ref().ok_or(ENOENT)?;
                if sub >= 1 { return Err(ENXIO) }
                uaccess::copy_to_user(arg, &s.info_bytes())?;
                Ok(0)
            }
            PCM_PREFER_SUBDEVICE => { let _v: i32 = uaccess::read(arg)?; Ok(0) } // one subdevice only
            // snd-hwdep is part of the sound core here: no hwdep devices
            HWDEP_NEXT_DEVICE => { uaccess::write(arg, &-1i32)?; Ok(0) }
            // no rawmidi/ump support: Linux without those modules answers ENOTTY
            RAWMIDI_NEXT_DEVICE | UMP_NEXT_DEVICE => Err(ENOTTY),
            _ => Err(ENOTTY),
        }
}

/// snd_ctl_read. Events only come from mixer elements, so none ever
/// arrive: a non-blocking read gets EAGAIN and a blocking one sleeps
/// until a signal interrupts it, as on Linux with an idle mixer.
pub fn read_event(buf_len: usize, nonblock: bool) -> KResult<usize> {
    if buf_len < EVENT_SIZE { return Err(EINVAL); }
    if nonblock { return Err(EAGAIN); }
    wait_until(&[&CTL_WQ], None, || None::<()>)?;
    Err(EAGAIN)
}

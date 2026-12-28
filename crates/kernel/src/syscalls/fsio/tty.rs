use super::*;

fn input_evdev_ioctl(cmd: u64, argp: u64, dev: usize, reader_key: usize) -> u64 {
    use crate::memory::space::{validate_user_read_range, validate_user_write_range};
    const EVTY: u64 = 0x45; // 'E'
    let ty = (cmd >> 8) & 0xFF;
    let nr = (cmd & 0xFF) as usize;
    let size = ((cmd >> 16) & 0x3FFF) as usize;
    if ty != EVTY {
        return super::ENOTTY;
    }

    // Copy `bytes` into the user buffer, clamped to the ioctl's size field.
    fn put(argp: u64, cap: usize, bytes: &[u8]) -> u64 {
        let n = bytes.len().min(cap);
        if !validate_user_write_range(argp, n) {
            return EFAULT;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), argp as *mut u8, n);
        }
        0
    }

    match nr {
        0x01 => {
            // EVIOCGVERSION: EV_VERSION = (1,0,1) — 4 bytes, written regardless
            // of the ioctl size field (_IO encodes size=0 but data flows).
            let val: u32 = (1 << 16) | 1;
            if !validate_user_write_range(argp, 4) {
                return EFAULT;
            }
            unsafe {
                core::ptr::write_unaligned(argp as *mut u32, val);
            }
            0
        }
        0x02 => {
            // EVIOCGID: struct input_id { bustype, vendor, product, version }
            // BUS_VIRTUAL(6); a synthetic aggregate of PS/2 + USB HID.
            // 8 bytes, written regardless of the ioctl size field.
            let id: [u8; 8] = [6, 0, 0x01, 0, 0x01, 0, 1, 0];
            if !validate_user_write_range(argp, 8) {
                return EFAULT;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(id.as_ptr(), argp as *mut u8, 8);
            }
            0
        }
        0x06 => {
            // EVIOCGNAME per node (NUL-terminated) so logs tell streams apart.
            match crate::drivers::keyboard::INPUT_CAPS.lock().get(&dev).copied() {
                Some(caps) => {
                    let mut buf = [0u8; 32];
                    let n = caps.name.len().min(31);
                    buf[..n].copy_from_slice(&caps.name.as_bytes()[..n]);
                    put(argp, size, &buf[..n + 1])
                }
                None => super::ENOENT,
            }
        }
        0x09 => {
            // EVIOCGEFFECTS: 4 bytes, written regardless of size field.
            let bytes: [u8; 4] = [0, 0, 0, 0];
            if !validate_user_write_range(argp, 4) {
                return EFAULT;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), argp as *mut u8, 4);
            }
            0
        }
        0x0A => {
            // EVIOCGMTSLOTS: returns one __s32 tracking ID per active MT slot,
            // up to `size / 4` slots. Inactive slots report -1.
            let n_slots = (size as usize).min(40) / 4;
            let map = crate::drivers::keyboard::INPUT_DEV.lock();
            let d = match map.get(&dev) {
                Some(d) => d,
                None => return super::ENOENT,
            };
            let mut out = [0i32; 10];
            for (i, s) in d.slots.iter().enumerate().take(10) {
                out[i] = s.tracking_id;
            }
            drop(map);
            let bytes = unsafe {
                core::slice::from_raw_parts_mut(out.as_ptr() as *mut u8, n_slots * 4)
            };
            if !validate_user_write_range(argp, bytes.len()) {
                return EFAULT;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(out.as_ptr() as *const u8, argp as *mut u8, bytes.len());
            }
            0
        }
        0x07 | 0x08 => {
            // PHYS / UNIQ: empty string, 1 byte.
            let bytes: [u8; 1] = [0];
            if !validate_user_write_range(argp, 1) {
                return EFAULT;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), argp as *mut u8, 1);
            }
            0
        }
        0x0C => {
            // EVIOCGPROP: 16 bytes, written regardless of size field.
            let bytes: [u8; 16] = [0; 16];
            if !validate_user_write_range(argp, 16) {
                return EFAULT;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), argp as *mut u8, 16);
            }
            0
        }
        0x18 => {
            // EVIOCGKEY: return shadow pressed key bitmap
            let key_state = match crate::drivers::keyboard::INPUT_DEV.lock().get(&dev) {
                Some(d) => d.key_state,
                None => return super::ENOENT,
            };
            put(argp, size, &key_state)
        }
        0x19 => {
            // EVIOCGLED: return shadow LED state — 1 byte.
            let led_state = match crate::drivers::keyboard::INPUT_DEV.lock().get(&dev) {
                Some(d) => d.led_state,
                None => return super::ENOENT,
            };
            let bytes: [u8; 1] = [led_state];
            if !validate_user_write_range(argp, 1) {
                return EFAULT;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), argp as *mut u8, 1);
            }
            0
        }
        0x1A => {
            // EVIOCLED / EVIOCSLED: set LED state
            if !validate_user_read_range(argp, 1) {
                return EFAULT;
            }
            let val = unsafe { *(argp as *const u8) };
            let mut map = crate::drivers::keyboard::INPUT_DEV.lock();
            if let Some(d) = map.get_mut(&dev) {
                d.led_state = val;
                // Forward LED state to physical hardware (P3 Task 3).
                // PS/2: send "Set LEDs" command 0xED followed by the mask byte.
                // USB HID: send SET_REPORT (Output report) to each keyboard.
                drop(map);
                // arch-seam: PS/2 keyboard controller LED command (x86_64-only hardware).
                unsafe { crate::arch::x86_64::cpu::ps2_set_leds(val) };
                crate::drivers::usb::xhci::set_keyboard_leds(val);
                0
            } else {
                super::ENOENT
            }
        }
        0x1B => {
            // EVIOCGSND: 8 bytes, written regardless of size field.
            let bytes: [u8; 8] = [0; 8];
            if !validate_user_write_range(argp, 8) {
                return EFAULT;
            }
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), argp as *mut u8, 8);
            }
            0
        }
        // EVIOCGRAB: _IOW('E', 0x90, int) == 0x40044590. The decoder above
        // takes nr = cmd & 0xFF, so this arm must key on 0x90 — it used to
        // match 0x28, which is EVIOCGBIT(8, len) with an invalid EV type, so
        // a real EVIOCGRAB fell through to ENOTTY and `grabbed_by` was
        // unreachable dead code.
        0x90 => {
            // Linux always passes a 4-byte int by pointer; anything narrower
            // is malformed. Reading the pointer *value* as the flag (the old
            // behaviour for size < 4) would make a short ioctl arbitrarily
            // grab or ungrab.
            if size < 4 {
                return EINVAL;
            }
            if !validate_user_read_range(argp, 4) {
                return EFAULT;
            }
            let val = unsafe { *(argp as *const i32) };

            let mut map = crate::drivers::keyboard::INPUT_DEV.lock();
            let Some(d) = map.get_mut(&dev) else { return super::ENOENT };
            if val != 0 {
                // Request grab
                if let Some(other) = d.grabbed_by {
                    if other != reader_key {
                        return super::EBUSY;
                    }
                }
                d.grabbed_by = Some(reader_key);
            } else {
                // Release grab
                if d.grabbed_by == Some(reader_key) {
                    d.grabbed_by = None;
                }
            }
            0
        }
        0x20..=0x3F => {
            // EVIOCGBIT(type, len): type = nr - 0x20, served from INPUT_CAPS.
            let etype = nr - 0x20;
            let caps = match crate::drivers::keyboard::INPUT_CAPS.lock().get(&dev).copied() {
                Some(c) => c,
                None => return super::ENOENT,
            };
            let mut buf = [0u8; 256];
            let set = |buf: &mut [u8], bit: usize| {
                if bit / 8 < buf.len() {
                    buf[bit / 8] |= 1 << (bit % 8);
                }
            };
            match etype {
                0 => {
                    // Event types present, straight from the caps ev mask.
                    for bit in 0..64usize {
                        if caps.ev & (1 << bit) != 0 {
                            set(&mut buf, bit);
                        }
                    }
                }
                0x01 => {
                    // Key/button bitmap, copied byte-wise from caps.
                    buf[..caps.key.len()].copy_from_slice(&caps.key);
                }
                0x02 => {
                    // REL axes from caps; nonzero rel implies REL_WHEEL=8
                    // (matches the mouse_caps encoding).
                    for bit in 0..8usize {
                        if caps.rel & (1 << bit) != 0 {
                            set(&mut buf, bit);
                        }
                    }
                    if caps.rel != 0 {
                        set(&mut buf, 8);
                    }
                }
                0x03 => {
                    // ABS axes from caps
                    for bit in 0..8usize {
                        if caps.abs & (1 << bit) != 0 {
                            set(&mut buf, bit);
                        }
                    }
                }
                _ => {}
            }
            put(argp, size, &buf)
        }
        0x40..=0x5F => {
            // EVIOCGABS(abs): abs = nr - 0x40
            let abs = nr - 0x40;
            if abs >= 8 {
                return super::EINVAL;
            }
            let caps = match crate::drivers::keyboard::INPUT_CAPS.lock().get(&dev).copied() {
                Some(c) => c,
                None => return super::ENOENT,
            };
            if caps.abs & (1 << abs) == 0 {
                return super::EINVAL;
            }
            let val = {
                let map = crate::drivers::keyboard::INPUT_DEV.lock();
                map.get(&dev).map(|d| d.abs_vals[abs]).unwrap_or(0)
            };
            let (min, max, fuzz, flat, res) = (
                caps.abs_info[abs].1,
                caps.abs_info[abs].2,
                caps.abs_info[abs].3,
                caps.abs_info[abs].4,
                caps.abs_info[abs].5,
            );
            // struct input_absinfo { value: i32, minimum: i32, maximum: i32, fuzz: i32, flat: i32, resolution: i32 }
            let mut buf = [0u8; 24];
            buf[0..4].copy_from_slice(&val.to_le_bytes());
            buf[4..8].copy_from_slice(&min.to_le_bytes());
            buf[8..12].copy_from_slice(&max.to_le_bytes());
            buf[12..16].copy_from_slice(&fuzz.to_le_bytes());
            buf[16..20].copy_from_slice(&flat.to_le_bytes());
            buf[20..24].copy_from_slice(&res.to_le_bytes());
            put(argp, size, &buf)
        }
        0x91 => {
            // EVIOCREVOKE: revoke device access
            0
        }
        0xA0 => {
            // EVIOCSCLOCKID: set clockid
            0
        }
        _ => super::ENOTTY,
    }
}

/// `<linux/fb.h>` wire layouts (x86_64): fb_bitfield=12B,
/// fb_var_screeninfo=160B, fb_fix_screeninfo=80B — host-verified against
/// the system header (artifacts/u7f-prep/fb_sizes.{c,txt}); the const
/// asserts below re-pin the sizes in-kernel so a layout edit fails here.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FbBitfield {
    offset: u32,
    length: u32,
    msb_right: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FbVarScreeninfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: FbBitfield,
    green: FbBitfield,
    blue: FbBitfield,
    transp: FbBitfield,
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    pixclock: u32,
    left_margin: u32,
    right_margin: u32,
    upper_margin: u32,
    lower_margin: u32,
    hsync_len: u32,
    vsync_len: u32,
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FbFixScreeninfo {
    id: [u8; 16],
    smem_start: u64,
    smem_len: u32,
    type_: u32, // FB_TYPE_PACKED_PIXELS = 0
    type_aux: u32,
    visual: u32, // FB_VISUAL_TRUECOLOR = 2
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: u64,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

const _: () = assert!(core::mem::size_of::<FbBitfield>() == 12);
const _: () = assert!(core::mem::size_of::<FbVarScreeninfo>() == 160);
const _: () = assert!(core::mem::size_of::<FbFixScreeninfo>() == 80);

pub(crate) fn sys_ioctl(fd: usize, cmd: u64, argp: u64) -> u64 {
    let arc_opt = {
        if let Some(proc) = crate::tasks::current_process() {
            let p = proc.lock();
            p.files.lock().fd_table.get(fd).cloned().flatten()
        } else {
            None
        }
    };

    if let Some(arc_vnode) = &arc_opt {
        let open_file = arc_vnode.lock();
        match &open_file.vnode {
            crate::fs::vfs::VNode::DspAudioDevice => {
                drop(open_file);
                return crate::drivers::audio::vfs_node::dsp_ioctl(cmd, argp);
            }
            crate::fs::vfs::VNode::SndControlDevice { card } => {
                let card_no = *card;
                drop(open_file);
                let Some(c) = crate::drivers::sound::card(card_no) else {
                    return super::ENODEV;
                };
                return match crate::drivers::sound::sys_result(crate::drivers::sound::ctl::ioctl(&c, cmd as u32, argp)) {
                    Ok(v) => v as u64,
                    Err(e) => e,
                };
            }
            crate::fs::vfs::VNode::SndPcmDevice { sub } => {
                let sub = sub.clone();
                let nonblock = open_file.flags & 0o4000 != 0;
                drop(open_file);
                return match crate::drivers::sound::sys_result(sub.ioctl(cmd as u32, argp, nonblock)) {
                    Ok(v) => v as u64,
                    Err(e) => e,
                };
            }
            crate::fs::vfs::VNode::DrmDevice { minor, file_id } => {
                let minor = *minor;
                let file_id = *file_id;
                drop(open_file);
                return crate::drivers::drm::drm_ioctl_file(cmd, argp, minor, file_id);
            }
            crate::fs::vfs::VNode::BlockDevice { disk_id, .. } => {
                let disk_id = *disk_id;
                drop(open_file);
                // BLKGETSIZE64 = _IOR(0x12, 114, size_t) = 0x80081272
                if cmd == 0x8008_1272 {
                    if !validate_user_write_range(argp, 8) {
                        return EFAULT;
                    }
                    let size = crate::drivers::block::disk_capacity_bytes(disk_id).unwrap_or(0) as u64;
                    unsafe {
                        core::ptr::write_unaligned(argp as *mut u64, size);
                    }
                    return 0;
                }
                // BLKSSZGET = 0x1268: logical sector size.
                if cmd == 0x1268 {
                    if !validate_user_write_range(argp, 4) {
                        return EFAULT;
                    }
                    let ssz: u32 = crate::drivers::block::LOGICAL_SECTOR_SIZE as u32;
                    unsafe {
                        core::ptr::write_unaligned(argp as *mut u32, ssz);
                    }
                    return 0;
                }
                return super::ENOTTY;
            }
            crate::fs::vfs::VNode::FsNode { node, .. } => {
                // V4L2: /dev/video* is an FsNode wrapper over the media
                // core. Clone the per-open state out, drop the guard
                // (DQBUF/read can block), then dispatch.
                let video = node
                    .as_any()
                    .downcast_ref::<crate::drivers::media::videodev::VideoNode>()
                    .map(|v| v.file().clone());
                if let Some(file) = video {
                    let nonblock = open_file.flags & 0o4000 != 0;
                    drop(open_file);
                    return crate::drivers::media::videodev::video_ioctl(&file, cmd, argp, nonblock);
                }
            }
            crate::fs::vfs::VNode::DmaBuf(_) => {
                drop(open_file);
                if cmd == drm_uapi::DMA_BUF_IOCTL_SYNC {
                    if !validate_user_read_range(argp, 8) {
                        return EFAULT;
                    }
                    let flags = unsafe { core::ptr::read_unaligned(argp as *const u64) };
                    const SYNC_MASK: u64 = (drm_uapi::DMA_BUF_SYNC_RW
                        | drm_uapi::DMA_BUF_SYNC_START
                        | drm_uapi::DMA_BUF_SYNC_END) as u64;
                    if flags & !SYNC_MASK != 0 {
                        return EINVAL;
                    }
                    return 0; // memory is shared/coherent; sync is a no-op
                }
                return super::ENOTTY;
            }
            crate::fs::vfs::VNode::SyncFile { fence } => {
                let fence = fence.clone();
                drop(open_file);
                return match crate::drivers::drm::sync_file::ioctl(&fence, cmd as u32, argp) {
                    Ok(v) => v as u64,
                    Err(e) => e,
                };
            }
            crate::fs::vfs::VNode::SyncObjFile { .. } => {
                drop(open_file);
                return super::ENOTTY;
            }
            crate::fs::vfs::VNode::SeccompListener(listener) => {
                let listener = listener.clone();
                drop(open_file);
                return crate::syscalls::seccomp::listener_ioctl(
                    &listener, cmd, argp,
                );
            }
            crate::fs::vfs::VNode::InputEventDevice { minor }
            | crate::fs::vfs::VNode::InputMiceDevice { minor } => {
                // ponytail: per-device caps from the live table; node freed
                // since open → ENOENT, never a stale alias.
                let minor = *minor;
                let reader_key = Arc::as_ptr(arc_vnode) as usize;
                drop(open_file);
                return input_evdev_ioctl(cmd, argp, minor, reader_key);
            }
            crate::fs::vfs::VNode::Pipe { .. } => {
                drop(open_file);
                // FIONREAD falls through to the generic handler below, which
                // writes the real readable byte count; other pipe ioctls
                // keep the historical fallback.
                if cmd != 0x541B {
                    return super::EINVAL; // fallback to fcntl
                }
            }
            _ => {}
        }
    }

    // Interface ioctls on socket fds (SIOCGIFINDEX/FLAGS/ADDR/...).
    if let Some(r) = crate::syscalls::net::interface_ioctl(fd as i32, cmd, argp) {
        return r;
    }

    // Framebuffer ioctls (<linux/fb.h>): FBIOGET_VSCREENINFO=0x4600,
    // FBIOPUT_VSCREENINFO=0x4601, FBIOGET_FSCREENINFO=0x4602,
    // FBIOPAN_DISPLAY=0x4606, FBIOBLANK=0x4611. Placement unchanged:
    // still not gated on VNode::FbDevice (pre-existing fallthrough).
    if cmd == 0x4606 {
        // FBIOPAN_DISPLAY: arg -> fb_var_screeninfo. One virtual page,
        // no hardware panning to apply: validate like Linux, accept,
        // no-op (xoffset/yoffset intentionally ignored).
        if !validate_user_read_range(argp, core::mem::size_of::<FbVarScreeninfo>()) {
            return EFAULT;
        }
        return 0;
    }
    if cmd == 0x4611 {
        // FBIOBLANK: arg is the blank level BY VALUE, not a pointer —
        // never dereference it. No blanking implemented (screen stays
        // on); accept-and-ignore so probe paths don't fail spuriously.
        return 0;
    }
    if cmd == 0x4600 || cmd == 0x4601 {
        if !validate_user_write_range(argp, core::mem::size_of::<FbVarScreeninfo>()) {
            return EFAULT;
        }
        let (w, h, stride) = unsafe {
            crate::graphics::FRAMEBUFFER_INFO
                .map(|fb| (fb.width as u32, fb.height as u32, fb.stride as u32))
                .unwrap_or((1280, 800, 1280))
        };
        // Existing field values preserved (xres_virtual=stride from the
        // old 28B stub); everything else zero except the bitfields.
        // 32bpp u32 LE pixel is 0xAARRGGBB in memory (Display packs
        // R<<16|G<<8|B — graphics/color.rs `as_u32_bgr`), hence:
        let var = FbVarScreeninfo {
            xres: w,
            yres: h,
            xres_virtual: stride,
            yres_virtual: h,
            bits_per_pixel: 32,
            red: FbBitfield { offset: 16, length: 8, msb_right: 0 },
            green: FbBitfield { offset: 8, length: 8, msb_right: 0 },
            blue: FbBitfield { offset: 0, length: 8, msb_right: 0 },
            transp: FbBitfield { offset: 24, length: 8, msb_right: 0 },
            ..Default::default()
        };
        unsafe {
            // SAFETY: argp validated for exactly size_of::<FbVarScreeninfo>()
            // writable bytes above; `var` is a live stack value of that size.
            core::ptr::copy_nonoverlapping(
                &var as *const FbVarScreeninfo as *const u8,
                argp as *mut u8,
                core::mem::size_of::<FbVarScreeninfo>(),
            );
        }
        return 0;
    }
    if cmd == 0x4602 {
        if !validate_user_write_range(argp, core::mem::size_of::<FbFixScreeninfo>()) {
            return EFAULT;
        }
        let (line_len, smem_start, smem_len) = unsafe {
            crate::graphics::FRAMEBUFFER_INFO
                .map(|fb| ((fb.stride * 4) as u32, fb.address.0, fb.size as u32))
                .unwrap_or((1280 * 4, 0, 1280 * 4 * 800))
        };
        let mut fix = FbFixScreeninfo {
            smem_start,
            smem_len,
            visual: 2, // FB_VISUAL_TRUECOLOR; type=0=FB_TYPE_PACKED_PIXELS via Default
            line_length: line_len,
            ..Default::default()
        };
        fix.id[..10].copy_from_slice(b"DragOS GOP");
        unsafe {
            // SAFETY: argp validated for exactly size_of::<FbFixScreeninfo>()
            // writable bytes above; `fix` is a live stack value of that size.
            core::ptr::copy_nonoverlapping(
                &fix as *const FbFixScreeninfo as *const u8,
                argp as *mut u8,
                core::mem::size_of::<FbFixScreeninfo>(),
            );
        }
        return 0;
    }

    // TIOCGPTN = 0x80045430 (Get PTY number)
    if cmd == 0x80045430 {
        if !validate_user_write_range(argp, core::mem::size_of::<u32>()) {
            return EFAULT;
        }
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            if let crate::fs::vfs::VNode::PtyMaster(pty) = &of.vnode {
                let id = pty.lock().id;
                unsafe {
                    *(argp as *mut u32) = id;
                }
                return 0;
            }
        }
        return super::ENOTTY;
    }
    // TIOCSPTLCK = 0x40045431 (Lock/unlock PTY slave)
    if cmd == 0x40045431 {
        if !validate_user_read_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        let lock_val = unsafe { *(argp as *const i32) };
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            if let crate::fs::vfs::VNode::PtyMaster(pty) = &of.vnode {
                pty.lock().locked = lock_val != 0;
                return 0;
            }
        }
        return super::ENOTTY;
    }
    // TIOCGPTLCK = 0x80045439 (query PTY slave lock state, master only;
    // _IOR('T', 0x39, int) per asm-generic/ioctls.h)
    if cmd == 0x80045439 {
        if !validate_user_write_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            if let crate::fs::vfs::VNode::PtyMaster(pty) = &of.vnode {
                let locked = pty.lock().locked;
                drop(of);
                unsafe { *(argp as *mut i32) = if locked { 1 } else { 0 }; }
                return 0;
            }
            return super::ENOTTY;
        }
    }
    // TIOCOUTQ = 0x5411 (bytes in output queue)
    if cmd == 0x5411 {
        if !validate_user_write_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            let n = match &of.vnode {
                // Master: bytes written but not yet consumed by the slave.
                crate::fs::vfs::VNode::PtyMaster(pty) => pty.lock().m2s.len() as i32,
                // Slave: output moves straight into the master buffer, so
                // the line-discipline output queue is empty (Linux: 0).
                crate::fs::vfs::VNode::PtySlave(_) => 0,
                crate::fs::vfs::VNode::TtyDevice { .. } => 0,
                _ => return super::ENOTTY,
            };
            drop(of);
            unsafe { *(argp as *mut i32) = n; }
            return 0;
        }
    }
    // TIOCSTI = 0x5412 (inject a byte into the input queue, as if typed)
    if cmd == 0x5412 {
        if !validate_user_read_range(argp, 1) {
            return EFAULT;
        }
        let b = unsafe { *(argp as *const u8) };
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::PtySlave(pty) => {
                    let pty = pty.clone();
                    drop(of);
                    crate::fs::pty::pty_inject(&pty, b);
                    return 0;
                }
                crate::fs::vfs::VNode::TtyDevice { vt } => {
                    let vt = *vt;
                    drop(of);
                    let (act, eff_vt) = if vt == 0 {
                        let active = crate::graphics::vt::active_vt_number();
                        (crate::tty::input_byte(active, b), active)
                    } else {
                        (crate::tty::input_byte(vt, b), vt)
                    };
                    crate::tty::dispatch(act, eff_vt);
                    return 0;
                }
                _ => return super::ENOTTY,
            }
        }
    }
    // TIOCGPTPEER = 0x5441 (Safely open the slave side of a pty master).
    // Linux returns a fresh fd for the peer; argp holds open flags.
    // OpenSSH >= 9.x uses this as its primary slave-open path — without it
    // sshd's pty_allocate fails and the session is torn down.
    if cmd == 0x5441 {
        // ponytail: _IO — argp IS the flags value (O_RDWR|O_NOCTTY...), not
        // a pointer. Reading it as a pointer EFAULTs (sshd passes ~0).
        let peer_flags = argp & 0xFFFF;
        // Linux ptm_open_peer: get_unused_fd_flags(O_RDWR | (flags & O_CLOEXEC)).
        // The 0xFFFF mask above deliberately drops the high flag bits from
        // the OpenFile status word, so FD_CLOEXEC is taken from the raw arg.
        let cloexec = (argp & 0o2000000) != 0; // O_CLOEXEC
        let pty = if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::PtyMaster(pty) => pty.clone(),
                _ => return super::ENOTTY,
            }
        } else {
            return super::EBADF;
        };
        // ponytail: same open-description setup as open_path's slave branch.
        // Locks are sequential, never nested: of-guard dropped above, then
        // pty (leaf), then CPUS (current_thread) + process (innermost).
        // ponytail: path must be the real /dev/pts/<id> — glibc ttyname()
        // resolves it via /proc/self/fd readlink; a fake path breaks sshd's
        // controlling-tty setup and the session dies.
        let peer_id = pty.lock().id;
        let slave = Arc::new(SpinLock::new(crate::fs::vfs::OpenFile {
            vnode: crate::fs::vfs::VNode::PtySlave(pty.clone()),
            flags: peer_flags,
            path: alloc::format!("/dev/pts/{}", peer_id),
        }));
        crate::fs::pty::pty_acquire(&pty, false);
        let thread = match crate::tasks::current_thread() {
            Some(t) => t,
            None => return super::EBADF,
        };
        let proc_tmp = thread.lock().process.clone(); let mut p = proc_tmp.lock();
        {
            let mut files = p.files.lock();
            for i in 0..files.fd_table.len() {
                if files.fd_table[i].is_none() {
                    files.fd_table[i] = Some(slave.clone());
                    files.fd_cloexec[i] = cloexec;
                    return i as u64;
                }
            }
        }
        p.files.lock().fd_table.push(Some(slave));
        p.files.lock().fd_cloexec.push(cloexec);
        return (p.files.lock().fd_table.len() - 1) as u64;
    }
    // TIOCPKT = 0x5420 / TIOCGPKT = 0x80045438
    if cmd == 0x5420 || cmd == 0x80045438 {
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            if let crate::fs::vfs::VNode::PtyMaster(pty) = &of.vnode {
                if cmd == 0x80045438 {
                    if !validate_user_write_range(argp, core::mem::size_of::<i32>()) {
                        return EFAULT;
                    }
                    unsafe { *(argp as *mut i32) = if pty.lock().packet_mode { 1 } else { 0 }; }
                } else {
                    if !validate_user_read_range(argp, core::mem::size_of::<i32>()) {
                        return EFAULT;
                    }
                    pty.lock().packet_mode = unsafe { *(argp as *const i32) } != 0;
                }
                return 0;
            }
        }
        return super::ENOTTY;
    }
    /// Which VT an open fd names, if it names a terminal.
///
/// Used by `TIOCSCTTY`, which receives a *fd*, not a path — resolving the VT
/// has to go through the fd table, and a `TtyDevice { vt: 0 }` (the `/dev/tty`
/// alias) resolves to whichever VT is active at the moment of the call, which
/// is the whole point of that alias.
fn current_tty_vt_of(fd: usize) -> Option<u16> {
    let t = crate::tasks::current_thread()?;
    let proc_arc = t.lock().process.clone();
    let proc = proc_arc.lock();
    let files_guard = proc.files.lock();
    let f = files_guard.fd_table.get(fd)?.as_ref()?;
    let g = f.lock();
    match &g.vnode {
        VNode::TtyDevice { vt } => Some(if *vt == 0 {
            crate::graphics::vt::active_vt_number()
        } else {
            *vt
        }),
        // A pty counts as a terminal too: sshd and zellij set the controlling
        // terminal on a pty slave, and refusing would break every such program.
        VNode::PtySlave(pty) => {
            let id = pty.lock().id;
            Some(1000 + id as u16)
        }
        _ => None,
    }
}

// TIOCSCTTY = 0x540E (Set controlling tty)
    //
    // This used to `return 0` without recording anything, so a session could
    // believe it had a controlling terminal and never be told otherwise — and
    // `ISIG` had no group to signal. The arg is an fd to open the tty on; we
    // record the VT that fd names.
    if cmd == 0x540E {
        // Linux ABI: `ioctl(fd, TIOCSCTTY, arg)` where *fd* is the terminal's
        // own file descriptor (the dispatcher's first argument) and *arg* is
        // the steal flag (0 = don't steal). Claim the terminal behind `fd`.
        let tty_fd = fd;
        let vt = match current_tty_vt_of(tty_fd) {
            Some(v) => v,
            None => return ENOTTY,
        };
        // Linux: a session has at most one controlling terminal. Claiming a
        // second one is refused unless the same session already owns it.
        let me_sid = with_current_process(|p| p.sid);
        let owner = with_current_process(|p| p.ctty_owner_sid);
        if owner != 0 && owner != me_sid {
            return crate::syscalls::EPERM;
        }
        // The claiming process must be a session leader without a controlling
        // terminal, or the terminal's foreground group is unset.
        with_current_process(|p| {
            p.ctty_vt = vt;
            p.ctty_owner_sid = p.sid;
        });
        // Make this group the terminal's foreground group.
        crate::tty::set_fg_pgid(vt, with_current_process(|p| p.pgid as i32));
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            if let crate::fs::vfs::VNode::PtySlave(pty) = &of.vnode {
                let mut pp = pty.lock();
                pp.pgrp = with_current_process(|p| p.pgid as i32);
                pp.fg_explicit = true;
            }
        }
        return 0;
    }
    // TIOCNOTTY = 0x5422
    //
    // Releases the calling process's controlling terminal. Linux then blocks
    // further reads from its tty, because there is no foreground group to
    // check against; we drop the association and let the tty default to
    // "no job control" rather than synthesising SIGTTIN on every read.
    if cmd == 0x5422 {
        with_current_process(|p| {
            p.ctty_vt = 0;
            p.ctty_owner_sid = 0;
        });
        return 0;
    }

    // TCGETS = 0x5401
    if cmd == 0x5401 {
        // Standard Linux 36-byte struct termios
        if !validate_user_write_range(argp, 36) {
            return EFAULT;
        }
        // A TtyDevice carries per-VT termios, so TCGETS on /dev/tty3 returns VT 3's
        // settings rather than a discarded default -- which is what a client
        // needs before it can make an informed decision about raw mode.
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            if let crate::fs::vfs::VNode::TtyDevice { vt } = &of.vnode {
                let vt = *vt;
                drop(of);
                let termios = crate::tty::termios(vt);
                unsafe {
                    core::ptr::write(argp as *mut crate::fs::pty::Termios, termios);
                }
                return 0;
            }
        }
        let termios = if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::PtyMaster(pty) | crate::fs::vfs::VNode::PtySlave(pty) => {
                    Some(pty.lock().termios)
                }
                _ => None,
            }
        } else {
            None
        };
        // isatty() is TCGETS success: a non-terminal must fail ENOTTY,
        // never report fabricated defaults (Linux behaviour).
        let Some(termios) = termios else {
            if arc_opt.is_some() {
                return super::ENOTTY;
            }
            // Bad fd: fall out of this block to the EBADF tail below.
            return super::EBADF;
        };

        unsafe {
            let ptr = argp as *mut crate::fs::pty::Termios;
            core::ptr::write(ptr, termios);
        }
        return 0;
    }
    if cmd == 0x5402 || cmd == 0x5403 || cmd == 0x5404 {
        if !validate_user_read_range(argp, 36) {
            return EFAULT;
        }
        // TCSETS on a VT must actually take effect. It previously fell through
        // the `_ => {}` arm and was accepted-and-ignored, so a client could
        // never put a VT into raw mode -- which is the first thing every
        // full-screen program does, and the reason one could not run here.
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            if let crate::fs::vfs::VNode::TtyDevice { vt } = &of.vnode {
                let vt = *vt;
                drop(of);
                let new_termios = unsafe { core::ptr::read(argp as *const crate::fs::pty::Termios) };
                crate::tty::set_termios(vt, new_termios);
                return 0;
            }
        }
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::PtyMaster(pty) | crate::fs::vfs::VNode::PtySlave(pty) => {
                    let new_termios = unsafe { core::ptr::read(argp as *const crate::fs::pty::Termios) };
                    pty.lock().termios = new_termios;
                }
                _ => return super::ENOTTY,
            }
        } else {
            return super::EBADF;
        }
        return 0;
    }
    // TCGETS2 = 0x802C542A
    if cmd == 0x802C542A {
        if !validate_user_write_range(argp, 44) {
            return EFAULT;
        }
        let termios_opt = if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::PtyMaster(pty) | crate::fs::vfs::VNode::PtySlave(pty) => {
                    Some(pty.lock().termios)
                }
                crate::fs::vfs::VNode::TtyDevice { vt } => {
                    let vt = *vt;
                    drop(of);
                    Some(crate::tty::termios(vt))
                }
                _ => None,
            }
        } else {
            None
        };
        let Some(termios) = termios_opt else {
            if arc_opt.is_some() {
                return super::ENOTTY;
            }
            return super::EBADF;
        };

        unsafe {
            core::ptr::write_bytes(argp as *mut u8, 0, 44);
            let ptr = argp as *mut u32;
            *ptr.add(0) = termios.c_iflag;
            *ptr.add(1) = termios.c_oflag;
            *ptr.add(2) = termios.c_cflag;
            *ptr.add(3) = termios.c_lflag;
            *(argp.wrapping_add(16) as *mut u8) = termios.c_line;
            core::ptr::copy_nonoverlapping(termios.c_cc.as_ptr(), argp.wrapping_add(17) as *mut u8, 19);
            *(argp.wrapping_add(36) as *mut u32) = 38400; // ispeed
            *(argp.wrapping_add(40) as *mut u32) = 38400; // ospeed
        }
        return 0;
    }
    // TCSETS2 = 0x402C542B, TCSETSW2 = 0x402C542C, TCSETSF2 = 0x402C542D
    if cmd == 0x402C542B || cmd == 0x402C542C || cmd == 0x402C542D {
        if !validate_user_read_range(argp, 44) {
            return EFAULT;
        }
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::PtyMaster(pty) | crate::fs::vfs::VNode::PtySlave(pty) => {
                    let ptr = argp as *const u32;
                    let mut termios = crate::fs::pty::Termios::default();
                    unsafe {
                        termios.c_iflag = *ptr.add(0);
                        termios.c_oflag = *ptr.add(1);
                        termios.c_cflag = *ptr.add(2);
                        termios.c_lflag = *ptr.add(3);
                        termios.c_line = *(argp.wrapping_add(16) as *const u8);
                        core::ptr::copy_nonoverlapping(argp.wrapping_add(17) as *const u8, termios.c_cc.as_mut_ptr(), 19);
                    }
                    pty.lock().termios = termios;
                }
                _ => return super::ENOTTY,
            }
        } else {
            return super::EBADF;
        }
        return 0;
    }
    // TIOCGPGRP = 0x540F, TIOCSPGRP = 0x5410
    //
    // The foreground pgid is stored globally, but the ioctl must return it in
    // the caller's pid namespace — the same translation sys_getpgid applies.
    // Returning the raw global pid here made tcgetpgrp() disagree with
    // getpgrp() for every exec'd process (each gets a fresh root namespace
    // where it registers as local pid 1), so bash's initialize_job_control
    // looped 17 times on SIGTTIN and gave up with
    // "no job control in background". TIOCSPGRP translates the other way.
    if cmd == 0x540F {
        if !validate_user_write_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        let global_fg: u64 = if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::TtyDevice { vt } => {
                    let vt = *vt;
                    drop(of);
                    let g = crate::tty::get_fg_pgid(vt);
                    if g > 0 {
                        g as u64
                    } else {
                        with_current_process(|p| p.pid)
                    }
                }
                crate::fs::vfs::VNode::PtyMaster(pty) | crate::fs::vfs::VNode::PtySlave(pty) => {
                    let p = pty.lock().pgrp;
                    drop(of);
                    if p != 0 {
                        p as u64
                    } else {
                        with_current_process(|p| p.pid)
                    }
                }
                _ => 0,
            }
        } else {
            0
        };
        if global_fg == 0 {
            if arc_opt.is_some() {
                return super::ENOTTY;
            }
            return super::EBADF;
        }
        let pgid = with_current_process(|p| {
            p.namespaces
                .pidns
                .to_local(global_fg)
                .map(|l| l as i32)
                .unwrap_or(global_fg as i32)
        });
        unsafe {
            *(argp as *mut i32) = pgid;
        }
        return 0;
    }
    if cmd == 0x5410 {
        if !validate_user_read_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        let new_pgid_local = unsafe { *(argp as *const i32) };
        // Userspace passes a pgid in its own pid namespace; the tty stores
        // global pgids (is_foreground compares against Process::pgid), so
        // translate local -> global here, mirroring TIOCGPGRP above.
        let new_pgid = with_current_process(|p| {
            if new_pgid_local > 0 {
                p.namespaces
                    .pidns
                    .to_global(new_pgid_local as u32)
                    .map(|g| g as i32)
                    .unwrap_or(new_pgid_local)
            } else {
                new_pgid_local
            }
        });
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            if let crate::fs::vfs::VNode::TtyDevice { vt } = &of.vnode {
                let vt = *vt;
                drop(of);
                crate::tty::set_fg_pgid(vt, new_pgid);
                return 0;
            }
        }
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::PtyMaster(pty) | crate::fs::vfs::VNode::PtySlave(pty) => {
                    let mut pp = pty.lock();
                    pp.pgrp = new_pgid;
                    pp.fg_explicit = true;
                    drop(pp);
                    // A group moved into the foreground must be woken if it is
                    // parked in the terminal-job-control wait. `tcsetpgrp` is
                    // the other half of SIGCONT: a shell that foregrounds a
                    // job (rather than signalling it) must let its read
                    // proceed. Without this the thread stays asleep in
                    // `JobControl` and never re-runs its foreground check.
                    crate::tasks::wake_jobcontrol_waiters();
                }
                _ => {}
            }
        }
        return 0;
    }
    // TIOCGWINSZ = 0x5413
    if cmd == 0x5413 {
        if !validate_user_write_range(argp, core::mem::size_of::<crate::fs::pty::WinSize>()) {
            return EFAULT;
        }
        // A VT reports its real grid size. This matters: zellij and every other
        // full-screen program size themselves from TIOCGWINSZ, and a default
        // 24x80 on an 88x34 console makes them draw in the wrong place.
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            if let crate::fs::vfs::VNode::TtyDevice { vt } = &of.vnode {
                let vt = *vt;
                drop(of);
                let ws = crate::tty::winsize(vt);
                unsafe {
                    core::ptr::write(argp as *mut crate::fs::pty::WinSize, ws);
                }
                return 0;
            }
        }
        let ws_opt = if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::PtyMaster(pty) | crate::fs::vfs::VNode::PtySlave(pty) => {
                    Some(pty.lock().winsize)
                }
                _ => None,
            }
        } else {
            None
        };
        let Some(ws) = ws_opt else {
            if arc_opt.is_some() {
                return super::ENOTTY;
            }
            return super::EBADF;
        };

        unsafe {
            core::ptr::write(argp as *mut crate::fs::pty::WinSize, ws);
        }
        return 0;
    }
    // TIOCSWINSZ = 0x5414
    if cmd == 0x5414 {
        if !validate_user_read_range(argp, core::mem::size_of::<crate::fs::pty::WinSize>()) {
            return EFAULT;
        }
        let ws = unsafe { core::ptr::read(argp as *const crate::fs::pty::WinSize) };
        // TIOCSWINSZ on a VT: record it, then SIGWINCH the foreground group.
        // A client that resizes expects to be told, not to poll.
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            if let crate::fs::vfs::VNode::TtyDevice { vt } = &of.vnode {
                let vt = *vt;
                drop(of);
                let old_ws = crate::tty::winsize(vt);
                let changed = old_ws.ws_row != ws.ws_row
                    || old_ws.ws_col != ws.ws_col
                    || old_ws.ws_xpixel != ws.ws_xpixel
                    || old_ws.ws_ypixel != ws.ws_ypixel;
                crate::tty::set_winsize(vt, ws);
                if changed {
                    let pgid = crate::tty::get_fg_pgid(vt);
                    if pgid > 0 {
                        crate::syscalls::proc::sys_kill_pgrp(pgid as i64, 28);
                    }
                }
                return 0;
            }
        }
        // ponytail: signal after locks drop — set_winsize's SIGWINCH goes
        // through sys_kill (PROCESS_TABLE → SCHEDULER); the OpenFile/pty
        // guards must not be held across it (see PtyPair::set_winsize).
        let mut handled = false;
        let pgrp = if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::PtyMaster(pty) | crate::fs::vfs::VNode::PtySlave(pty) => {
                    handled = true;
                    pty.lock().set_winsize(ws)
                }
                _ => 0,
            }
        } else {
            0
        };
        if !handled {
            if arc_opt.is_some() {
                return super::ENOTTY;
            }
            return super::EBADF;
        }
        if pgrp > 0 {
            crate::syscalls::proc::sys_kill_pgrp(
                pgrp as i64,
                crate::arch::x86_64::abi::SIGWINCH,
            );
        }
        return 0;
    }
    // FIONBIO = 0x5421
    // ponytail: was a no-op stub; Rust std sets O_NONBLOCK via ioctl, so a
    // stub leaves wayland listeners blocking and accept() hangs forever.
    if cmd == 0x5421 {
        if !validate_user_read_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        let nonblock = unsafe { *(argp as *const i32) } != 0;
        if let Some(arc_vnode) = &arc_opt {
            let mut of = arc_vnode.lock();
            if nonblock {
                of.flags |= 0x800;
            } else {
                of.flags &= !0x800;
            }
            match &mut of.vnode {
                crate::fs::vfs::VNode::Pipe { nonblock: nb, .. } => *nb = nonblock,
                crate::fs::vfs::VNode::UnixSocket(sock) => sock.lock().nonblock = nonblock,
                crate::fs::vfs::VNode::InetSocket(inet) => inet.lock().nonblock = nonblock,
                _ => {}
            }
        }
        return 0;
    }
    // FIOASYNC = 0x5452: set/clear O_ASYNC, i.e. request SIGIO on readiness.
    //
    // This kernel does not deliver SIGIO, so the flag is recorded for
    // F_GETFL/F_SETFL parity but has no notification effect. The call must
    // still succeed: nginx sets it on the master<->worker channel socketpair
    // and aborts `ngx_spawn_process` if it fails, so a listener never gets a
    // worker. Static serving does not depend on the notification itself.
    if cmd == 0x5452 {
        if !validate_user_read_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        let on = unsafe { *(argp as *const i32) } != 0;
        if let Some(arc_vnode) = &arc_opt {
            let mut of = arc_vnode.lock();
            const O_ASYNC: u64 = 0x2000;
            if on {
                of.flags |= O_ASYNC;
            } else {
                of.flags &= !O_ASYNC;
            }
        }
        return 0;
    }
    // FIONREAD = 0x541B
    if cmd == 0x541B {
        if !validate_user_write_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        let mut available = 0i32;
        if let Some(arc_vnode) = &arc_opt {
            let of = arc_vnode.lock();
            match &of.vnode {
                crate::fs::vfs::VNode::Pipe { shared, end, .. } => {
                    let pb = shared.lock();
                    if *end == crate::fs::vfs::PipeEnd::Read {
                        available = pb.buffer.len() as i32;
                    }
                }
                crate::fs::vfs::VNode::PtyMaster(pty) => {
                    available = pty.lock().s2m.len() as i32;
                }
                crate::fs::vfs::VNode::PtySlave(pty) => {
                    available = pty.lock().m2s.len() as i32;
                }
                crate::fs::vfs::VNode::UnixSocket(sock) => {
                    available =
                        crate::syscalls::net::sock_fionread(sock);
                }
                crate::fs::vfs::VNode::InetSocket(inet) => {
                    available =
                        crate::syscalls::net::inet_fionread(inet);
                }
                crate::fs::vfs::VNode::UdpSocket(udp) => {
                    available =
                        crate::syscalls::net::udp_fionread(udp);
                }
                crate::fs::vfs::VNode::Inotify(st) => {
                    available =
                        crate::fs::inotify::queued_bytes(st) as i32;
                }
                _ => {}
            }
        }
        unsafe {
            *(argp as *mut i32) = available;
        }
        // TEMP-DIAG (ffspin): FIONREAD result trace for Firefox (pid 8);
        // REMOVE with the other ff traces after diagnosis.
        if matches!(crate::tasks::get_current_pid(), 6 | 10) {
            use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Relaxed);
            if n < 80 {
                crate::dprintln!("[fffionread] n={} fd={} avail={}", n, fd, available);
            }
        }
        return 0;
    }
    // FIOCLEX = 0x5451, FIONCLEX = 0x5450
    if cmd == 0x5451 || cmd == 0x5450 {
        return 0;
    }
    // VT / Console ioctls (for libseat / direct console management)
    // VT_OPENQRY = 0x5600: first VT not in use, for a compositor to take.
    if cmd == 0x5600 {
        if !validate_user_write_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        let n = crate::graphics::vt::open_query();
        unsafe { *(argp as *mut i32) = n as i32; }
        return 0;
    }
    // VT_GETMODE = 0x5601, VT_SETMODE = 0x5602
    if cmd == 0x5601 || cmd == 0x5602 {
        return 0;
    }
    // VT_GETSTATE = 0x5603: struct vt_stat { v_active: u16, v_signal: u16, v_state: u16 }
    if cmd == 0x5603 {
        if !validate_user_write_range(argp, 6) {
            return EFAULT;
        }
        let active = ACTIVE_VT.load(core::sync::atomic::Ordering::Relaxed);
        unsafe {
            let ptr = argp as *mut u16;
            *ptr.add(0) = active;
            *ptr.add(1) = 0; // v_signal
            *ptr.add(2) = 1 << active; // bitmask of active VTs
        }
        return 0;
    }
    // VT_ACTIVATE = 0x5606
    if cmd == 0x5606 {
        let n = argp as u16;
        let prev = ACTIVE_VT.load(core::sync::atomic::Ordering::Relaxed);
        // bind_graphical, not bare switch_vt: a userspace VT_ACTIVATE is how a
        // compositor claims the console (VT_OPENQRY then VT_ACTIVATE), and
        // recording the binding is what makes Ctrl+Alt+F<n> reclaim the console
        // from it. switch_vt left GRAPHICAL_VT at 0 forever, so the reclaim
        // branch in keyboard.rs could never be taken.
        //
        // The kernel's own Ctrl+Alt+F<n> path calls vt::switch_vt directly and
        // is deliberately unaffected -- the user switching consoles must not
        // record themselves as the graphical client.
        if !crate::graphics::vt::bind_graphical(n) {
            // Linux answers EINVAL for a VT that does not exist; the old code
            // accepted any number, which is how a bogus VT could become
            // "current" and leave the console rendering nothing.
            return super::EINVAL;
        }
        crate::dprintln!("[VT] activate VT {} (prev {})", n, prev);
        // Repaint: the newly current VT's cells have never been on this
        // framebuffer. Previously this only *cleared* the screen when leaving
        // VT 1, so switching lost the contents of both consoles.
        crate::graphics::terminal::WRITER.lock().repaint_all();
        return 0;
    }
    // VT_WAITACTIVE = 0x5607, VT_RELDISP = 0x5605, VT_DISALLOCATE = 0x5608
    if cmd == 0x5607 || cmd == 0x5605 || cmd == 0x5608 {
        return 0;
    }
    // KDSETMODE = 0x4B3A, KDGETMODE = 0x4B3B
    if cmd == 0x4B3A {
        let old = CONSOLE_KD_MODE.swap(argp as u32, core::sync::atomic::Ordering::SeqCst);
        if argp == 0 && old != 0 {
            // Returning to text mode: clear/restore text console. This is also
            // the client handing the console back, so drop the graphical binding
            // it recorded at VT_ACTIVATE -- otherwise a later Ctrl+Alt+F<n>
            // would try to reclaim a console that was already given up.
            let active = ACTIVE_VT.load(core::sync::atomic::Ordering::Relaxed);
            crate::graphics::vt::release_graphical(active);
            crate::graphics::terminal::WRITER.lock().clear();
        }
        return 0;
    }
    if cmd == 0x4B3B {
        if !validate_user_write_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        let mode = CONSOLE_KD_MODE.load(core::sync::atomic::Ordering::SeqCst) as i32;
        unsafe { *(argp as *mut i32) = mode; }
        return 0;
    }
    // KDGKBMODE = 0x4B44, KDSKBMODE = 0x4B45
    if cmd == 0x4B44 {
        if !validate_user_write_range(argp, core::mem::size_of::<i32>()) {
            return EFAULT;
        }
        let mode = CONSOLE_KB_MODE.load(core::sync::atomic::Ordering::SeqCst) as i32;
        unsafe { *(argp as *mut i32) = mode; }
        return 0;
    }
    if cmd == 0x4B45 {
        CONSOLE_KB_MODE.store(argp as u32, core::sync::atomic::Ordering::SeqCst);
        return 0;
    }

    if arc_opt.is_some() || fd <= 2 {
        super::ENOTTY
    } else {
        super::EBADF
    }
}

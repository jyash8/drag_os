// ponytail: NETLINK_KOBJECT_UEVENT listener plumbing (kernel speaks raw
// kobject strings on protocol 15, no netlink header). Best-effort: any
// failure logs and leaves the compositor running without hotplug rescan.
pub fn uevent_socket() -> Option<std::os::unix::io::OwnedFd> {
    use std::os::unix::io::{FromRawFd, OwnedFd};
    let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_NONBLOCK, 15) };
    if fd < 0 {
        return None;
    }
    // sockaddr_nl { family=AF_NETLINK, pid=0 (kernel autopsy), groups=1 }.
    // The kernel accepts any AF_NETLINK bind (no multicast, one global queue).
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    addr.nl_groups = 1;
    let ret = unsafe {
        libc::bind(
            fd,
            &addr as *const _ as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as u32,
        )
    };
    if ret != 0 {
        unsafe { libc::close(fd) };
        return None;
    }
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// True when a raw kobject uevent payload is a DRM display change
/// (connector status / mode change), as opposed to an input device event.
/// Payload format: `ACTION@DEVPATH\0ACTION=..\0DEVPATH=..\0SUBSYSTEM=..\0...`.
pub fn is_drm_uevent(payload: &[u8]) -> bool {
    payload
        .split(|&b| b == 0)
        .any(|seg| seg == b"SUBSYSTEM=drm")
}

// Drain every pending datagram without blocking (caller parks in calloop
// only after this returns 0/EAGAIN — never assume a later wakeup covers
// datagrams that arrived before park). Returns `(count drained,
// saw_drm_display_change)`.
pub fn drain_uevents(fd: &impl std::os::unix::io::AsFd) -> (usize, bool) {
    use std::os::unix::io::{AsFd, AsRawFd};
    let mut buf = [0u8; 8192];
    let mut n = 0;
    let mut drm_changed = false;
    loop {
        let r = unsafe {
            libc::recv(
                fd.as_fd().as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if r <= 0 {
            break;
        }
        n += 1;
        let payload = &buf[..r as usize];
        if is_drm_uevent(payload) {
            drm_changed = true;
        }
        let seg0 = payload
            .split(|&b| b == 0)
            .next()
            .map(String::from_utf8_lossy)
            .unwrap_or_default();
        eprintln!("[input] uevent: {seg0}");
    }
    (n, drm_changed)
}

#[cfg(test)]
mod tests {
    use super::is_drm_uevent;

    #[test]
    fn test_is_drm_uevent() {
        let drm = b"change@/devices/pci0000:00/0000:00:02.0/drm/card0/card0-eDP-1\0ACTION=change\0DEVPATH=/devices/pci0000:00/0000:00:02.0/drm/card0/card0-eDP-1\0SUBSYSTEM=drm\0STATUS=connected\0";
        assert!(is_drm_uevent(drm));
        let input = b"add@/devices/pci0000:00/0000:00:14.0/usb1/1-3/1-3:1.0/input/input5/event3\0ACTION=add\0SUBSYSTEM=input\0";
        assert!(!is_drm_uevent(input));
        assert!(!is_drm_uevent(b""));
        // Segment must match exactly, not merely contain the substring.
        assert!(!is_drm_uevent(b"SUBSYSTEM=drmfoo\0"));
    }
}

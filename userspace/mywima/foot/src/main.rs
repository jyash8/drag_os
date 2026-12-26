// ponytail: terminal emulator using alacritty_terminal for proper VT support.
// Wayland SHM rendering, PTY for shell.
use std::io::Write;
use std::os::unix::io::{AsFd, AsRawFd, FromRawFd, OwnedFd};

use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor};
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::test::TermSize;

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    globals::{registry_queue_init, GlobalList, GlobalListContents},
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat,
        wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

const WIDTH: i32 = 800;
const HEIGHT: i32 = 600;
const HEADER_H: i32 = 28;

// ---- baked atlas ----
const ATLAS: &[u8] = include_bytes!("../../mywima/src/assets/termfont.bin");

struct Atlas {
    lo: u16,
    cell_w: usize,
    cell_h: usize,
    off: usize,
}

impl Atlas {
    fn parse() -> Self {
        let rd = |o: usize| u16::from_le_bytes([ATLAS[o], ATLAS[o + 1]]) as usize;
        assert!(&ATLAS[0..4] == b"TFNT", "bad termfont magic");
        Self { lo: rd(4) as u16, cell_w: rd(8), cell_h: rd(10), off: 12 }
    }
    fn glyph(&self, ch: u8) -> &[u8] {
        let idx = (ch as usize).saturating_sub(self.lo as usize);
        let stride = 4 + self.cell_w * self.cell_h;
        let o = self.off + idx * stride;
        &ATLAS[o + 4..o + 4 + self.cell_w * self.cell_h]
    }
}

// ---- serial diagnostics ----
const FOOT_DEBUG: bool = true;

fn serial_write(s: &str) {
    if !FOOT_DEBUG { return; }
    let Ok(mut fd) = std::fs::OpenOptions::new().write(true).open("/dev/ttyS0") else {
        return;
    };
    let _ = std::io::Write::write_all(&mut fd, s.as_bytes());
    let _ = std::io::Write::flush(&mut fd);
}

macro_rules! serial_print {
    ($($tt:tt)*) => { serial_write(&format!($($tt)*)) };
}

// ---- PTY spawn ----
fn spawn_shell() -> Option<OwnedFd> {
    serial_print!("[foot] spawn_shell: start\n");
    let ptmx = unsafe {
        libc::open(
            c"/dev/ptmx".as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if ptmx < 0 {
        serial_print!("[foot] spawn_shell: open /dev/ptmx failed\n");
        return None;
    }
    serial_print!("[foot] spawn_shell: ptmx opened fd={}\n", ptmx);

    let mut unlock: libc::c_int = 0;
    if unsafe { libc::ioctl(ptmx, 0x40045431, &mut unlock) } != 0 {
        serial_print!("[foot] spawn_shell: TIOCSPTLCK failed\n");
        unsafe { libc::close(ptmx) };
        return None;
    }

    let mut ptn: libc::c_uint = 0;
    if unsafe { libc::ioctl(ptmx, 0x80045430, &mut ptn) } != 0 {
        serial_print!("[foot] spawn_shell: TIOCGPTN failed\n");
        unsafe { libc::close(ptmx) };
        return None;
    }
    serial_print!("[foot] spawn_shell: TIOCGPTN ok ptn={}\n", ptn);

    let slave_path = format!("/dev/pts/{ptn}\0");
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        serial_print!("[foot] spawn_shell: fork failed\n");
        unsafe { libc::close(ptmx) };
        return None;
    }
    if pid == 0 {
        unsafe {
            libc::setsid();
            let slave = libc::open(slave_path.as_ptr() as *const _, libc::O_RDWR);
            if slave < 0 {
                serial_print!("[foot] child: open /dev/pts/{ptn} failed\n");
                libc::_exit(127);
            }
            serial_print!("[foot] child: slave opened fd={}\n", slave);
            // Set the slave as the controlling terminal (TIOCSCTTY).
            libc::ioctl(slave, 0x540E, 0);
            // Configure termios for a proper Linux-like terminal.
            // Kernel flag constants (from bits/termios.h) are in OCTAL:
            //   c_iflag: IXON(0002000₈=0x400)|IXOFF(0010000₈=0x1000)|ICRNL(0000200₈=0x80)
            //   c_oflag: OPOST(0000001₈=0x01)
            //   c_cflag: CS8(0000060₈=0x30)|CREAD(0000200₈=0x80)|HUPCL(0001000₈=0x200)
            //   c_lflag: ECHO(0000010₈=0x08)|ECHOE(0000020₈=0x10)|ECHOK(0000040₈=0x20)|
            //            ICANON(0000100₈=0x40)|ISIG(0000001₈=0x01)|IEXTEN(0100000₈=0x8000)
            let mut t: [u8; 40] = [0; 40];
            t[0..4].copy_from_slice(&0x1480u32.to_ne_bytes()); // c_iflag
            t[4..8].copy_from_slice(&0x0001u32.to_ne_bytes()); // c_oflag
            t[8..12].copy_from_slice(&0x02B0u32.to_ne_bytes()); // c_cflag
            t[12..16].copy_from_slice(&0x8099u32.to_ne_bytes()); // c_lflag
            t[16 + 5] = 0; // VTIME (index 5)
            t[16 + 6] = 1; // VMIN (index 6)
            libc::ioctl(slave, 0x542E, t.as_ptr()); // TCSETS

            // Set initial window size (TIOCSWINSZ): 24 rows x 80 columns
            let mut ws: [u8; 8] = [0; 8];
            ws[0..2].copy_from_slice(&24u16.to_ne_bytes()); // ws_row
            ws[2..4].copy_from_slice(&80u16.to_ne_bytes()); // ws_col
            libc::ioctl(slave, 0x5443, ws.as_ptr()); // TIOCSWINSZ

            libc::dup2(slave, 0);
            libc::dup2(slave, 1);
            libc::dup2(slave, 2);
            if slave > 2 { libc::close(slave); }
            libc::close(ptmx);
            serial_print!("[foot] child: exec /bin/sh -i\n");
            let sh = c"/bin/sh".as_ptr();
            let arg0 = c"sh".as_ptr();
            let arg1 = c"-i".as_ptr();
            libc::execl(sh, arg0, arg1, std::ptr::null::<libc::c_char>());
            serial_print!("[foot] child: exec FAILED\n");
            libc::_exit(127);
        }
    }
    let flags = unsafe { libc::fcntl(ptmx, libc::F_GETFL) };
    unsafe { libc::fcntl(ptmx, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    serial_print!("[foot] spawn_shell: parent done, master={}\n", ptmx);
    Some(unsafe { OwnedFd::from_raw_fd(ptmx) })
}

// ---- SHM file creation ----
fn create_shm_file(size: usize) -> Option<OwnedFd> {
    let mut path = b"/tmp/foot-shm-XXXXXX\0".to_vec();
    // Prefer memfd_create first, to avoid dependence on writable /tmp.
    unsafe {
        let sc_memfd: libc::c_long = 319;
        let name = b"foot-shm\0";
        let fd = libc::syscall(sc_memfd, name.as_ptr(), 1i32);
        if fd >= 0 {
            let fd = fd as i32;
            if libc::ftruncate(fd, size as libc::off_t) == 0 {
                return Some(OwnedFd::from_raw_fd(fd));
            }
            libc::close(fd);
        }
    }
    let fd = unsafe { libc::mkstemp(path.as_mut_ptr() as *mut _) };
    if fd < 0 { return None; }
    unsafe { libc::unlink(path.as_ptr() as *const _); }
    if unsafe { libc::ftruncate(fd, size as libc::off_t) } != 0 {
        unsafe { libc::close(fd) };
        return None;
    }
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

// ---- color resolution ----
fn color_to_u32(color: Color, colors: &Colors) -> u32 {
    match color {
        Color::Spec(rgb) => 0xFF000000 | ((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | (rgb.b as u32),
        Color::Indexed(i) => {
            // Standard 256-color palette
            if i < 16 {
                let palette: [u32; 16] = [
                    0xFF000000, 0xFF800000, 0xFF008000, 0xFF808000,
                    0xFF000080, 0xFF800080, 0xFF008080, 0xFFC0C0C0,
                    0xFF808080, 0xFFFF0000, 0xFF00FF00, 0xFFFFFF00,
                    0xFF0000FF, 0xFFFF00FF, 0xFF00FFFF, 0xFFFFFFFF,
                ];
                palette[i as usize]
            } else if i < 232 {
                let i = i - 16;
                let r = (i / 36) * 51;
                let g = ((i / 6) % 6) * 51;
                let b = (i % 6) * 51;
                0xFF000000 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
            } else {
                let v = 8 + (i - 232) * 10;
                0xFF000000 | ((v as u32) << 16) | ((v as u32) << 8) | (v as u32)
            }
        }
        Color::Named(named) => {
            if let Some(rgb) = colors[named] {
                0xFF000000 | ((rgb.r as u32) << 16) | ((rgb.g as u32) << 8) | (rgb.b as u32)
            } else {
                // Default named colors
                match named {
                    NamedColor::Black => 0xFF000000,
                    NamedColor::Red => 0xFF800000,
                    NamedColor::Green => 0xFF008000,
                    NamedColor::Yellow => 0xFF808000,
                    NamedColor::Blue => 0xFF000080,
                    NamedColor::Magenta => 0xFF800080,
                    NamedColor::Cyan => 0xFF008080,
                    NamedColor::White => 0xFFC0C0C0,
                    NamedColor::BrightBlack => 0xFF808080,
                    NamedColor::BrightRed => 0xFFFF0000,
                    NamedColor::BrightGreen => 0xFF00FF00,
                    NamedColor::BrightYellow => 0xFFFFFF00,
                    NamedColor::BrightBlue => 0xFF0000FF,
                    NamedColor::BrightMagenta => 0xFFFF00FF,
                    NamedColor::BrightCyan => 0xFF00FFFF,
                    NamedColor::BrightWhite => 0xFFFFFFFF,
                    NamedColor::Foreground => 0xFFCDD6F4,
                    NamedColor::Background => 0xFF1E1E2E,
                    NamedColor::Cursor => 0xFFFFFFFF,
                    _ => 0xFFCCCCCC,
                }
            }
        }
    }
}

// ---- State ----
struct State {
    configured: bool,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    is_maximized: bool,
    pointer_in: bool,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    ptr_x: f64,
    ptr_y: f64,
    shift: bool,
    ctrl: bool,
    term: alacritty_terminal::Term<VoidListener>,
    processor: alacritty_terminal::vte::ansi::Processor,
    master: Option<OwnedFd>,
    atlas: Atlas,
    win_w: i32,
    win_h: i32,
    cols: usize,
    rows: usize,
    // Persistent SHM pool reused across frames to avoid allocating a new
    // memfd + pool + DSO-cache entry on every frame draw.
    shm_pool: Option<wl_shm_pool::WlShmPool>,
    shm_fd: Option<OwnedFd>,
    /// The mapping of the pool. It is kept for the whole session: the pool
    /// only ever grows, so the mapping never has to be re-created.
    shm_ptr: Option<*mut libc::c_void>,
    current_buffer: Option<wl_buffer::WlBuffer>,
    /// The buffers that have been replaced but whose release the compositor
    /// has not sent yet. Each one is destroyed when its own release event
    /// arrives; keeping only one of them would leak the others (and with it
    /// the pages the compositor has mapped for them).
    pending_destroy: Vec<wl_buffer::WlBuffer>,
    /// Set once a frame callback has been requested and cleared when the
    /// compositor answers it. The compositor sends `wl_callback.done` once it
    /// has finished rendering the frame, which is the only reliable "you may
    /// redraw now" signal.
    ///
    /// The `wl_buffer.release` event cannot be used for this: the compositor
    /// only releases a buffer when the client commits a *replacement* for it,
    /// so waiting for the release of the current buffer before drawing the
    /// next one deadlocks after the very first frame (the terminal freezes
    /// with its initial prompt and never updates again).
    frame_pending: bool,
    /// When the pending frame callback was requested. The compositor sends
    /// the callback when it has presented the frame, which only happens when
    /// it flips the page -- and it only flips when something changed. A
    /// terminal that waits for that callback would wait for a frame that may
    /// never come, so the wait is bounded.
    frame_requested_at: Option<std::time::Instant>,
    pool_size: usize,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State { fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: <wl_registry::WlRegistry as Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {} }
impl Dispatch<wl_compositor::WlCompositor, ()> for State { fn event(_: &mut Self, _: &wl_compositor::WlCompositor, _: <wl_compositor::WlCompositor as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {} }
impl Dispatch<wl_shm::WlShm, ()> for State { fn event(_: &mut Self, _: &wl_shm::WlShm, _: <wl_shm::WlShm as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {} }
impl Dispatch<wl_shm_pool::WlShmPool, ()> for State { fn event(_: &mut Self, _: &wl_shm_pool::WlShmPool, _: <wl_shm_pool::WlShmPool as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {} }
impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(state: &mut Self, buffer: &wl_buffer::WlBuffer, event: <wl_buffer::WlBuffer as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_buffer::Event::Release = event {
            // This buffer is free again. Destroy it if we were waiting for its
            // release -- and only that one: the compositor releases the
            // buffers one by one, and dropping the others here would leak
            // them (the compositor keeps their pages mapped).
            let mut done = Vec::new();
            state.pending_destroy.retain(|b| {
                if b == buffer {
                    done.push(b.clone());
                    false
                } else {
                    true
                }
            });
            for b in done {
                b.destroy();
            }
        }
    }
}
impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(state: &mut Self, _: &wl_callback::WlCallback, event: <wl_callback::WlCallback as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            // The compositor is done with the frame we submitted: it is now
            // safe to overwrite the shared SHM mapping.
            state.frame_pending = false;
            state.frame_requested_at = None;
        }
    }
}
impl Dispatch<wl_seat::WlSeat, ()> for State { fn event(_: &mut Self, _: &wl_seat::WlSeat, _: <wl_seat::WlSeat as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {} }
impl Dispatch<wl_surface::WlSurface, ()> for State { fn event(_: &mut Self, _: &wl_surface::WlSurface, _: <wl_surface::WlSurface as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {} }
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State { fn event(_: &mut Self, _: &xdg_wm_base::XdgWmBase, _: <xdg_wm_base::XdgWmBase as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {} }

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(state: &mut Self, proxy: &xdg_surface::XdgSurface, event: <xdg_surface::XdgSurface as Proxy>::Event, _: &(), conn: &Connection, qh: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            serial_print!("[foot] xdg_surface::Event::Configure serial={}\n", serial);
            proxy.ack_configure(serial);
            if !state.configured {
                state.configured = true;
                // Resize term to current window size
                let cols = (state.win_w as usize / state.atlas.cell_w).max(1);
                let rows = ((state.win_h as usize).saturating_sub(state.atlas.cell_h) / state.atlas.cell_h).max(1);
                state.term.resize(alacritty_terminal::term::test::TermSize::new(cols, rows));
                state.draw(qh);
                let _ = conn.flush();


            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(state: &mut Self, _: &xdg_toplevel::XdgToplevel, event: <xdg_toplevel::XdgToplevel as Proxy>::Event, _: &(), conn: &Connection, qh: &QueueHandle<Self>) {
        serial_print!("[foot] xdg_toplevel event: {:?}\n", event);
        match event {
            xdg_toplevel::Event::Close => std::process::exit(0),
            xdg_toplevel::Event::Configure { width, height, states: _ } => {
                if width > 0 && height > 0 && (width != state.win_w || height != state.win_h) {
                    state.win_w = width;
                    state.win_h = height;
                    let cols = (width as usize / 13).max(1);
                    let rows = ((height as usize).saturating_sub(28) / 28).max(1);
                    state.term.resize(alacritty_terminal::term::test::TermSize::new(cols, rows));
                    state.draw(qh);

                    let _ = conn.flush();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(state: &mut Self, _: &wl_keyboard::WlKeyboard, event: <wl_keyboard::WlKeyboard as Proxy>::Event, _: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Key { key, state: ks, .. } => {
                let pressed = ks.into_result().map(|s| s == wayland_client::protocol::wl_keyboard::KeyState::Pressed).unwrap_or(false);
                serial_print!("[foot] key code={} pressed={}\n", key, pressed);
                if pressed {
                    // Track shift and ctrl state (evdev: 29=L-Ctrl, 97=R-Ctrl, 42=L-Shift, 54=R-Shift)
                    if key == 42 || key == 54 { state.shift = true; }
                    if key == 29 || key == 97 { state.ctrl = true; }

                    if state.ctrl {
                        // Handle Ctrl+letter control codes (Ctrl+A = 1, Ctrl+C = 3, Ctrl+D = 4, etc.)
                        let ctrl_code = match key {
                            30 => Some(1u8),   // Ctrl+A
                            48 => Some(2u8),   // Ctrl+B
                            46 => Some(3u8),   // Ctrl+C (SIGINT)
                            32 => Some(4u8),   // Ctrl+D (EOF)
                            18 => Some(5u8),   // Ctrl+E
                            33 => Some(6u8),   // Ctrl+F
                            34 => Some(7u8),   // Ctrl+G
                            35 => Some(8u8),   // Ctrl+H (Backspace)
                            23 => Some(9u8),   // Ctrl+I (Tab)
                            36 => Some(10u8),  // Ctrl+J (LF)
                            37 => Some(11u8),  // Ctrl+K
                            38 => Some(12u8),  // Ctrl+L (Form feed)
                            50 => Some(13u8),  // Ctrl+M (CR)
                            49 => Some(14u8),  // Ctrl+N
                            24 => Some(15u8),  // Ctrl+O
                            25 => Some(16u8),  // Ctrl+P
                            16 => Some(17u8),  // Ctrl+Q
                            19 => Some(18u8),  // Ctrl+R
                            31 => Some(19u8),  // Ctrl+S
                            20 => Some(20u8),  // Ctrl+T
                            22 => Some(21u8),  // Ctrl+U
                            47 => Some(22u8),  // Ctrl+V
                            17 => Some(23u8),  // Ctrl+W
                            45 => Some(24u8),  // Ctrl+X
                            21 => Some(25u8),  // Ctrl+Y
                            44 => Some(26u8),  // Ctrl+Z (SIGTSTP)
                            26 => Some(27u8),  // Ctrl+[ (ESC)
                            43 => Some(28u8),  // Ctrl+\ (SIGQUIT)
                            27 => Some(29u8),  // Ctrl+]
                            _ => None,
                        };
                        if let Some(code) = ctrl_code {
                            if let Some(ref m) = state.master {
                                let buf = [code];
                                unsafe { libc::write(m.as_raw_fd(), buf.as_ptr() as *const _, 1); }
                            }
                            return;
                        }
                    }

                    // Map evdev keycodes to characters (US QWERTY)
                    let ch = keycode_to_char(key, state.shift);
                    if let Some(ch) = ch {
                        if let Some(ref m) = state.master {
                            let mut buf = [0u8; 4];
                            let n = ch.encode_utf8(&mut buf).len();
                            unsafe { libc::write(m.as_raw_fd(), buf.as_ptr() as *const _, n); }
                        }
                    } else {
                        // Handle special keys
                        match key {
                            28 => { // Enter
                                if let Some(ref m) = state.master {
                                    unsafe { libc::write(m.as_raw_fd(), b"\r".as_ptr() as *const _, 1); }
                                }
                            }
                            14 => { // Backspace
                                if let Some(ref m) = state.master {
                                    unsafe { libc::write(m.as_raw_fd(), b"\x7f".as_ptr() as *const _, 1); }
                                }
                            }
                            15 => { // Tab
                                if let Some(ref m) = state.master {
                                    unsafe { libc::write(m.as_raw_fd(), b"\t".as_ptr() as *const _, 1); }
                                }
                            }
                            57 => { // Space
                                if let Some(ref m) = state.master {
                                    unsafe { libc::write(m.as_raw_fd(), b" ".as_ptr() as *const _, 1); }
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    // Key released
                    if key == 42 || key == 54 { state.shift = false; }
                    if key == 29 || key == 97 { state.ctrl = false; }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(state: &mut Self, _: &wl_pointer::WlPointer, event: <wl_pointer::WlPointer as Proxy>::Event, _: &(), _conn: &Connection, _qh: &QueueHandle<Self>) {
        match event {
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                state.ptr_x = surface_x;
                state.ptr_y = surface_y;
            }
            wl_pointer::Event::Button { button, state: btn_state, .. } => {
                use wayland_client::protocol::wl_pointer::ButtonState;
                if btn_state.into_result().map(|s| s == wayland_client::protocol::wl_pointer::ButtonState::Pressed).unwrap_or(false) {
                    let x = state.ptr_x as i32;
                    let y = state.ptr_y as i32;
                    let w = if state.win_w > 0 { state.win_w } else { 800 };
                    // Window buttons are in the title bar (top HEADER_H pixels)
                    if y >= 0 && y < 28 {
                        // Close button: rightmost 26px
                        if x >= w - 32 && x < w - 6 {
                                    std::process::exit(0);
                        }
                        // Maximize button: next 26px
                        if x >= w - 64 && x < w - 38 {
                            // Toggle maximized
                        }
                        // Minimize button: next 26px
                        if x >= w - 96 && x < w - 70 {
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

impl State {
    fn draw(&mut self, qh: &QueueHandle<Self>) -> bool {
        // Wait for the compositor to acknowledge the previous frame before
        // overwriting the shared SHM mapping. The acknowledgement is the
        // frame callback, not the buffer release: the compositor only
        // releases a buffer when the client commits a replacement for it, so
        // gating on the release of the *current* buffer deadlocks after the
        // first frame.
        //
        // The wait is bounded: the compositor only presents a frame when
        // something changed, so a callback can be a long time coming. A
        // terminal that redraws a few milliseconds early can tear, which is
        // invisible on text; a terminal that does not redraw at all is
        // broken.
        const FRAME_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(8);
        if self.frame_pending {
            let waited = self.frame_requested_at.map(|at| at.elapsed()).unwrap_or_default();
            if waited < FRAME_ACK_TIMEOUT {
                return false;
            }
            self.frame_pending = false;
        }

        let (shm, surface) = match (self.shm.clone(), self.surface.clone()) {
            (Some(a), Some(b)) => (a, b),
            _ => { serial_print!("[foot] draw() missing state objects!\n"); return false; }
        };
        let w = if self.win_w > 0 { self.win_w } else { WIDTH };
        let h = if self.win_h > 0 { self.win_h } else { HEIGHT };
        let stride = w * 4;
        let size = (stride * h) as usize;
        serial_print!("[foot] draw: w={} h={} win_w={} win_h={} pool_size={}\n", w, h, self.win_w, self.win_h, self.pool_size);

        // One persistent SHM pool for the whole session, big enough for the
        // largest frame drawn so far.
        //
        // The pool is *not* recreated when the window changes size: a new
        // pool means a new file, which means a new inode, which means the
        // compositor has to map a brand new set of pages for every frame.
        // That is expensive on a virtual machine (the copy out of guest
        // memory dominates) and it churns the kernel's file-backed page
        // cache hard enough to trip a kernel bug. A pool that only ever
        // grows keeps the same mapping for the whole session.
        if self.shm_pool.is_none() || self.pool_size < size {
            let capacity = self.pool_size.max(size);
            // Drop the old mapping; the pool's own file keeps the pages
            // alive for the compositor.
            if let Some(ptr) = self.shm_ptr.take() {
                unsafe { libc::munmap(ptr, self.pool_size); }
            }
            // The old pool and its buffers go away with it.
            self.current_buffer.take();
            self.shm_pool.take();
            self.shm_fd.take();
            self.pending_destroy.clear();

            let fd = match create_shm_file(capacity) {
                Some(f) => f,
                None => { serial_print!("[foot] draw: no shm backing\n"); return false; }
            };
            let pool = shm.create_pool(fd.as_fd(), capacity as i32, qh, ());

            self.shm_fd = Some(fd);
            self.shm_pool = Some(pool);
            self.pool_size = capacity;
        }

        let pool = self.shm_pool.as_ref().unwrap();
        serial_print!("[foot] draw: pool ready, mmap start\n");

        // mmap the (persistent) pool memory. Same fd every frame → same pages,
        // cheap page-fault hit path after the first frame.
        let ptr = match self.shm_ptr {
            Some(p) => p,
            None => {
                let p = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        self.pool_size,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        self.shm_fd.as_ref().unwrap().as_raw_fd(),
                        0,
                    )
                };
                if p == libc::MAP_FAILED {
                    serial_print!("[foot] draw: mmap failed\n");
                    return false;
                }
                self.shm_ptr = Some(p);
                serial_print!("[foot] draw: mmap ok ptr={:p}\n", p);
                p
            }
        };
        let pixels = unsafe { std::slice::from_raw_parts_mut(ptr as *mut u32, (w * h) as usize) };
        serial_print!("[foot] draw: pixels ready len={}\n", pixels.len());

        // background
        for p in pixels.iter_mut() { *p = 0xFF1E1E2E; } // dark blue background

        // render terminal cells using baked atlas
        let content = self.term.renderable_content();
        serial_print!("[foot] draw: content ready num_cols={} num_rows=0\n", content.display_iter.size_hint().0);
        serial_print!("[foot] draw: cell loop begin\n");
        let cell_w = 13usize;
        let cell_h = 28usize;
        for indexed in content.display_iter {
            let point = indexed.point;
            let cell = indexed.cell;
            let col = point.column.0;
            let row = point.line.0 as usize;
            let x = col * cell_w;
            let y = row * cell_h;
            if x + cell_w > w as usize || y + cell_h > h as usize { continue; }
            let fg = color_to_u32(cell.fg, content.colors);
            let bg = color_to_u32(cell.bg, content.colors);
            // fill cell background
            for yy in 0..cell_h {
                for xx in 0..cell_w {
                    let idx = (y + yy) * w as usize + (x + xx);
                    if idx < pixels.len() {
                        pixels[idx] = bg;
                    }
                }
            }
            // render glyph from atlas with safe unicode mapping
            let ch = match cell.c {
                c if (c as u32) >= 32 && (c as u32) <= 126 => c as u8,
                '─' | '━' => b'-',
                '│' | '┃' => b'|',
                '┌' | '┏' | '╔' | '╭' => b'+',
                '┐' | '┓' | '╗' | '╮' => b'+',
                '└' | '┗' | '╚' | '╰' => b'+',
                '┘' | '┛' | '╝' | '╯' => b'+',
                '├' | '┣' | '╠' => b'+',
                '┤' | '┫' | '╣' => b'+',
                '┬' | '┳' | '╦' => b'+',
                '┴' | '┻' | '╩' => b'+',
                '┼' | '╋' | '╬' => b'+',
                '•' | '·' => b'*',
                '…' => b'.',
                '“' | '”' => b'"',
                '‘' | '’' => b'\'',
                '→' | '►' => b'>',
                '←' | '◄' => b'<',
                _ => b' ',
            };
            let glyph = self.atlas.glyph(ch);
            for yy in 0..cell_h {
                for xx in 0..cell_w {
                    let a = glyph[yy * self.atlas.cell_w + xx] as u32;
                    if a > 0 {
                        let idx = (y + yy) * w as usize + (x + xx);
                        if idx < pixels.len() {
                            let fr = ((fg >> 16) & 0xFF) * a / 255;
                            let fg_ = ((fg >> 8) & 0xFF) * a / 255;
                            let fb = (fg & 0xFF) * a / 255;
                            let br = ((bg >> 16) & 0xFF) * (255 - a) / 255;
                            let bg_ = ((bg >> 8) & 0xFF) * (255 - a) / 255;
                            let bb = (bg & 0xFF) * (255 - a) / 255;
                            pixels[idx] = 0xFF000000 | ((fr + br) << 16) | ((fg_ + bg_) << 8) | (fb + bb);
                        }
                    }
                }
            }
        }

        serial_print!("[foot] draw: cell loop done, cursor begin\n");
        // cursor
        let cursor = content.cursor;
        let cx = cursor.point.column.0 * cell_w;
        let cy = cursor.point.line.0 as usize * cell_h;
        for yy in 0..cell_h {
            for xx in 0..cell_w {
                let idx = (cy + yy) * w as usize + (cx + xx);
                if idx < pixels.len() {
                    pixels[idx] = 0xFFFFFFFF; // white cursor
                }
            }
        }

        serial_print!("[foot] draw: create buffer begin\n");
        let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Xrgb8888, qh, ());
        serial_print!("[foot] draw: create buffer done\n");
        serial_print!("[foot] draw: attach begin\n");
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, w, h);
        serial_print!("[foot] draw: attach done\n");
        // Ask the compositor to tell us when it is done with this frame. The
        // callback is sent after the frame has been rendered, which is the
        // point at which it is safe to touch the SHM mapping again.
        let _frame_cb = surface.frame(qh, ());
        self.frame_pending = true;
        self.frame_requested_at = Some(std::time::Instant::now());
        surface.commit();

        // Move old buffer to pending_destroy; it will be destroyed when its
        // own release event arrives.
        if let Some(old) = self.current_buffer.take() {
            self.pending_destroy.push(old);
        }
        self.current_buffer = Some(buffer);

        // NOTE: Do NOT munmap here! The compositor reads from SHM memory
        // asynchronously after surface.commit(). We keep the mapping alive
        // and reuse it for the next frame since we reuse the same SHM pool.
        true
    }
}

fn keycode_to_char(key: u32, shift: bool) -> Option<char> {
    // US QWERTY evdev keycodes -> characters
    let (lower, upper) = match key {
        2 => ('1', '!'), 3 => ('2', '@'), 4 => ('3', '#'), 5 => ('4', '$'),
        6 => ('5', '%'), 7 => ('6', '^'), 8 => ('7', '&'), 9 => ('8', '*'),
        10 => ('9', '('), 11 => ('0', ')'), 12 => ('-', '_'), 13 => ('=', '+'),
        16 => ('q', 'Q'), 17 => ('w', 'W'), 18 => ('e', 'E'), 19 => ('r', 'R'),
        20 => ('t', 'T'), 21 => ('y', 'Y'), 22 => ('u', 'U'), 23 => ('i', 'I'),
        24 => ('o', 'O'), 25 => ('p', 'P'), 26 => ('[', '{'), 27 => (']', '}'),
        30 => ('a', 'A'), 31 => ('s', 'S'), 32 => ('d', 'D'), 33 => ('f', 'F'),
        34 => ('g', 'G'), 35 => ('h', 'H'), 36 => ('j', 'J'), 37 => ('k', 'K'),
        38 => ('l', 'L'), 39 => (';', ':'), 40 => ('\'', '"'), 41 => ('`', '~'),
        43 => ('\\', '|'), 44 => ('z', 'Z'), 45 => ('x', 'X'), 46 => ('c', 'C'),
        47 => ('v', 'V'), 48 => ('b', 'B'), 49 => ('n', 'N'), 50 => ('m', 'M'),
        51 => (',', '<'), 52 => ('.', '>'), 53 => ('/', '?'),
        _ => return None,
    };
    Some(if shift { upper } else { lower })
}

fn main() {
        serial_print!("[foot] terminal starting...\n");
        let master = spawn_shell();
        match &master {
            Some(_) => serial_print!("[foot] shell spawned successfully\n"),
            None => serial_print!("[foot] shell spawn FAILED\n"),
        }

        let mut term = alacritty_terminal::Term::new(
            TermConfig::default(),
            &alacritty_terminal::term::test::TermSize::new(80, 24),
            VoidListener,
        );
        let mut processor = alacritty_terminal::vte::ansi::Processor::new();

        serial_print!("[foot] connecting to Wayland...\n");
        let mut conn = None;
        for _ in 0..120 {
            match Connection::connect_to_env() {
                Ok(c) => { conn = Some(c); break; }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(500)),
            }
        }
        let conn = match conn {
            Some(c) => c,
            None => { serial_print!("foot: no wayland display\n"); std::process::exit(1); }
        };
        serial_print!("[foot] connected to Wayland!\n");

        let (globals, mut queue): (GlobalList, _) = match registry_queue_init::<State>(&conn) {
            Ok(g) => g,
            Err(e) => { serial_print!("foot: registry init failed: {e}\n"); std::process::exit(1); }
        };
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor = match globals.bind(&qh, 4..=4, ()) {
            Ok(c) => c,
            Err(e) => { serial_print!("foot: missing wl_compositor: {e}\n"); std::process::exit(1); }
        };
        let shm: wl_shm::WlShm = match globals.bind(&qh, 1..=1, ()) {
            Ok(s) => s,
            Err(e) => { serial_print!("foot: missing wl_shm: {e}\n"); std::process::exit(1); }
        };
        let wm_base: xdg_wm_base::XdgWmBase = match globals.bind(&qh, 1..=1, ()) {
            Ok(w) => w,
            Err(e) => { serial_print!("foot: missing xdg_wm_base: {e}\n"); std::process::exit(1); }
        };
        let seat: wl_seat::WlSeat = match globals.bind(&qh, 7..=7, ()) {
            Ok(s) => s,
            Err(e) => { serial_print!("foot: no wl_seat: {e}\n"); std::process::exit(1); }
        };
        let keyboard = seat.get_keyboard(&qh, ());
        let pointer = seat.get_pointer(&qh, ());

        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        toplevel.set_title("foot".to_string());
        toplevel.set_app_id("foot".to_string());
        surface.commit();
        let _ = conn.flush();
        serial_print!("[foot] Initial commit sent!\n");

        let mut state = State {
            configured: false,
            compositor: Some(compositor),
            shm: Some(shm),
            surface: Some(surface),
            xdg_surface: Some(xdg_surface),
            toplevel: Some(toplevel),
            is_maximized: false,
            pointer_in: false,
            seat: Some(seat),
            keyboard: Some(keyboard),
            pointer: Some(pointer),
            ptr_x: 0.0,
            ptr_y: 0.0,
            shift: false,
            ctrl: false,
            term,
            processor,
            master,
            win_w: 0,
            win_h: 0,
            cols: 80,
            rows: 24,
            atlas: Atlas::parse(),
            shm_pool: None,
            shm_fd: None,
            shm_ptr: None,
            current_buffer: None,
            pending_destroy: Vec::new(),
            frame_pending: false,
            frame_requested_at: None,
            pool_size: 0,
        };

        let wl_fd = conn.backend().poll_fd().as_raw_fd();
        let mut break_outer = false;
        let pty_fd = state.master.as_ref().map(|f| f.as_raw_fd()).unwrap_or(-1);
        let mut buf = [0u8; 4096];
        let mut pty_dirty = false;

        loop {
            let _ = conn.flush();
            let read_guard = conn.prepare_read();
            let mut pfds = [
                libc::pollfd { fd: wl_fd, events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: pty_fd, events: libc::POLLIN, revents: 0 },
            ];
            let nfds = if pty_fd >= 0 { 2 } else { 1 };
            let timeout = if pty_dirty { 2 } else { 50 };
            unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout) };

            if let Some(guard) = read_guard {
                if pfds[0].revents & libc::POLLIN != 0 {
                    match guard.read() {
                        Ok(_) => {}
                        // `WouldBlock` is not an error: it means the socket
                        // had no data after all (the readability was a
                        // spurious wakeup). Treating it as fatal made the
                        // terminal quit on the first idle poll, destroy its
                        // toplevel and leave the screen blank — which looked
                        // exactly like "the terminal hid and stopped
                        // reacting to the keyboard".
                        Err(e)
                            if matches!(
                                &e,
                                wayland_client::backend::WaylandError::Io(io)
                                    if io.kind() == std::io::ErrorKind::WouldBlock
                            ) => {}
                        Err(e) => {
                            serial_print!("[foot] wayland read error: {e}\n");
                            break;
                        }
                    }
                }
            }

            if queue.dispatch_pending(&mut state).is_err() {
                serial_print!("[foot] dispatch error, exiting\n");
                break;
            }

            // Resize term if window size changed
            if state.win_w > 0 && state.win_h > 0 {
                let cols = (state.win_w as usize / 13).max(1);
                let rows = ((state.win_h as usize).saturating_sub(28) / 28).max(1);
                if cols != state.cols || rows != state.rows {
                    state.term.resize(alacritty_terminal::term::test::TermSize::new(cols, rows));
                    state.cols = cols;
                    state.rows = rows;
                    // The terminal was just re-laid out: its content has to be
                    // redrawn even if the shell produced no output.
                    pty_dirty = true;
                }
            }

            // Don't rely solely on poll() reporting the PTY as readable: on
            // DragOS the pty master sometimes delivers data without a POLLIN
            // revent until another keystroke lands, which is why `ls` did not
            // appear until Enter was pressed again. Just attempt a non-blocking
            // read every iteration; EAGAIN means there is nothing to do.
            if nfds > 1 {
                loop {
                    let r = unsafe { libc::read(pty_fd, buf.as_mut_ptr() as *mut _, buf.len()) };
                    if r < 0 {
                        // EAGAIN/ EWOULDBLOCK: no more data right now.
                        break;
                    }
                    if r == 0 { break_outer = true; break; }
                    state.processor.advance(&mut state.term, &buf[..r as usize]);
                    serial_print!("[foot] pty read {} bytes: {:?}\n", r, String::from_utf8_lossy(&buf[..r as usize]));
                    pty_dirty = true;
                    // Print first row of terminal
                    let content = state.term.renderable_content();
                    let mut row0 = String::new();
                    for cell in content.display_iter {
                        if cell.point.line.0 == 0 {
                            row0.push(cell.cell.c);
                        }
                    }
                    serial_print!("[foot] row0: {:?}\n", row0);
                }
            }
            if break_outer { break; }

            // Draw only when something changed. Redrawing on every iteration
            // would mean uploading a full frame buffer to the compositor
            // sixty times a second for a terminal that has not changed --
            // which is pure overhead on a virtual machine, where the copy
            // out of guest memory is the expensive part.
            if state.configured && pty_dirty {
                if state.draw(&qh) {
                    pty_dirty = false;
                    let _ = conn.flush();
                }
            }
        }
        serial_print!("[foot] shell exited, terminating foot\n");
        std::process::exit(0);
    }
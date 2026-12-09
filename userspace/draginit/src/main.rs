// draginit: minimal PID 1 for DragOS.
//
// Reads /etc/draginit/*.toml (one daemon each), spawns them in filename
// order, reaps exits, restarts per policy. Never exits: a dead PID 1 halts
// the guest, so a crashing daemon (e.g. mywima SIGSEGV) must not take us down.
//
// Test harness contract: with DRAGOS_TEST_MODE=1 in our environment (set by
// the kernel when built with the `test_mode` feature), print [SHELL_READY]
// and exec an interactive shell instead of starting daemons.

use std::collections::HashMap;
use std::ffi::CString;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

const CONFIG_DIR: &str = "/etc/draginit";

#[derive(Debug, serde::Deserialize)]
struct ConfigFile {
    daemon: Daemon,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct Daemon {
    name: String,
    path: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    /// Wait this long before first spawn.
    #[serde(default)]
    delay_ms: u64,
    /// never | always | on-failure
    #[serde(default = "default_never")]
    restart: String,
    #[serde(default = "default_restart_delay")]
    restart_delay_ms: u64,
    /// Backoff cap for restart delays (exponential from restart_delay_ms).
    /// Absent = fixed delay (cap == restart_delay_ms).
    #[serde(default)]
    backoff_cap_ms: Option<u64>,
    /// Run the daemon as this uid/gid (dropped in the child before exec).
    /// unset = stay root (PID 1 itself always stays root).
    #[serde(default)]
    uid: Option<u32>,
    #[serde(default)]
    gid: Option<u32>,
    /// OpenRC style: named services this daemon depends on (`need = ["seatd", "dbus"]`).
    #[serde(default)]
    need: Vec<String>,
    /// File, socket, or device path to wait for before considering this service ready.
    #[serde(default)]
    wait_path: Option<String>,
    /// Max milliseconds to wait for `wait_path` to exist before continuing.
    #[serde(default = "default_wait_timeout")]
    wait_timeout_ms: u64,
}

fn default_wait_timeout() -> u64 {
    5000
}

fn default_never() -> String {
    "never".to_string()
}

fn default_restart_delay() -> u64 {
    2000
}

fn effective_cap(d: &Daemon) -> u64 {
    d.backoff_cap_ms.unwrap_or(d.restart_delay_ms)
}

/// Exponential restart delay: restart_delay_ms * 2^attempt, capped.
/// attempt 0 == restart_delay_ms (subject to an explicit smaller cap).
fn backoff_delay(d: &Daemon, attempt: u32) -> u64 {
    let cap = effective_cap(d);
    let mut delay = d.restart_delay_ms;
    for _ in 0..attempt.min(31) {
        delay = delay.saturating_mul(2).min(cap);
        if delay >= cap {
            break;
        }
    }
    delay.min(cap)
}

fn log(msg: &str) {
    println!("[draginit] {}", msg);
    let _ = std::io::stdout().flush();
}

/// systemd/OpenRC-flavoured boot status lines, visible on the console
/// while services start (before any shell/desktop). Fixed-width tags
/// align like systemctl's output: `[  OK  ]`, `[FAILED]`, `[  *** ]`.
/// Tags are colored like systemd's (bold green/red/yellow) when stdout
/// is a tty and neither NO_COLOR nor TERM=dumb says otherwise; the
/// DragOS VT renders SGR colors (graphics/vt.rs).
fn boot_color_enabled() -> bool {
    static COLOR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *COLOR.get_or_init(|| {
        unsafe { libc::isatty(1) == 1 }
            && std::env::var_os("NO_COLOR").is_none()
            && std::env::var("TERM").map(|t| t != "dumb").unwrap_or(true)
    })
}

fn boot_ok(msg: &str) {
    if boot_color_enabled() {
        println!("\x1b[1;32m[  OK  ]\x1b[m {}", msg);
    } else {
        println!("[  OK  ] {}", msg);
    }
    let _ = std::io::stdout().flush();
}

fn boot_fail(msg: &str) {
    if boot_color_enabled() {
        println!("\x1b[1;31m[FAILED]\x1b[m {}", msg);
    } else {
        println!("[FAILED] {}", msg);
    }
    let _ = std::io::stdout().flush();
}

fn boot_wait(msg: &str) {
    if boot_color_enabled() {
        println!("\x1b[1;33m[  *** ]\x1b[m {}", msg);
    } else {
        println!("[  *** ] {}", msg);
    }
    let _ = std::io::stdout().flush();
}

fn load_configs() -> Vec<Daemon> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(CONFIG_DIR) {
        Ok(e) => e,
        Err(e) => {
            log(&format!("no {} ({}), starting nothing", CONFIG_DIR, e));
            return out;
        }
    };
    let mut files: Vec<_> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x == "toml").unwrap_or(false))
        .collect();
    files.sort();
    for path in files {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                log(&format!("skip {}: {}", path.display(), e));
                continue;
            }
        };
        match toml::from_str::<ConfigFile>(&text) {
            Ok(cfg) => {
                log(&format!(
                    "daemon {} -> {} {:?}",
                    cfg.daemon.name, cfg.daemon.path, cfg.daemon.args
                ));
                out.push(cfg.daemon);
            }
            Err(e) => log(&format!("bad {}: {}", path.display(), e)),
        }
    }
    out
}

/// Spawn via raw fork+execve. std::process::Command does a pipe handshake
/// around exec that never completes on DragOS (parent blocks forever even
/// though the child runs). Raw fork returns immediately; we reap with
/// waitpid below. Single-threaded here, so fork is safe.
fn spawn_daemon(d: &Daemon, initial: bool, verb: &str) -> Option<i32> {
    // Initial spawn honors delay_ms (ordering, e.g. seatd before mywima);
    // restarts use restart_delay_ms instead (handled by the caller).
    if initial && d.delay_ms > 0 {
        std::thread::sleep(Duration::from_millis(d.delay_ms));
    }
    let path = CString::new(d.path.clone()).ok()?;
    let mut arg_ptrs: Vec<CString> = Vec::with_capacity(d.args.len() + 1);
    arg_ptrs.push(CString::new(d.path.clone()).unwrap_or(path.clone()));
    for a in &d.args {
        arg_ptrs.push(CString::new(a.clone()).ok()?);
    }
    // Child-only env overrides, applied after fork so PID 1's env stays clean.
    let env_pairs: Vec<(CString, CString)> = d
        .env
        .iter()
        .filter_map(|(k, v)| Some((CString::new(k.clone()).ok()?, CString::new(v.clone()).ok()?)))
        .collect();

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        boot_fail(&format!("fork for {} failed", d.name));
        return None;
    }
    if pid == 0 {
        // Child: drop to the configured uid/gid before exec, so a session
        // daemon runs unprivileged instead of as root. PID 1 itself stays
        // root; only the spawned child changes identity. setgid must come
        // before setuid (dropping uid first can drop the privilege needed to
        // change gid).
        if let Some(gid) = d.gid {
            unsafe { libc::setgid(gid) };
        }
        if let Some(uid) = d.uid {
            unsafe { libc::setuid(uid) };
        }
        // Child-only env overrides, applied after fork so PID 1's env stays clean.
        for (k, v) in &env_pairs {
            unsafe { libc::setenv(k.as_ptr(), v.as_ptr(), 1) };
        }
        let mut argv: Vec<*const libc::c_char> = arg_ptrs.iter().map(|s| s.as_ptr()).collect();
        argv.push(std::ptr::null());
        unsafe {
            libc::execv(path.as_ptr(), argv.as_ptr());
            libc::_exit(127);
        }
    }
    let running_as = d.uid.map_or_else(|| "root".to_string(), |u| u.to_string());
    // Empty verb suppresses the OK line (caller reports readiness itself,
    // e.g. after a wait_path wait).
    if !verb.is_empty() {
        boot_ok(&format!(
            "{} {} (pid {}, uid {})",
            verb, d.name, pid, running_as
        ));
    }
    Some(pid)
}

/// Non-blocking reap of any child. Returns (pid, description, failed)
/// on a reaped child; `failed` = non-zero exit or death by signal.
fn reap_child() -> Option<(i32, String, bool)> {
    let mut status: libc::c_int = 0;
    let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
    if pid <= 0 {
        return None;
    }
    let (code, failed) = if libc::WIFEXITED(status) {
        (format!("exit {}", libc::WEXITSTATUS(status)), libc::WEXITSTATUS(status) != 0)
    } else if libc::WIFSIGNALED(status) {
        (format!("signal {}", libc::WTERMSIG(status)), true)
    } else {
        ("stopped".to_string(), false)
    };
    Some((pid, code, failed))
}

/// Base environment every session needs (mirrors the old init.sh exports).
fn bootstrap_env() {
    // ponytail: fixed DragOS values, no config for what never changes.
    unsafe {
        std::env::set_var("PATH", "/bin:/usr/bin:/usr/local/bin:/usr/sbin:/sbin");
        std::env::set_var("HOME", "/root");
        std::env::set_var("XDG_RUNTIME_DIR", "/run/user/1000");
        std::env::set_var("XDG_CONFIG_HOME", "/root/.config");
        std::env::set_var("XCURSOR_THEME", "Adwaita");
        std::env::set_var("XCURSOR_SIZE", "24");
        std::env::set_var("XCURSOR_PATH", "/usr/share/icons");
        // A color-capable default terminal type (the VT renders SGR);
        // boot status lines key their colors off TERM != "dumb".
        if std::env::var_os("TERM").is_none() {
            std::env::set_var("TERM", "xterm");
        }
        // ponytail: Mesa shader cache (saves ~2s on second boot).
        std::env::set_var("MESA_SHADER_CACHE_DIR", "/tmp");
        std::env::set_var("MESA_SHADER_CACHE_MAX_SIZE", "32M");
        // Mesa needs a writable shader cache directory (like /tmp).
        let _ = std::fs::create_dir_all("/tmp/mesa_shader_cache");
        unsafe {
            let path = std::ffi::CString::new("/tmp/mesa_shader_cache").unwrap();
            libc::chmod(path.as_ptr(), 0o1777);
        }
    }
    let _ = std::fs::create_dir_all("/tmp");
    // /tmp must be world-writable (sticky) so uid-1000 daemons can allocate
    // SHM files (foot, mesa shader cache, ...). create_dir_all leaves it as
    // 0755 root-owned by default, which blocks them.
    unsafe {
        let path = std::ffi::CString::new("/tmp").unwrap();
        libc::chmod(path.as_ptr(), 0o1777);
    }
    // Mount the ESP so virgl auto-detect works (best effort, like init.sh).
    // The ESP may be a whole-device FAT (no partition table, e.g. -drive
    // fat:rw:esp → /dev/vda) or a partitioned disk (/dev/vda1). Try both.
    let _ = std::fs::create_dir_all("/efi");
    for dev in ["/dev/vda", "/dev/vda1", "/dev/sda", "/dev/sda1"] {
        let dev_c = std::ffi::CString::new(dev).unwrap();
        let dir_c = std::ffi::CString::new("/efi").unwrap();
        let fst_c = std::ffi::CString::new("vfat").unwrap();
        let r = unsafe { libc::mount(dev_c.as_ptr(), dir_c.as_ptr(), fst_c.as_ptr(), 0, std::ptr::null()) };
        if r == 0 {
            break;
        }
    }
    // VirGL: QEMU --gl leaves esp/efi/boot/virgl; use virpipe when present.
    let virgl = std::path::Path::new("/efi/efi/boot/virgl").exists()
        || std::path::Path::new("/efi/EFI/BOOT/virgl").exists();
    unsafe {
        if virgl {
            std::env::set_var("MESA_LOADER_DRIVER_OVERRIDE", "virtio_gpu");
            std::env::set_var("GALLIUM_DRIVER", "virgl");
            std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "0");
            boot_ok("VirGL detected (virtio_gpu)");
        } else {
            std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
        }
    }
    // sshd for hostfwd tcp::2222-:22 live SSH (best effort).
    let _ = std::fs::create_dir_all("/run/sshd");
    let _ = std::fs::create_dir_all("/var/empty");

    // Give uid-1000 daemons (mywima, etc.) access to DRM devices so they can
    // render. The kernel creates /dev/dri/card0 with root:video 0660 by
    // default; DragOS has no "video" group, so chmod it open. Best effort:
    // if no DRM device exists yet (headless boot), skip.
    use std::os::unix::ffi::OsStrExt;
    if let Ok(entries) = std::fs::read_dir("/dev/dri") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("card") || s.starts_with("renderD") {
                if let Ok(c) = std::ffi::CString::new(entry.path().as_os_str().as_bytes()) {
                    unsafe { libc::chmod(c.as_ptr(), 0o666); }
                }
            }
        }
    }
    // dropbear: minimal single-binary SSH server (statically pragmatic in
    // staging, dynamically linked against libcrypt/libc). Unlike OpenSSH
    // 10.x it has no sshd-session helper / PAM / privilege-separation
    // requirement, so it works on this kernel where sshd-session aborts in
    // glibc's abort() hlt trap immediately on spawn. Reads
    // /root/.ssh/authorized_keys for key auth; listens on port 22.
    for dropbear in ["/usr/sbin/dropbear", "/usr/bin/dropbear", "/sbin/dropbear"] {
        if std::path::Path::new(dropbear).exists() {
            let d = Daemon {
                name: "dropbear".to_string(),
                path: dropbear.to_string(),
                // -F: run in foreground so draginit tracks dropbear directly
                // (no double-fork daemonization). This ensures whoami's ppid
                // points to a process in PROCESS_TABLE so SIGCHLD delivery
                // works correctly when the session child exits. -p 0.0.0.0:22
                // binds to a numeric address so glibc's getaddrinfo() skips
                // its netlink-based __check_pf.
                args: vec!["-F".to_string(), "-p".to_string(), "0.0.0.0:22".to_string()],
                env: HashMap::new(),
                delay_ms: 0,
                restart: "never".to_string(),
                restart_delay_ms: 2000,
                backoff_cap_ms: None,
                uid: None,
                gid: None,
                need: Vec::new(),
                wait_path: None,
                wait_timeout_ms: 5000,
            };
            spawn_daemon(&d, true, "Started");
            break;
        }
    }
}

/// The serial console, as an owned `File`.
///
/// `cargo run -p tools -- test` drives the guest over QEMU's serial port
/// (`-serial mon:stdio`) and reads its stdout. A write to stdout here is a
/// `TtyDevice` write, which reaches the VT cell buffer and debugcon but *never*
/// COM1 -- so `[SHELL_READY]` and every test result line were invisible to the
/// harness, which then timed out waiting for a prompt. `/dev/ttyS0` is the port
/// itself, so test-mode output is written there directly.
///
/// Returns None when the node is absent. Only `exec_shell` calls this, and that
/// runs on the test-mode path alone, so an interactive boot never opens the port
/// and is unaffected. The fallback still matters: a kernel without the node must
/// yield a shell rather than a dead PID 1.
fn serial_console() -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    // O_WRONLY without O_CREAT: never fabricate the device, and never truncate.
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(0)
        .open("/dev/ttyS0")
        .ok()
}

fn exec_shell() -> ! {
    // The marker the harness gates on, on whichever sink it is watching. It is
    // written to the serial port when that node exists (test mode) and to stdout
    // otherwise, so an interactive boot is unaffected.
    let marker = b"[SHELL_READY]\n";
    match serial_console() {
        Some(mut serial) => {
            use std::io::Write;
            let _ = serial.write_all(marker);
            let _ = serial.flush();
        }
        None => {
            print!("[SHELL_READY]\n");
            let _ = std::io::stdout().flush();
        }
    }

    // Mirror init.sh: pty-hosted shell when available, plain sh otherwise.
    let has_ptyrun = std::path::Path::new("/bin/ptyrun").exists();
    let shell = if has_ptyrun { "/bin/ptyrun" } else { "/bin/sh" };

    let mut cmd = Command::new(shell);
    if has_ptyrun {
        cmd.arg("/bin/sh");
    }
    // Start in a valid directory — the shell inherits draginit's cwd, which
    // may be on the cleared initrd. chdir("/") ensures getcwd() works.
    let _ = unsafe { libc::chdir(std::ffi::CString::new("/").unwrap().as_ptr()) };
    // The test shell runs as root (uid 0). Point XDG_RUNTIME_DIR to root's
    // runtime directory so daemons or tests started by the harness don't try
    // to access another user's (1000) directory.
    cmd.env("XDG_RUNTIME_DIR", "/run/user/0");
    // In test mode the shell's stdout/stderr go to the serial port, so the
    // harness sees everything the shell prints. ptyrun keeps the VT for its own
    // stdin -- serial input reaches the guest through the COM1 IRQ into VT 1 --
    // so the shell still gets a real pty for termios and job control.
    if let Some(serial) = serial_console() {
        cmd.stdout(std::process::Stdio::from(serial));
        // A second handle for stderr: Stdio::from needs its own File, and
        // duplicating the fd would need libc. Re-opening the node is cheap and
        // keeps this dependency-free.
        if let Some(serial_err) = serial_console() {
            cmd.stderr(std::process::Stdio::from(serial_err));
        }
    }

    let err = cmd.exec();
    // exec() only returns on failure; without a shell PID 1 has nothing to do.
    println!("[draginit] FATAL: cannot exec shell: {}", err);
    let _ = std::io::stdout().flush();
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

struct Running {
    cfg: Daemon,
    pid: i32,
    spawned_at: Instant,
    attempt: u32,
}

/// A service awaiting its restart deadline.
struct Pending {
    cfg: Daemon,
    deadline: Instant,
    attempt: u32,
}

/// Write end of the SIGCHLD self-pipe (read end polled in main loop).
/// DragOS signalfd is a stub (sys_signalfd creates an eventfd that
/// never delivers signals), so wakeups use the classic self-pipe.
static SIGCHLD_PIPE_W: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_sigchld(_sig: libc::c_int) {
    let w = SIGCHLD_PIPE_W.load(std::sync::atomic::Ordering::Relaxed);
    if w >= 0 {
        let b = [1u8; 1];
        unsafe { libc::write(w, b.as_ptr() as *const _, 1) };
    }
}

/// Arm `fd` (timerfd) to fire at `deadline`; `None` disarms.
fn arm_timer(fd: libc::c_int, deadline: Option<Instant>) {
    if fd < 0 {
        return;
    }
    let mut its: libc::itimerspec = unsafe { std::mem::zeroed() };
    if let Some(d) = deadline {
        let dur = d.saturating_duration_since(Instant::now());
        its.it_value.tv_sec = dur.as_secs() as libc::time_t;
        its.it_value.tv_nsec = dur.subsec_nanos() as libc::c_long;
        if its.it_value.tv_sec == 0 && its.it_value.tv_nsec == 0 {
            its.it_value.tv_nsec = 1;
        }
    }
    unsafe { libc::timerfd_settime(fd, 0, &its, std::ptr::null_mut()) };
}

fn main() {
    // Ensure our cwd is on the root filesystem before anything else spawns.
    // The kernel starts draginit with a possibly-cleared (deleted) cwd, and
    // daemons we spawn in bootstrap_env inherit it — a deleted cwd makes every
    // getcwd() in those daemons' children fail, so put it on the root fs first.
    unsafe { libc::chdir(std::ffi::CString::new("/").unwrap().as_ptr()) };
    bootstrap_env();

    // Give the unprivileged session a runtime directory it can own, mirroring
    // Linux's /run/user/<uid>. draginit runs as root, so it may create and
    // chown it; session daemons (spawned as uid 1000 below) then have a place
    // for their sockets and runtime files.
    unsafe {
        if libc::mkdir(b"/run/user\0".as_ptr() as *const _, 0o755) != 0
            && *libc::__errno_location() != libc::EEXIST
        {
            log("failed to mkdir /run/user");
        }
        if libc::mkdir(b"/run/user/0\0".as_ptr() as *const _, 0o700) != 0
            && *libc::__errno_location() != libc::EEXIST
        {
            log("failed to mkdir /run/user/0");
        }
        if libc::mkdir(b"/run/user/1000\0".as_ptr() as *const _, 0o700) != 0
            && *libc::__errno_location() != libc::EEXIST
        {
            log("failed to mkdir /run/user/1000");
        } else {
            libc::chmod(b"/run/user/1000\0".as_ptr() as *const _, 0o700);
            if libc::chown(b"/run/user/1000\0".as_ptr() as *const _, 1000, 1000) != 0 {
                log("failed to chown /run/user/1000");
            }
        }
        // Create fontconfig cache directory so NetSurf can cache font info
        // at runtime (/run is tmpfs, so this won't persist across boots).
        // Need to create .cache parent first.
        if libc::mkdir(b"/run/user/1000/.cache\0".as_ptr() as *const _, 0o700) != 0
            && *libc::__errno_location() != libc::EEXIST
        {
            log("failed to mkdir /run/user/1000/.cache");
        } else {
            libc::chown(b"/run/user/1000/.cache\0".as_ptr() as *const _, 1000, 1000);
        }
        if libc::mkdir(b"/run/user/1000/.cache/fontconfig\0".as_ptr() as *const _, 0o700) != 0
            && *libc::__errno_location() != libc::EEXIST
        {
            log("failed to mkdir /run/user/1000/.cache/fontconfig");
        } else {
            libc::chown(b"/run/user/1000/.cache/fontconfig\0".as_ptr() as *const _, 1000, 1000);
        }
    }

    // Test harness path: interactive shell, no daemons.
    let is_test_mode = std::env::var("DRAGOS_TEST_MODE").ok().as_deref() == Some("1")
        || std::path::Path::new("/efi/efi/boot/test_mode").exists()
        || std::path::Path::new("/efi/EFI/BOOT/test_mode").exists()
        || std::path::Path::new("/test_mode").exists();

    if is_test_mode {
        exec_shell();
    }

    let configs = load_configs();
    let total_units = configs.len();
    if total_units > 0 {
        println!("DragOS init: starting {} services", total_units);
        let _ = std::io::stdout().flush();
    }
    let mut running: Vec<Running> = Vec::new();
    let mut started_services: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Start daemons respecting dependency requirements (OpenRC-style `need`).
    let mut pending = configs;
    let mut made_progress = true;

    while !pending.is_empty() && made_progress {
        made_progress = false;
        let mut i = 0;
        while i < pending.len() {
            let d = &pending[i];
            let all_deps_met = d.need.iter().all(|dep| started_services.contains(dep));
            if all_deps_met {
                let d = pending.remove(i);
                println!("Starting {}...", d.name);
                let _ = std::io::stdout().flush();
                // With a wait_path, the OK line waits until the path
                // appears (verb suppressed in spawn_daemon).
                let verb = if d.wait_path.is_some() { "" } else { "Started" };
                if let Some(pid) = spawn_daemon(&d, true, verb) {
                    // If service declares a wait_path, wait for it before considering it ready
                    if let Some(ref wpath) = d.wait_path {
                        let start = std::time::Instant::now();
                        let timeout = Duration::from_millis(d.wait_timeout_ms);
                        boot_wait(&format!("Waiting for {} ({})...", d.name, wpath));
                        while !std::path::Path::new(wpath).exists() && start.elapsed() < timeout {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        if std::path::Path::new(wpath).exists() {
                            boot_ok(&format!("Started {} (ready: {})", d.name, wpath));
                        } else {
                            boot_fail(&format!(
                                "Timed out waiting for {} ({}); continuing",
                                d.name, wpath
                            ));
                        }
                    }
                    started_services.insert(d.name.clone());
                    running.push(Running { cfg: d, pid, spawned_at: Instant::now(), attempt: 0 });
                }
                made_progress = true;
            } else {
                i += 1;
            }
        }
    }

    // Any remaining daemons with unmet or cyclic dependencies start as fallback
    for d in pending {
        println!(
            "Starting {} (fallback, unmet deps: {:?})...",
            d.name, d.need
        );
        let _ = std::io::stdout().flush();
        if let Some(pid) = spawn_daemon(&d, true, "Started") {
            started_services.insert(d.name.clone());
            running.push(Running { cfg: d, pid, spawned_at: Instant::now(), attempt: 0 });
        }
    }

    if total_units > 0 {
        if running.is_empty() {
            boot_fail("all services failed to start");
        } else {
            boot_ok(&format!(
                "Reached target Multi-User System ({} of {} services running)",
                running.len(),
                total_units
            ));
        }
    }

    // Event-driven supervision loop. Wake sources: SIGCHLD self-pipe
    // and a timerfd armed at the earliest restart deadline. Falls
    // back to 100 ms poll ticks if pipe/timer setup fails. PID 1
    // never exits: poll errors (EINTR) just re-loop.
    let mut wake_r: libc::c_int = -1;
    let mut timer_fd: libc::c_int = -1;
    unsafe {
        let mut fds = [0; 2];
        if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) == 0 {
            wake_r = fds[0];
            SIGCHLD_PIPE_W.store(fds[1], std::sync::atomic::Ordering::Relaxed);
            libc::signal(libc::SIGCHLD, on_sigchld as usize);
        } else {
            log("failed to create SIGCHLD wake pipe; falling back to 100ms ticks");
        }
        let tfd = libc::timerfd_create(libc::CLOCK_MONOTONIC, libc::TFD_CLOEXEC | libc::TFD_NONBLOCK);
        if tfd >= 0 {
            timer_fd = tfd;
        } else {
            log("failed to create timerfd; falling back to 100ms ticks");
        }
    }
    let mut pending_restarts: Vec<Pending> = Vec::new();
    loop {
        let next_deadline = pending_restarts.iter().map(|p| p.deadline).min();
        arm_timer(timer_fd, next_deadline);
        let timeout_ms: libc::c_int = match next_deadline {
            Some(d) => d.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as libc::c_int,
            None => if timer_fd < 0 || wake_r < 0 { 100 } else { -1 },
        };
        let mut pfds = [
            libc::pollfd { fd: wake_r, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: timer_fd, events: libc::POLLIN, revents: 0 },
        ];
        // Return value intentionally ignored: EINTR (SIGCHLD handler)
        // and timeout expiry both converge on the scans below. No
        // lost wakeup: a child exiting at any point leaves either a
        // pipe byte (next poll returns instantly) or is caught by the
        // unconditional reap drain.
        unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, timeout_ms) };

        if wake_r >= 0 {
            let mut buf = [0u8; 64];
            loop {
                let n = unsafe { libc::read(wake_r, buf.as_mut_ptr() as *mut _, buf.len()) };
                if n <= 0 { break; }
            }
        }
        if timer_fd >= 0 && pfds[1].revents & libc::POLLIN != 0 {
            let mut buf = [0u8; 8];
            unsafe { libc::read(timer_fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        }

        while let Some((pid, code, failed)) = reap_child() {
            if let Some(pos) = running.iter().position(|r| r.pid == pid) {
                let r = running.remove(pos);
                let should_restart = r.cfg.restart == "always"
                    || ((r.cfg.restart == "on-failure" || r.cfg.restart == "on_failure") && failed);
                if should_restart {
                    // Stable run (>= 60 s) resets the backoff ladder.
                    let attempt = if r.spawned_at.elapsed() >= Duration::from_secs(60) {
                        0
                    } else {
                        r.attempt
                    };
                    let delay = backoff_delay(&r.cfg, attempt);
                    boot_fail(&format!(
                        "{} exited ({}); restarting in {}ms",
                        r.cfg.name, code, delay
                    ));
                    pending_restarts.push(Pending {
                        cfg: r.cfg,
                        deadline: Instant::now() + Duration::from_millis(delay),
                        attempt: attempt + 1,
                    });
                } else if failed {
                    boot_fail(&format!("{} exited ({})", r.cfg.name, code));
                } else {
                    boot_ok(&format!("{} exited ({})", r.cfg.name, code));
                }
            } else {
                log(&format!("reaped unknown pid {} ({})", pid, code));
            }
        }

        let now = Instant::now();
        let mut i = 0;
        while i < pending_restarts.len() {
            if pending_restarts[i].deadline <= now {
                let p = pending_restarts.remove(i);
                if let Some(new_pid) = spawn_daemon(&p.cfg, false, "Restarted") {
                    running.push(Running {
                        cfg: p.cfg,
                        pid: new_pid,
                        spawned_at: Instant::now(),
                        attempt: p.attempt,
                    });
                }
            } else {
                i += 1;
            }
        }
    }
}

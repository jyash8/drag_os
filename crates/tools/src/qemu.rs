use std::path::Path;
use std::process::{Child, Command, Stdio};

/// Path of the QMP monitor socket created by `build_command` and used by
/// every host-side control action (`screendump`, the MSC hotplug test).
pub const QMP_SOCKET: &str = "/tmp/dragos-qmp.sock";

/// qdev id of the usb-storage device attached by `DRAGOS_USB_STORAGE=1`.
/// The MSC hotplug test addresses the device by this id over QMP
/// (`device_del` / `device_add`); the block backend keeps its own id
/// (`USB_STORAGE_DRIVE_ID`) so the two ids can never collide.
pub const USB_STORAGE_DEV_ID: &str = "usbdisk0";

/// Block-backend id of the usb-storage test image (`-drive ...,id=`).
pub const USB_STORAGE_DRIVE_ID: &str = "usbst0";

/// Capture the current guest screen through QMP (`screendump`) on the
/// monitor socket of a RUNNING QEMU. In headless GL mode the harness
/// already selects `egl-headless,gl=on`, which gives QEMU a graphic
/// console surface, so this works for the 2D console and the virgl
/// scanout alike (a plain `-display none` has no surface to read).
pub fn screendump(path: &str) -> Result<(), String> {
    qmp_execute("screendump", Some(&format!("{{\"filename\":\"{path}\"}}")))?;
    Ok(())
}

fn qmp_read_line(
    reader: &mut std::io::BufReader<std::os::unix::net::UnixStream>,
) -> Result<String, String> {
    use std::io::BufRead;
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("QMP read: {e}"))?;
    if n == 0 {
        return Err("QMP connection closed".to_string());
    }
    Ok(line)
}

/// Read QMP replies until `return` or `error`. Asynchronous events (e.g.
/// `DEVICE_DELETED`) interleave on the same stream and are skipped: they are
/// not replies to the command.
fn qmp_wait_reply(
    reader: &mut std::io::BufReader<std::os::unix::net::UnixStream>,
    what: &str,
) -> Result<String, String> {
    loop {
        let line = qmp_read_line(reader)?;
        if line.contains("\"error\"") {
            return Err(format!("QMP {what} failed: {}", line.trim()));
        }
        if line.contains("\"return\"") {
            return Ok(line.trim().to_string());
        }
    }
}

/// One QMP command over a fresh connection to the running QEMU.
/// `-qmp unix:...,server,nowait` accepts one client at a time and every
/// caller here is a short-lived control action, so connect/execute/close is
/// simpler than keeping a session alive across threads.
fn qmp_execute(execute: &str, arguments: Option<&str>) -> Result<String, String> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let mut s =
        UnixStream::connect(QMP_SOCKET).map_err(|e| format!("connect {QMP_SOCKET}: {e}"))?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok();
    let mut reader = std::io::BufReader::new(
        s.try_clone()
            .map_err(|e| format!("clone QMP socket: {e}"))?,
    );
    let _greeting = qmp_read_line(&mut reader)?; // QMP greeting
    s.write_all(b"{\"execute\":\"qmp_capabilities\"}")
        .map_err(|e| format!("QMP write: {e}"))?;
    let _caps = qmp_wait_reply(&mut reader, "qmp_capabilities")?;
    let cmd = match arguments {
        Some(args) => format!("{{\"execute\":\"{execute}\",\"arguments\":{args}}}"),
        None => format!("{{\"execute\":\"{execute}\"}}"),
    };
    s.write_all(cmd.as_bytes())
        .map_err(|e| format!("QMP write: {e}"))?;
    qmp_wait_reply(&mut reader, execute)
}

/// Unplug a qdev device by id (MSC hotplug test: the guest sees a USB
/// disconnect and the kernel must unregister the `/dev/sd*` node).
pub fn qmp_device_del(id: &str) -> Result<(), String> {
    qmp_execute("device_del", Some(&format!("{{\"id\":\"{id}\"}}")))?;
    Ok(())
}

/// Plug a usb-storage device back in, reusing the still-existing block
/// backend `drive_id` (MSC hotplug test: the kernel must register a new
/// `/dev/sd*`). QEMU's `device_del` teardown is asynchronous, so a still-busy
/// backend is retried briefly instead of failing the whole test.
pub fn qmp_device_add_usb_storage(drive_id: &str, dev_id: &str) -> Result<(), String> {
    let args =
        format!("{{\"driver\":\"usb-storage\",\"drive\":\"{drive_id}\",\"id\":\"{dev_id}\"}}");
    let mut last = String::new();
    for _ in 0..10 {
        match qmp_execute("device_add", Some(&args)) {
            Ok(_) => return Ok(()),
            Err(e) => {
                last = e;
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    }
    Err(last)
}

#[derive(Debug, Clone)]
pub struct QemuConfig {
    pub memory: String,
    pub smp: u32,
    pub gdb: bool,
    pub no_audio: bool,
    pub trace: bool,
    pub headless: bool,
    pub gl: bool,
    pub sdl: bool,
    /// Attach an Intel HDA controller + duplex codec in addition to the
    /// default AC97 device. Opt-in (also via `DRAGOS_QEMU_HDA=1`), so the
    /// default AC97-only configuration and its tests are untouched.
    pub hda: bool,
    pub extra_args: Vec<String>,
}

/// Create the raw USB-storage test image (64 MiB) if absent: sector 0
/// carries the "USBSTOR!" signature + 0x55AA boot signature the guest
/// probe asserts on. `*.img` is gitignored.
fn ensure_usb_storage_image(path: &Path) {
    use std::io::{Seek, SeekFrom, Write};
    if path.exists() {
        return;
    }
    let Ok(mut f) = std::fs::OpenOptions::new().create(true).write(true).open(path) else {
        return;
    };
    let _ = f.set_len(64 << 20);
    let _ = f.seek(SeekFrom::Start(0));
    let _ = f.write_all(b"USBSTOR!");
    let _ = f.seek(SeekFrom::Start(510));
    let _ = f.write_all(&[0x55, 0xAA]);
}

impl Default for QemuConfig {
    fn default() -> Self {
        Self {
            memory: "4G".to_string(),
            // DRAGOS_QEMU_SMP overrides for experiments (e.g. 1 = single
            // CPU to discriminate cross-CPU races from single-CPU bugs).
            smp: std::env::var("DRAGOS_QEMU_SMP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2),
            gdb: false,
            no_audio: false,
            trace: false,
            headless: false,
            // virgl host GPU is the default (virtio-vga-gl); guest
            // auto-selects virpipe via the esp virgl flag. Software
            // rendering (llvmpipe) is too slow for video/compositing.
            gl: true,
            sdl: false,
            hda: false,
            extra_args: Vec::new(),
        }
    }
}

pub fn clean_test_mode(root: &Path) {
    let _ = std::fs::remove_file(root.join("esp/efi/boot/test_mode"));
    let disk_img = root.join("disk.img");
    if disk_img.exists() {
        let _ = Command::new("debugfs")
            .args(["-w", "-R", "rm /test_mode", disk_img.to_str().unwrap()])
            .output();
    }
}

impl QemuConfig {
    pub fn build_command(&self, root: &Path) -> Command {
        // Enforce the kernel's compile-time CPU ceiling. `MAX_CPUS` bounds
        // every per-CPU array in the kernel, so running QEMU with more
        // `-smp` CPUs than the kernel can index is memory corruption, not a
        // config nuance. Both this harness and the kernel read the same
        // `shared::cpu::MAX_CPUS`, so raising one without the other is
        // impossible — this fires before QEMU even starts.
        assert!(
            self.smp as usize <= shared::cpu::MAX_CPUS,
            "-smp ({}) exceeds the kernel's MAX_CPUS ({}); raise \
             shared::cpu::MAX_CPUS and rebuild the kernel first",
            self.smp,
            shared::cpu::MAX_CPUS
        );

        let mut cmd = Command::new("qemu-system-x86_64");

        // Use KVM acceleration if available
        if Path::new("/dev/kvm").exists() {
            cmd.arg("-enable-kvm");
            // Expose the host's full CPU feature set. DragOS runs many
            // dynamically-linked userspace binaries (glibc/wayland stack);
            // advertising only qemu64's subset makes IFUNC selection pick
            // routines that fault on unsupported instructions.
            // DRAGOS_QEMU_CPU overrides the model for experiments, e.g.
            // "host,-avx2" to hide AVX2 from the guest (llvmpipe emits
            // vpgatherdd only when AVX2 is visible; the gather is the
            // confirmed JIT wild-read source).
            cmd.arg("-cpu")
                .arg(std::env::var("DRAGOS_QEMU_CPU").unwrap_or_else(|_| "host".to_string()));
        }

        cmd.arg("-smp").arg(self.smp.to_string());
        cmd.arg("-m").arg(&self.memory);

        if !self.no_audio {
            // Pick the audio backend instead of assuming one exists.
            //
            // `pa,id=snd0` makes QEMU *abort at startup* when it cannot reach a
            // PulseAudio server ("could not stat pidfile
            // /run/user/1000/pulse/pid"), so asking for it unconditionally
            // meant `cargo run -p tools -- run` failed outright on any machine
            // without a running pipewire/pulse daemon — including this one. The
            // guest is not using sound, so degrade to QEMU's null backend
            // rather than refusing to boot.
            //
            // A server is considered reachable if PULSE_SERVER is set, or the
            // per-user pulse *pidfile* exists. It must be the pidfile and not
            // just the directory: QEMU stats `$XDG_RUNTIME_DIR/pulse/pid` and
            // aborts if that is missing, even when a `native` socket sits
            // happily in the same directory. Testing the directory is how this
            // check previously passed a machine that then refused to boot.
            let pulse_present = std::env::var_os("PULSE_SERVER").is_some()
                || std::env::var_os("XDG_RUNTIME_DIR")
                    .map(|d| Path::new(&d).join("pulse").join("pid").exists())
                    .unwrap_or(false);
            let use_pa = !self.headless && pulse_present;
            if self.headless || !pulse_present {
                if !self.headless {
                    eprintln!(
                        "[tools] no PulseAudio server found; using the null audio \
                         backend (pass --no-audio to omit the device entirely)"
                    );
                }
            }
            let audiodev = if use_pa { "pa,id=snd0" } else { "none,id=snd0" };
            cmd.args([
                "-audiodev",
                audiodev,
                "-machine",
                "pc,pcspk-audiodev=snd0,i8042=off",
                "-device",
                "AC97,audiodev=snd0",
            ]);

            // Opt-in Intel HDA (ich9) controller + duplex codec, sharing the
            // same audio backend. Default off: the AC97-only configuration is
            // what every existing audio test boots. Enable with
            // DRAGOS_QEMU_HDA=1 (or the `hda` config field).
            if self.hda || std::env::var("DRAGOS_QEMU_HDA").ok().as_deref() == Some("1") {
                cmd.args([
                    "-device",
                    "ich9-intel-hda",
                    "-device",
                    "hda-duplex,audiodev=snd0",
                ]);
            }

            // Opt-in virtio-sound (modern virtio PCI device 0x1059, which
            // drivers/sound/virtio_snd.rs binds). Shares the snd0 backend
            // with AC97/HDA. Default off so existing audio boots are
            // unchanged; DRAGOS_QEMU_SND=1 mirrors DRAGOS_QEMU_NIC /
            // DRAGOS_QEMU_HDA. Only meaningful while audio devices are being
            // added at all: without them there is no snd0 audiodev to attach.
            if std::env::var("DRAGOS_QEMU_SND").ok().as_deref() == Some("1") {
                cmd.args(["-device", "virtio-sound-pci,audiodev=snd0"]);
            }
        }

        // DRAGOS_QEMU_NIC=e1000 (or e1000e): Intel PRO/1000 instead of the
        // default virtio-net, for the Rust e1000 driver
        // (crates/kernel/src/drivers/e1000.rs). Unset = unchanged.
        let nic_override = std::env::var("DRAGOS_QEMU_NIC").unwrap_or_default();
        let net_device = if nic_override == "e1000" {
            "e1000,netdev=n0"
        } else if nic_override == "e1000e" {
            "e1000e,netdev=n0"
        } else if std::env::var_os("DRAGOS_ORACLE_NET").is_some() {
            // DRAGOS_ORACLE_NET=1: modern-only virtio-net (0x1041) for the
            // LinuxKPI C oracle, which rejects the transitional device.
            "virtio-net-pci,netdev=n0,disable-legacy=on"
        } else {
            "virtio-net-pci,netdev=n0"
        };
        cmd.args([
            "-netdev",
            "user,id=n0,hostfwd=tcp::8080-:80,hostfwd=tcp::2222-:22",
            "-device",
            net_device,
        ]);
        // DRAGOS_NET_DUMP=<path>: capture the virtual NIC wire into a pcap
        // (QEMU filter-dump). Host-side ground truth for DNS/TCP debugging
        // without any guest or kernel instrumentation.
        if let Ok(dump) = std::env::var("DRAGOS_NET_DUMP") {
            if !dump.is_empty() {
                cmd.args([
                    "-object",
                    &format!("filter-dump,id=f0,netdev=n0,file={dump}"),
                ]);
            }
        }

        // VirGL flag: create/remove esp/efi/boot/virgl for guest auto-detect
        let virgl_flag = root.join("esp/efi/boot/virgl");
        if self.gl {
            let _ = std::fs::create_dir_all(virgl_flag.parent().unwrap());
            let _ = std::fs::write(&virgl_flag, b"");
        } else {
            let _ = std::fs::remove_file(&virgl_flag);
        }

        // Ensure test_mode flag is never present in interactive runs
        if !self.headless {
            clean_test_mode(root);
        }

        let ovmf_code = root.join("OVMF_CODE.fd");
        let ovmf_vars = root.join("OVMF_VARS.fd");
        let _esp_dir = root.join("esp");
        let esp_fat32 = root.join("esp_fat32.img");
        let disk_img = root.join("disk.img");

        cmd.args([
            "-drive",
            &format!(
                "if=pflash,format=raw,readonly=on,file={}",
                ovmf_code.display()
            ),
            "-drive",
            &format!(
                "if=pflash,format=raw,readonly=on,file={}",
                ovmf_vars.display()
            ),
            "-drive",
            &format!("format=raw,file={}", esp_fat32.display()),
            "-drive",
            // snapshot=on: the guest mounts this ext4 read-write, so a guest
                // crash can corrupt it (it has emptied /bin several times).
                // Writes go to a throwaway qcow2 overlay instead, keeping
                // disk.img pristine; harness-side debugfs edits still apply
                // because they happen before boot on the base image.
                // snapshot=on: the guest mounts this ext4 read-write, so a guest
                // crash can corrupt it (it has emptied /bin several times).
                // Writes go to a throwaway qcow2 overlay instead, keeping
                // disk.img pristine; harness-side debugfs edits still apply
                // because they happen before boot on the base image.
                // DRAGOS_QEMU_SNAPSHOT=off keeps guest writes (e.g. loader
                // traces written by a test) in disk.img for post-mortem
                // extraction; default stays snapshot=on.
                &format!(
                    "file={},format=raw,if=none,id=vd0,snapshot={}",
                    disk_img.display(),
                    std::env::var("DRAGOS_QEMU_SNAPSHOT").unwrap_or_else(|_| "on".to_string())
                ),
            "-device",
            "virtio-blk-pci,drive=vd0",
            "-device",
            "edu",
            "-debugcon",
            "file:uefi_debug.log",
            "-global",
            "isa-debugcon.iobase=0x402",
            "-serial",
            "mon:stdio",
        ]);


        // DRAGOS_QEMU_NO_GPU=1 boots with NO virtio-gpu device: the firmware
        // GOP framebuffer is then the only display, simpledrm registers on
        // it, and a compositor's scanout is the plain console surface -
        // which `screendump` can capture (a virgl scanout cannot). Used to
        // obtain pixel proof of mywima.
        let no_gpu = std::env::var("DRAGOS_QEMU_NO_GPU").ok().as_deref() == Some("1");
        if self.gl {
            // virgl host GPU: requires host virglrenderer + GL display.
            // ponytail: venus=true enables the Venus Vulkan capset (guest
            // Vulkan via virgl); blob+hostmem are its prerequisites.
            // Harmless when the guest doesn't use Vulkan.
            if !no_gpu {
                cmd.args(["-device", "virtio-vga-gl,edid=on,xres=1280,yres=800,venus=true,blob=true,hostmem=256M"]);
            }
            // DRAGOS_TEST_GTK=1 runs a *test* with a real on-screen window even
            // though the harness drives QEMU headlessly. Needed whenever the
            // thing under test is a picture: a virtio-gpu scanout cannot be
            // captured by `screendump` (QEMU reports "no surface" once the
            // guest programs it), so the only way to see the frame is to give
            // it a window and let a human look.
            let want_window = std::env::var("DRAGOS_TEST_GTK").ok().as_deref() == Some("1");
            // ponytail: DRAGOS_QEMU_DISPLAY overrides the display backend for
            // experiments that must sweep it ("egl-headless,gl=on",
            // "sdl,gl=on", "gtk,gl=es", ...). Unset = behavior unchanged.
            // Needed because VNC is incompatible with the GL context on QEMU
            // 11.1, so egl-headless + screendump is the only scripted capture
            // channel for a virgl scanout.
            if let Ok(spec) = std::env::var("DRAGOS_QEMU_DISPLAY") {
                cmd.args(["-display", &spec]);
            } else if !self.headless || want_window {
                if self.sdl {
                    cmd.args(["-display", "sdl,gl=on"]);
                } else {
                    cmd.args(["-display", "gtk,gl=on"]);
                }
                // ponytail: DRAGOS_FULLSCREEN=1 for unattended visual checks.
                // A virgl scanout cannot be captured with `screendump` (the host
                // reports "no surface" once the guest programs the scanout), so
                // the only oracle is a real window. But a normal window is
                // unreliable as an oracle for exactly the same reason: the
                // compositor may stack another window over it, and a screen
                // capture then silently measures the wrong pixels. It already
                // cost one run -- two "measurements" that were a browser.
                //
                // Fullscreen removes the ambiguity, because nothing can be
                // stacked above a fullscreen window. It is opt-in rather than
                // the default because it takes over the user's display, which
                // is not something a build tool should do unasked.
                //
                // The spelling is `-full-screen`, not `-fullscreen`; QEMU 11.1
                // rejects the latter outright ("invalid option") and also
                // rejects `gtk,...,fullscreen=on` ("Parameter 'fullscreen' is
                // unexpected"). It is a top-level option, not a display
                // suboption, so it must be a separate argv entry.
                if std::env::var("DRAGOS_FULLSCREEN").ok().as_deref() == Some("1") {
                    cmd.arg("-full-screen");
                }
            } else {
                // ponytail: single GL display; a later `-display none` would
                // override it and strip GL (virgl then never negotiates).
                // egl-headless *is* a display backend, so it creates a graphic
                // console surface and `screendump` works. The later headless
                // branch must not then add `-display none` on top of it, which
                // is what made the monitor answer "no surface".
                cmd.args(["-display", "egl-headless,gl=on"]);
            }
        } else {
            if !no_gpu {
                cmd.args(["-device", "virtio-vga,xres=1280,yres=800"]);
            }
            if let Ok(spec) = std::env::var("DRAGOS_QEMU_DISPLAY") {
                cmd.args(["-display", &spec]);
            } else if !self.headless {
                if self.sdl {
                    cmd.args(["-display", "sdl"]);
                } else {
                    cmd.args(["-display", "gtk"]);
                }
            }
        }

        // QEMU's built-in trace backend. `DRAGOS_TRACE=1` turns on every
        // virtio_gpu_* event, which is the only host-side visibility we have
        // without patching QEMU -- and the flicker is a host-side problem
        // (docs/virgl-vs-linux.md §10: draws are correct and symmetric, the guest
        // encodings are verified byte-for-byte, so the fault is in what QEMU does
        // with them).
        //
        // `-d trace:<events>` selects the trace *log* backend; `-D` names the
        // file. Without -D the events go to stderr and drown the serial console.
        //
        // Events include virtio_gpu_cmd_set_scanout, virtio_gpu_cmd_res_flush,
        // virtio_gpu_cmd_ctx_res_attach and virtio_gpu_fence_{ctrl,resp}.
        if std::env::var("DRAGOS_TRACE").ok().as_deref() == Some("1") {
            let path = std::env::var("DRAGOS_TRACE_FILE")
                .unwrap_or_else(|_| "/tmp/opencode/qemu-trace.log".to_string());
            // Must be `-trace enable=...,file=...` and NOT `-d trace:... -D ...`:
            // `-D` names the single log file shared by ALL `-d` domains, so it
            // collides with DRAGOS_QEMU_DLOG and whichever comes last wins for
            // both. Measured: the trace file was never created and the DLOG
            // file existed but stayed empty while virtio-gpu traffic flowed.
            cmd.arg("-trace");
            cmd.arg(format!("enable=virtio_gpu*,file={}", path));
        }

        let mon_sock = "/tmp/dragos-mon.sock";
        let _ = std::fs::remove_file(mon_sock);
        cmd.args(["-monitor", &format!("unix:{},server,nowait", mon_sock)]);

        // QMP as well as HMP. The HMP socket is a line editor that reads one
        // byte at a time and accepts a single client, which makes it a poor
        // control channel: it echoes every character back and drops the
        // connection after a command, so a script asking two questions gets a
        // BrokenPipe rather than the second answer. QMP is newline-delimited
        // JSON with a real event stream, so `{"execute":"screendump"}` and
        // `human-monitor-command` are both reliable and scriptable.
        let qmp_sock = QMP_SOCKET;
        let _ = std::fs::remove_file(qmp_sock);
        cmd.args(["-qmp", &format!("unix:{},server,nowait", qmp_sock)]);

        cmd.args([
            "-device",
            "qemu-xhci",
            "-device",
            // Explicit id: QMP input-send-event addresses input devices by
            // qdev id, and without one the USB keyboard is unreachable for
            // automated key injection (every path form is DeviceNotFound).
            "usb-kbd,id=kbd0",
            "-device",
            "usb-tablet",
            "-no-reboot",
        ]);
        // DRAGOS_DISK_RIG=1: attach three SATA disks on one AHCI controller
        // for the multi-disk / partition discovery test (scripts/disk-rig.py).
        if std::env::var("DRAGOS_DISK_RIG").ok().as_deref() == Some("1") {
            let rig_dir = root.join("artifacts/disk-rig");
            cmd.args(["-device", "ahci,id=ahci0"]);
            for (i, file) in ["gpt.img", "mbr.img", "backup.img"].iter().enumerate() {
                let img = rig_dir.join(file);
                cmd.args([
                    "-drive",
                    &format!(
                        "file={},format=raw,if=none,id=rig{},snapshot=on",
                        img.display(),
                        i
                    ),
                    "-device",
                    &format!("ide-hd,drive=rig{},bus=ahci0.{}", i, i),
                ]);
            }
        }

        // DRAGOS_USB_STORAGE=1: attach a raw usb-storage image (MSC test rig).
        // Gate off => argv unchanged. The device carries an explicit qdev id
        // so the MSC hotplug test can unplug/replug it over QMP; the drive
        // backend id is what `device_add` re-attaches to.
        if std::env::var("DRAGOS_USB_STORAGE").ok().as_deref() == Some("1") {
            let usb_img = root.join("usb_storage.img");
            ensure_usb_storage_image(&usb_img);
            cmd.args([
                "-drive",
                &format!(
                    "file={},format=raw,if=none,id={}",
                    usb_img.display(),
                    USB_STORAGE_DRIVE_ID
                ),
                "-device",
                &format!(
                    "usb-storage,drive={},id={}",
                    USB_STORAGE_DRIVE_ID, USB_STORAGE_DEV_ID
                ),
            ]);
        }

        // DRAGOS_USB_AUDIO=1: attach QEMU's USB audio class device (UAC1,
        // playback + capture) to the xHCI bus so the uaudio driver
        // (drivers/usb/uaudio.rs) can be exercised from the guest.
        // Opt-in so existing boots are unchanged. Like usb-storage it is
        // added after qemu-xhci: a USB device needs its controller's bus to
        // exist first. It shares the snd0 backend with AC97/HDA (the null
        // backend in headless tests); with --no-audio there is no audio
        // subsystem to attach to, so (like AC97) the device is omitted.
        if !self.no_audio && std::env::var("DRAGOS_USB_AUDIO").ok().as_deref() == Some("1") {
            cmd.args(["-device", "usb-audio,audiodev=snd0"]);
        }

        // `-d int,cpu_reset` writes QEMU's own view of every interrupt and,
        // critically, every CPU reset, to a separate log. This exists because
        // the guest dies *silently* under `-no-reboot`: a triple fault resets
        // the machine, QEMU exits, and nothing in the guest's own output says
        // so. Zero KERNEL PANIC, zero BADRIP, log simply stops growing. Two
        // distinct deaths have been seen with that same signature (one right
        // after an execve of a Wayland client, one in steady-state rendering),
        // and neither could be told apart from a deadlock or a halted CPU by
        // inspecting the guest -- which is guesswork.
        //
        // `cpu_reset` is the discriminator: it tells us the machine was reset
        // rather than wedged, and `int` shows the last interrupts before the
        // reset, which is the only way to see what the CPU was doing.
        if std::env::var("DRAGOS_RESETLOG").ok().as_deref() == Some("1") {
            let path = std::env::var("DRAGOS_RESETLOG_FILE")
                .unwrap_or_else(|_| "/tmp/opencode/qemu_reset.log".to_string());
            cmd.arg("-d");
            cmd.arg("int,cpu_reset");
            cmd.arg("-D");
            cmd.arg(&path);
        }

        if self.trace {
            cmd.args(["-d", "int,cpu_reset", "-D", "qemu_trace.log"]);
        }
        // ponytail: DRAGOS_QEMU_DLOG=file captures qemu_log (guest_errors etc).
        if let Ok(path) = std::env::var("DRAGOS_QEMU_DLOG") {
            cmd.args(["-d", "guest_errors", "-D", &path]);
        }

        if self.gdb {
            cmd.args(["-s", "-S"]);
        }

        if self.headless {
            // A GL run already asked for `egl-headless` above; adding
            // `-display none` here would override it and remove the graphic
            // console, so `screendump` has nothing to read. `-nographic`
            // likewise implies `-display none`, so neither is safe here.
            if !self.gl {
                cmd.args(["-display", "none", "-nographic"]);
            }
        }

        for arg in &self.extra_args {
            cmd.arg(arg);
        }

        cmd.current_dir(root);
        cmd
    }

    pub fn run_interactive(&self, root: &Path) -> Result<(), String> {
        clean_test_mode(root);
        println!(
            "==> [tools] Launching QEMU (RAM: {}, SMP: {}, GDB: {})",
            self.memory, self.smp, self.gdb
        );
        let mut cmd = self.build_command(root);

        let status = cmd
            .status()
            .map_err(|e| format!("Failed to start QEMU: {}", e))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("QEMU exited with status: {}", status))
        }
    }

    pub fn spawn_headless(&self, root: &Path) -> Result<Child, String> {
        let mut config = self.clone();
        config.headless = true;
        // In headless mode, build_command automatically switches the audiodev
        // backend to `none,id=snd0` (null audio backend) so QEMU runs without
        // requiring a host PulseAudio daemon.
        // ponytail: --gl tests opt in via DRAGOS_TEST_GL=1 (virgl headless needs host EGL).
        if std::env::var("DRAGOS_TEST_GL").ok().as_deref() == Some("1") {
            config.gl = true;
        }
        let mut cmd = config.build_command(root);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        // ponytail: DRAGOS_QEMU_STDERR=file captures QEMU stderr (virgl errors)
        // instead of the default pipe (which is unread and dropped).
        if let Ok(path) = std::env::var("DRAGOS_QEMU_STDERR") {
            let f = std::fs::File::create(&path)
                .map_err(|e| format!("Failed to create {}: {}", path, e))?;
            cmd.stderr(Stdio::from(f));
        } else {
            cmd.stderr(Stdio::piped());
        }
        cmd.spawn()
            .map_err(|e| format!("Failed to spawn headless QEMU: {}", e))
    }
}

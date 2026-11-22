#!/usr/bin/env python3
"""Control experiment: boot the Ubuntu 24.04 live ISO under the IDENTICAL
QEMU device and GTK/GL display backend used for the failing DragOS boots,
capture the live window, and test for the DragOS shear law.

Reference config (same as scratch/run_ubuntu_virgl.py / run_ubuntu_trace.py):
  -device virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M
  -display gtk,gl=on

Writes captures to /tmp/ubuntu_check/ and prints an autocorrelation summary.
Only terminates the QEMU process it starts. Never pkill.
"""
import subprocess, time, os, sys, json

root = "/home/jyash8/Projects/drag_os"
os.chdir(root)

ISO = "ubuntu-24.04.5.1-desktop-amd64.iso"
OUT = "/tmp/ubuntu_check"
os.makedirs(OUT, exist_ok=True)
for f in os.listdir(OUT):
    os.remove(os.path.join(OUT, f))

sock = "/tmp/ubuntu-check-qmp.sock"
if os.path.exists(sock):
    os.remove(sock)

max_wait = int(sys.argv[1]) if len(sys.argv) > 1 else 420

cmd = [
    "qemu-system-x86_64",
    "-enable-kvm",
    "-smp", "2",
    "-m", "4G",
    "-audiodev", "none,id=snd0",
    "-machine", "pc,pcspk-audiodev=snd0,i8042=off",
    "-device", "AC97,audiodev=snd0",
    "-netdev", "user,id=n0",
    "-device", "virtio-net-pci,netdev=n0",
    "-cdrom", ISO,
    "-boot", "d",
    "-device", "virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M",
    "-display", "gtk,gl=on",
    "-qmp", f"unix:{sock},server,nowait",
    "-device", "qemu-xhci",
    "-device", "usb-kbd",
    "-device", "usb-tablet",
    "-device", "usb-mouse",
    "-no-reboot",
]

for ev in os.environ.get("QEMU_TRACE", "").split(","):
    if ev:
        cmd += ["-trace", f"enable={ev}"]
if os.environ.get("QEMU_TRACE"):
    cmd += ["-D", f"{OUT}/qemu_trace.log"]

env = os.environ.copy()
env.pop("LD_PRELOAD", None)

print(f"[ubuntu] starting QEMU (gtk,gl=on), max_wait={max_wait}s", flush=True)
proc = subprocess.Popen(cmd, env=env,
                        stderr=open(f"{OUT}/qemu.log", "w"))


def window_geom():
    try:
        res = subprocess.run(["hyprctl", "clients", "-j"], capture_output=True,
                             text=True, check=True)
        for c in json.loads(res.stdout):
            if c.get("pid") == proc.pid:
                return (c["at"][0], c["at"][1], c["size"][0], c["size"][1],
                        c.get("title", ""))
    except Exception as e:
        print("[ubuntu] hyprctl failed:", e, flush=True)
    return None


def grab(tag):
    g = window_geom()
    if not g:
        return None
    gx, gy, gw, gh, title = g
    p = f"{OUT}/frame_{tag}.png"
    subprocess.run(["grim", "-g", f"{gx},{gy} {gw}x{gh}", p], check=False)
    exists = os.path.exists(p)
    print(f"[ubuntu] grab {tag}: title={title!r} geom=({gx},{gy},{gw},{gh}) ok={exists}",
          flush=True)
    return p if exists else None


def content_score(path):
    if not path:
        return 0.0
    try:
        from PIL import Image
        import numpy as np
        a = np.asarray(Image.open(path).convert("L"), dtype=np.float32)
        return float(a.std())
    except Exception as e:
        print("[ubuntu] score failed:", e, flush=True)
        return 0.0


t0 = time.time()
last = None
desktop_seen = 0
best = (None, -1.0)
while time.time() - t0 < max_wait:
    last = grab("poll")
    s = content_score(last)
    el = time.time() - t0
    mean = m = 0.0
    if last:
        try:
            from PIL import Image
            import numpy as np
            a = np.asarray(Image.open(last).convert("L"), dtype=np.float32)
            mean = float(a.mean())
        except Exception:
            pass
    print(f"[ubuntu] t={el:6.1f}s content_std={s:.1f} mean={mean:.1f}", flush=True)
    if last:
        os.replace(last, f"{OUT}/latest.png")
        last = f"{OUT}/latest.png"
        if s > best[1]:
            import shutil
            shutil.copy(last, f"{OUT}/best.png")
            best = (last, s)
    # Desktop is only plausible well after the boot splash; require minimum age,
    # bright-ish mean, and repeated stable content.
    if el > 150 and s > 25.0 and mean > 30.0:
        desktop_seen += 1
        if desktop_seen >= 3:
            print("[ubuntu] desktop looks up; stopping poll", flush=True)
            break
    else:
        desktop_seen = 0
    time.sleep(20)

# settle, then a burst to catch any double-buffer alternation
time.sleep(10)
print("[ubuntu] burst", flush=True)
for i in range(24):
    grab(f"burst{i:02d}")
    time.sleep(0.05)

print(f"[ubuntu] terminating QEMU {proc.pid}", flush=True)
proc.terminate()
try:
    proc.wait(timeout=8)
except subprocess.TimeoutExpired:
    proc.kill()

# ---- analysis: is the DragOS 40-guest-px column shear present? --------------
try:
    from PIL import Image
    import numpy as np
    best = None
    for f in sorted(os.listdir(OUT)):
        if not f.startswith(("frame_", "latest")):
            continue
        p = os.path.join(OUT, f)
        try:
            a = np.asarray(Image.open(p).convert("L"), dtype=np.float32)
        except Exception:
            continue
        if best is None or a.std() > best[1]:
            best = (p, a.std(), a)
    if best:
        p, s, a = best
        h, w = a.shape
        band = a[int(h * 0.25):int(h * 0.90), :]
        c = band - band.mean()
        f = np.fft.rfft(c, axis=1)
        ac = np.fft.irfft((f * np.conj(f)).real, axis=1).real
        prof = ac.mean(axis=0)
        prof = prof / prof[0]
        peaks = [(i, float(prof[i])) for i in range(2, min(160, len(prof) - 1))
                 if prof[i] > prof[i - 1] and prof[i] >= prof[i + 1]]
        peaks.sort(key=lambda x: -x[1])
        print(f"[ubuntu] best capture {p} std={s:.1f} size={w}x{h}")
        print("[ubuntu] top horizontal autocorr peaks (window px):",
              [(i, round(v, 3)) for i, v in peaks[:8]], flush=True)
        # DragOS law: 40 guest px period = 25 window px at 0.625 scale
        for lag in (20, 25, 50, 64):
            if lag < len(prof):
                print(f"[ubuntu]   ac[lag={lag}] = {prof[lag]:.4f}", flush=True)
except Exception as e:
    print("[ubuntu] analysis failed:", e, flush=True)

print("[ubuntu] done", flush=True)

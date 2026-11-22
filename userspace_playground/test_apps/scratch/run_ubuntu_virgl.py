#!/usr/bin/env python3
"""Boot Ubuntu 24.04 live ISO under the same virgl device as the DragOS boots
and capture the desktop at intervals, to test whether a mainstream distro
shows the 40-px column shear with virgl enabled (host-side reference test)."""
import subprocess, time, os, json, socket
from PIL import Image
import numpy as np

root = "/home/jyash8/Projects/drag_os"
os.chdir(root)

sock = "/tmp/ubuntu-qmp.sock"
if os.path.exists(sock):
    os.remove(sock)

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
    "-cdrom", "ubuntu-24.04.5.1-desktop-amd64.iso",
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

env = os.environ.copy()
if "LD_PRELOAD" in env:
    del env["LD_PRELOAD"]

print("Starting Ubuntu live (virgl) ...")
proc = subprocess.Popen(cmd, env=env)
print("QEMU PID", proc.pid)

def grab(tag):
    try:
        res = subprocess.run(["hyprctl", "clients", "-j"], capture_output=True, text=True, check=True)
        clients = json.loads(res.stdout)
        geom = None
        for c in clients:
            if c.get("class", "").lower() == "qemu" and c.get("pid") == proc.pid:
                geom = (c["at"][0], c["at"][1], c["size"][0], c["size"][1])
                break
        if geom:
            gx, gy, gw, gh = geom
            subprocess.run(["grim", "-g", f"{gx},{gy} {gw}x{gh}", f"/tmp/verify_shots/ubuntu_{tag}.png"], check=False)
            print(f"grab {tag} ok")
            return True
    except Exception as e:
        print(f"grab {tag} failed:", e)
    return False

os.makedirs("/tmp/verify_shots", exist_ok=True)

# GNOME live boot takes a while; capture at intervals up to ~5 min
for wait, tag in ((90, "b90"), (60, "b150"), (60, "b210"), (90, "b300")):
    time.sleep(wait)
    grab(tag)

# analysis: autocorr on the latest capture
last = "/tmp/verify_shots/ubuntu_b300.png"
try:
    im = np.asarray(Image.open(last).convert("L"), dtype=np.float32)
    print("last size", im.shape)
    h, w = im.shape
    band = im[int(h*0.35):int(h*0.85), :]
    c = band - band.mean()
    f = np.fft.rfft(c, axis=1)
    ac = np.fft.irfft((f*np.conj(f)).real, axis=1).real
    prof = ac.mean(axis=0); prof /= prof[0]
    peaks = [(i, prof[i]) for i in range(2, 120) if prof[i] > prof[i-1] and prof[i] >= prof[i+1]]
    peaks.sort(key=lambda p: -p[1])
    print("top autocorr H-peaks (win px):", [(i, round(float(v), 3)) for i, v in peaks[:8]])
except Exception as e:
    print("analysis failed:", e)

print("Terminating QEMU", proc.pid)
proc.terminate()
try:
    proc.wait(timeout=8)
except subprocess.TimeoutExpired:
    proc.kill()

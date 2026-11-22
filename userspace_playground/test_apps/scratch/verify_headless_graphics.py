import subprocess
import time
import os
import signal
from PIL import Image
import numpy as np

env = os.environ.copy()
env["DISPLAY"] = ":0"
env["WAYLAND_DISPLAY"] = "wayland-1"
env["LD_PRELOAD"] = "/home/jyash8/Projects/drag_os/scratch/libtrace_creates6.so"

# Safety: record running qemu pids before start
res = subprocess.run("pgrep -f 'qemu-system-x86_64'", shell=True, capture_output=True, text=True)
pids_before = set(res.stdout.split())

if os.path.exists("uefi_debug.log"):
    os.remove("uefi_debug.log")

if os.path.exists("esp/efi/boot/test_mode"):
    os.remove("esp/efi/boot/test_mode")
subprocess.run(["debugfs", "-w", "-R", "rm /test_mode", "disk.img"], check=False)

cmd = [
    "qemu-system-x86_64",
    "-enable-kvm",
    "-smp", "2",
    "-m", "4G",
    "-audiodev", "none,id=snd0",
    "-machine", "pc,pcspk-audiodev=snd0,i8042=off",
    "-device", "AC97,audiodev=snd0",
    "-netdev", "user,id=n0,hostfwd=tcp::8080-:80,hostfwd=tcp::2222-:22",
    "-device", "virtio-net-pci,netdev=n0",
    "-drive", "if=pflash,format=raw,readonly=on,file=OVMF_CODE.fd",
    "-drive", "if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd",
    "-drive", "format=raw,file=fat:rw:esp",
    "-drive", "file=disk.img,format=raw,if=none,id=vd0",
    "-device", "virtio-blk-pci,drive=vd0",
    "-device", "edu",
    "-debugcon", "file:uefi_debug.log",
    "-global", "isa-debugcon.iobase=0x402",
    "-serial", "file:/tmp/dragos_serial.log",
    "-device", "virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M",
    "-display", "gtk,gl=on",
    "-device", "qemu-xhci",
    "-device", "usb-kbd",
    "-device", "usb-tablet",
    "-device", "usb-mouse",
    "-no-reboot",
]

print("Launching QEMU...")
proc = subprocess.Popen(cmd, env=env)
my_pid = proc.pid
print(f"Started QEMU with PID {my_pid}")

start_time = time.time()
flipping = False
while time.time() - start_time < 90:
    if os.path.exists("uefi_debug.log"):
        with open("uefi_debug.log", "r", errors="ignore") as f:
            content = f.read()
            if "[wallpaper] Loading wallpaper" in content or "[diag] exec#6" in content:
                print(f"Flips detected after {time.time() - start_time:.1f}s!")
                flipping = True
                break
    time.sleep(1)

if not flipping:
    print("Warning: Flips not detected after 35s, waiting 10s more...")
    time.sleep(15)

time.sleep(3)

# Find QEMU window
import json
qemu_geom = None
try:
    res = subprocess.run(["hyprctl", "clients", "-j"], capture_output=True, text=True, check=True)
    clients = json.loads(res.stdout)
    for c in clients:
        if c.get("class", "").lower() == "qemu" and c.get("pid") == my_pid:
            at = c["at"]
            size = c["size"]
            qemu_geom = (at[0], at[1], size[0], size[1])
            print(f"Found QEMU window at: {qemu_geom}")
            subprocess.run(["hyprctl", "dispatch", "focuswindow", f"pid:{my_pid}"], check=False)
            break
except Exception as e:
    print(f"Failed to query hyprctl: {e}")

print("Capturing burst shots...")
os.makedirs("/tmp/verify_shots", exist_ok=True)
burst_files = []
for i in range(10):
    p = f"/tmp/verify_shots/shot_{i:02d}.png"
    if qemu_geom:
        gx, gy, gw, gh = qemu_geom
        subprocess.run(["grim", "-g", f"{gx},{gy} {gw}x{gh}", p], env=env, check=False)
    else:
        subprocess.run(["grim", p], env=env, check=False)
    burst_files.append(p)
    time.sleep(0.4)

print("Stopping our QEMU process...")
proc.terminate()
try:
    proc.wait(timeout=5)
except subprocess.TimeoutExpired:
    proc.kill()

print("\n--- Image Analysis Results ---")
for i, p in enumerate(burst_files):
    if not os.path.exists(p):
        print(f"Shot {i}: file not found")
        continue
    img = Image.open(p)
    arr = np.array(img)
    h, w = arr.shape[:2]
    mid = arr[min(100, h//4):max(h-50, 3*h//4), min(50, w//4):max(w-50, 3*w//4), :3]
    mean_val = np.mean(mid)
    non_zero = np.count_nonzero(mid > 5)
    total_pix = mid.shape[0] * mid.shape[1] * mid.shape[2]
    pct_nonzero = (non_zero / total_pix) * 100
    print(f"Shot {i:02d} ({p}): size={w}x{h}, mean_lum={mean_val:.2f}, nonzero={pct_nonzero:.1f}%")

print("\nFinished verification.")

import subprocess
import time
import os
import signal
import json
from PIL import Image
import numpy as np

os.chdir("/home/jyash8/Projects/drag_os")

env = os.environ.copy()
env["DISPLAY"] = ":0"
env["WAYLAND_DISPLAY"] = "wayland-1"

# Clean test mode
if os.path.exists("uefi_debug.log"):
    os.remove("uefi_debug.log")
if os.path.exists("esp/efi/boot/test_mode"):
    os.remove("esp/efi/boot/test_mode")
subprocess.run(["debugfs", "-w", "-R", "rm /test_mode", "disk.img"], check=False)

# Ensure virgl flag exists
os.makedirs("esp/efi/boot", exist_ok=True)
with open("esp/efi/boot/virgl", "w") as f:
    f.write("")

cmd = [
    "qemu-system-x86_64",
    "-enable-kvm",
    "-cpu", "host",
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
    "-device", "virtio-vga-gl,edid=on,xres=1280,yres=800,venus=true,blob=true,hostmem=256M",
    "-display", "gtk,gl=on",
    "-device", "qemu-xhci",
    "-device", "usb-kbd",
    "-device", "usb-tablet",
    "-device", "usb-mouse",
    "-no-reboot",
]

print("Launching QEMU for DragOS verification...")
proc = subprocess.Popen(cmd, env=env)
my_pid = proc.pid
print(f"QEMU started with PID {my_pid}")

start_time = time.time()
booted = False
while time.time() - start_time < 60:
    if os.path.exists("uefi_debug.log"):
        with open("uefi_debug.log", "r", errors="ignore") as f:
            content = f.read()
            if "mywima" in content or "Active rendering frame" in content or "[wallpaper]" in content:
                print(f"Compositor activity detected after {time.time() - start_time:.1f}s")
                booted = True
                break
    time.sleep(1)

if not booted:
    print("Waiting 10s more for boot...")
    time.sleep(10)
else:
    # Give it another 5 seconds for windows/foot to render
    time.sleep(6)

# Locate QEMU window via hyprctl
qemu_geom = None
try:
    res = subprocess.run(["hyprctl", "clients", "-j"], capture_output=True, text=True, check=True)
    clients = json.loads(res.stdout)
    for c in clients:
        if c.get("pid") == my_pid or "qemu" in c.get("class", "").lower():
            at = c["at"]
            size = c["size"]
            qemu_geom = (at[0], at[1], size[0], size[1])
            print(f"Found QEMU window at: {qemu_geom} (class: {c.get('class')})")
            subprocess.run(["hyprctl", "dispatch", "focuswindow", f"pid:{c.get('pid')}"], check=False)
            break
except Exception as e:
    print(f"Could not query hyprctl: {e}")

out_dir = "/home/jyash8/Projects/mywima/screenshots"
os.makedirs(out_dir, exist_ok=True)

shots = []
for i in range(3):
    shot_path = os.path.join(out_dir, f"qemu_dragos_{i}.png")
    if qemu_geom:
        gx, gy, gw, gh = qemu_geom
        subprocess.run(["grim", "-g", f"{gx},{gy} {gw}x{gh}", shot_path], env=env, check=False)
    else:
        subprocess.run(["grim", shot_path], env=env, check=False)
    shots.append(shot_path)
    time.sleep(1)

print("Terminating QEMU...")
proc.terminate()
try:
    proc.wait(timeout=5)
except subprocess.TimeoutExpired:
    proc.kill()

for s in shots:
    if os.path.exists(s):
        sz = os.path.getsize(s)
        img = Image.open(s)
        print(f"Captured: {s} | {img.size[0]}x{img.size[1]} | {sz} bytes")
    else:
        print(f"Failed to capture: {s}")

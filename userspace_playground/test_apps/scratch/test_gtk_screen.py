import subprocess
import time
import os
from PIL import Image

env = os.environ.copy()
env["DISPLAY"] = ":0"
env["WAYLAND_DISPLAY"] = "wayland-1"

# Kill any leftover qemu
subprocess.run("for p in $(pgrep -f 'qemu-sys[t]em'); do kill -9 $p; done", shell=True, check=False)

if os.path.exists("uefi_debug.log"):
    os.remove("uefi_debug.log")

# Make sure test_mode is clean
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
    "-serial", "mon:stdio",
    "-device", "virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M",
    "-display", "gtk,gl=on",
    "-device", "qemu-xhci",
    "-device", "usb-kbd",
    "-device", "usb-tablet",
    "-device", "usb-mouse",
    "-no-reboot",
]

print("Launching QEMU with GTK display...")
proc = subprocess.Popen(cmd, env=env)

print("Waiting 23s for mywima to boot and render...")
time.sleep(23)

print("Taking burst of screenshots...")
for i in range(10):
    subprocess.run(["grim", f"/tmp/shot_{i}.png"], env=env, check=False)
    time.sleep(0.2)

proc.terminate()
try:
    proc.wait(timeout=5)
except subprocess.TimeoutExpired:
    proc.kill()

print("Analyzing screenshots...")
for i in range(10):
    p = f"/tmp/shot_{i}.png"
    if os.path.exists(p):
        img = Image.open(p)
        crop = img.crop((100, 100, 900, 600))
        extrema = crop.convert("L").getextrema()
        colors = crop.getcolors(maxcolors=1000000)
        non_zero = sum(count for count, col in colors if col != (0, 0, 0, 255) and col != (0, 0, 0))
        print(f"Shot {i}: extrema={extrema} non_zero_pixels={non_zero}")
        if non_zero > 0:
            crop.save(f"/tmp/shot_{i}_crop.png")
            # Also crop status bar
            top_bar = img.crop((0, 750, 1280, 800))
            top_bar.save(f"/tmp/shot_{i}_statusbar.png")
            # And wallpaper section
            wall_section = img.crop((200, 200, 600, 400))
            wall_section.save(f"/tmp/shot_{i}_wall.png")

print("Done.")

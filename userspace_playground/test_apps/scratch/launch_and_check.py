import subprocess
import time
import os

# Clean test_mode and old logs
if os.path.exists("uefi_debug.log"):
    os.remove("uefi_debug.log")
subprocess.run(["debugfs", "-w", "-R", "rm /test_mode", "disk.img"], check=False)
if os.path.exists("esp/efi/boot/test_mode"):
    os.remove("esp/efi/boot/test_mode")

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

# Launch without ANY LD_PRELOAD
env = os.environ.copy()
env.pop("LD_PRELOAD", None)

print("Launching QEMU without LD_PRELOAD...")
proc = subprocess.Popen(cmd, env=env)
pid = proc.pid
print(f"Started QEMU PID={pid}")

try:
    for i in range(20):
        time.sleep(1)
        if os.path.exists("uefi_debug.log"):
            with open("uefi_debug.log", "r", errors="ignore") as f:
                content = f.read()
            if "primary_plane_update ok=true" in content:
                print(f"Compositor atomic updates active at t={i}s!")
                break
    time.sleep(4)
finally:
    print(f"Terminating QEMU PID={pid}")
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()

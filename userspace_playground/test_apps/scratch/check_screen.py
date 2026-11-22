import subprocess
import time
import os

res = subprocess.run("pgrep -f 'qemu-system-x86_64'", shell=True, capture_output=True, text=True)
pids_before = set(res.stdout.split())

if os.path.exists("uefi_debug.log"):
    os.remove("uefi_debug.log")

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

env = os.environ.copy()
env["LD_PRELOAD"] = "/home/jyash8/Projects/drag_os/scratch/libtrace_virgl.so"
proc = subprocess.Popen(cmd, env=env, stderr=subprocess.PIPE)
print(f"Started QEMU PID={proc.pid}")

for i in range(50):
    time.sleep(1)
    if os.path.exists("uefi_debug.log"):
        with open("uefi_debug.log", "r", errors="ignore") as f:
            lines = f.readlines()
        print(f"t={i}s: uefi_debug.log has {len(lines)} lines")
        if len(lines) > 2000:
            break

proc.terminate()
try:
    proc.wait(timeout=5)
except:
    proc.kill()
err = proc.stderr.read().decode("utf-8", errors="ignore")
with open("/tmp/qemu_err.log", "w") as ef:
    ef.write(err)
print("Wrote stderr length:", len(err))
print("QEMU stopped.")

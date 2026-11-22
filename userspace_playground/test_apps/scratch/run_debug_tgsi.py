#!/usr/bin/env python3
"""Boot one guest with VREND_DEBUG=tgsi and capture vrend shader dumps from qemu stderr.

usage: run_debug_tgsi.py [dragos|ubuntu] <out_stderr_file>
No tracer, no grabs: purely to collect host-side TGSI/GLSL compile logs.
"""
import subprocess, time, os, sys

which = sys.argv[1] if len(sys.argv) > 1 else "dragos"
out_err = sys.argv[2] if len(sys.argv) > 2 else "/tmp/qemu_tgsi.log"

root = "/home/jyash8/Projects/drag_os"
os.chdir(root)

base = [
    "qemu-system-x86_64",
    "-enable-kvm",
    "-smp", "2",
    "-m", "4G",
    "-audiodev", "none,id=snd0",
    "-machine", "pc,pcspk-audiodev=snd0,i8042=off",
    "-device", "AC97,audiodev=snd0",
    "-netdev", "user,id=n0",
    "-device", "virtio-net-pci,netdev=n0",
    "-device", "virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M",
    "-display", "gtk,gl=on",
    "-debugcon", "file:uefi_debug.log",
    "-global", "isa-debugcon.iobase=0x402",
    "-device", "qemu-xhci",
    "-device", "usb-kbd",
    "-device", "usb-tablet",
    "-device", "usb-mouse",
    "-no-reboot",
]

ready_marker = "exec#15"
extra_wait = 15

if which == "dragos":
    if os.path.exists("uefi_debug.log"):
        os.remove("uefi_debug.log")
    if os.path.exists("esp/efi/boot/test_mode"):
        os.remove("esp/efi/boot/test_mode")
    subprocess.run(["debugfs", "-w", "-R", "rm /test_mode", "disk.img"], check=False)
    cmd = base + [
        "-drive", "if=pflash,format=raw,readonly=on,file=OVMF_CODE.fd",
        "-drive", "if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd",
        "-drive", "format=raw,file=fat:rw:esp",
        "-drive", "format=raw,file=disk.img,if=none,id=vd0",
        "-device", "virtio-blk-pci,drive=vd0",
        "-device", "edu",
    ]
else:
    cmd = base + [
        "-drive", "if=pflash,format=raw,readonly=on,file=OVMF_CODE.fd",
        "-drive", "if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd",
        "-cdrom", "ubuntu-24.04.5.1-desktop-amd64.iso",
        "-boot", "d",
        "-drive", "file=fat:rw:scratch/ubuntu_shared,format=raw",
    ]

# VREND debug flags: dump every compiled shader (TGSI disassembly pre-GLSL)
env = os.environ.copy()
env["VREND_DEBUG"] = "tgsi,verbose"

errf = open(out_err, "wb")
proc = subprocess.Popen(cmd, env=env, stderr=errf, stdout=errf)
print("QEMU PID", proc.pid, flush=True)

start = time.time()
ready = False
deadline = 420 if which == "dragos" else 540
while time.time() - start < deadline:
    time.sleep(2)
    if which == "dragos":
        try:
            with open("uefi_debug.log", "r", errors="ignore") as f:
                if ready_marker in f.read():
                    ready = True
                    break
        except FileNotFoundError:
            pass
    else:
        # ubuntu: heuristic - wait for stderr growth to slow + fixed floor
        pass
if not ready:
    print(f"ready-marker never seen; waited full {deadline}s")
time.sleep(extra_wait)
errf.flush()

print("Terminating QEMU", proc.pid)
proc.terminate()
try:
    proc.wait(timeout=5)
except subprocess.TimeoutExpired:
    proc.kill()
errf.close()
print("done, stderr bytes:", os.path.getsize(out_err))

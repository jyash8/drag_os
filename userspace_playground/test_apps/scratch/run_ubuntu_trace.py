#!/usr/bin/env python3
"""Ubuntu live ISO boot with LD_PRELOAD tracer to capture virgin wire FS.
Captures the first ~200 submits' command streams for comparison with the
DragOS kernel streams under the identical QEMU/virgl device.
"""
import subprocess, time, os, sys

root = "/home/jyash8/Projects/drag_os"
os.chdir(root)

out_err = sys.argv[1] if len(sys.argv) > 1 else "/tmp/qemu_ubuntu_trace.log"
# Ubuntu live boots slowly; wait for QEMU's own GPU init then allow a settle time
settle_wait = int(sys.argv[2]) if len(sys.argv) > 2 else 240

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
    "-device", "virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M",
    "-display", "gtk,gl=on",
    "-device", "qemu-xhci",
    "-device", "usb-kbd",
    "-device", "usb-tablet",
    "-device", "usb-mouse",
    "-no-reboot",
    "-drive", "if=pflash,format=raw,readonly=on,file=OVMF_CODE.fd",
    "-drive", "if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd",
    "-cdrom", "ubuntu-24.04.5.1-desktop-amd64.iso",
    "-boot", "d",
]

env = os.environ.copy()
env["LD_PRELOAD"] = f"{root}/scratch/libtrace_virgl2.so"
env["TRACE_VIRGL2_OUT"] = "/tmp/trace_virgl2.log"

for f in ("/tmp/trace_full_dump.log", "/tmp/trace_virgl2.log"):
    if os.path.exists(f):
        os.remove(f)

print(f"Starting Ubuntu live with tracer -> {out_err}")
errf = open(out_err, "wb")
proc = subprocess.Popen(cmd, env=env, stdout=errf, stderr=errf)
print("QEMU PID", proc.pid, flush=True)

time.sleep(settle_wait)

print("Terminating QEMU", proc.pid, flush=True)
proc.terminate()
try:
    proc.wait(timeout=5)
except subprocess.TimeoutExpired:
    proc.kill()
errf.close()
print("done")

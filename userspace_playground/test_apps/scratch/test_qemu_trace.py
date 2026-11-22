import subprocess
import time
import os

env = os.environ.copy()
env["DISPLAY"] = ":0"
env["WAYLAND_DISPLAY"] = "wayland-1"
env["VIRGL_DEBUG"] = "all"
env["VIRGL_LOG_LEVEL"] = "debug"
env["LD_PRELOAD"] = "/home/jyash8/Projects/drag_os/scratch/libtrace_scanout.so"

# Kill any leftover qemu
subprocess.run("for p in $(pgrep -f 'qemu-sys[t]em'); do kill -9 $p; done", shell=True, check=False)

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
    "-serial", "mon:stdio",
    "-device", "virtio-vga-gl,xres=1280,yres=800",
    "-display", "gtk,gl=on",
    "-device", "qemu-xhci",
    "-device", "usb-kbd",
    "-device", "usb-tablet",
    "-device", "usb-mouse",
    "-trace", "virtio_gpu_cmd_set_scanout",
    "-trace", "virtio_gpu_cmd_res_flush",
    "-no-reboot",
]

print("Launching QEMU with virtio-gpu traces and VIRGL_DEBUG...")
with open("/tmp/qemu_trace.log", "w") as log_f:
    proc = subprocess.Popen(cmd, env=env, stdout=log_f, stderr=subprocess.STDOUT)
    time.sleep(32)
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()

print("QEMU finished. Trace output saved to /tmp/qemu_trace.log")

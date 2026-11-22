import socket
import json
import time
import subprocess
import os

# Remove test_mode so it boots mywima
if os.path.exists("esp/efi/boot/test_mode"):
    os.remove("esp/efi/boot/test_mode")

# Launch QEMU via tools crate or directly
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
    "-serial", "stdio",
    "-device", "virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M",
    "-display", "egl-headless,gl=on",
    "-qmp", "unix:/tmp/dragos-qmp.sock,server,nowait",
    "-device", "qemu-xhci",
    "-device", "usb-kbd",
    "-device", "usb-tablet",
    "-no-reboot",
]

proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

print("Waiting for boot and mywima...")
time.sleep(25)

# Connect to QMP
try:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect("/tmp/dragos-qmp.sock")
    f = s.makefile('rw')
    # Read greeting
    greeting = f.readline()
    print("QMP greeting:", greeting.strip())
    # qmp_capabilities
    f.write('{"execute": "qmp_capabilities"}\n')
    f.flush()
    resp = f.readline()
    print("QMP caps:", resp.strip())
    
    # Screendump
    f.write('{"execute": "screendump", "arguments": {"filename": "/tmp/dragos_screen.ppm"}}\n')
    f.flush()
    resp = f.readline()
    print("QMP screendump:", resp.strip())
    s.close()
except Exception as e:
    print("QMP failed:", e)

proc.terminate()
try:
    proc.wait(timeout=3)
except subprocess.TimeoutExpired:
    proc.kill()

if os.path.exists("/tmp/dragos_screen.ppm"):
    sz = os.path.getsize("/tmp/dragos_screen.ppm")
    print(f"Screendump size: {sz} bytes")
    subprocess.run(["ffmpeg", "-y", "-i", "/tmp/dragos_screen.ppm", "/tmp/dragos_screen.png"], check=False)
    print("Saved /tmp/dragos_screen.png")
else:
    print("No screendump file created")

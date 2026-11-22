#!/usr/bin/env python3
"""Boot DragOS guest once with the LD_PRELOAD'd host tracer and capture:
 - QMP screendump -> /tmp/dragos_screen.ppm
 - host-side trace -> $TRACE_VIRGL2_OUT (default /tmp/trace_virgl2.log)
 - qemu stderr -> /tmp/qemu_err2.log
"""
import subprocess, time, os, sys
import itertools

root = "/home/jyash8/Projects/drag_os"
os.chdir(root)

traced = "--traced" in sys.argv

# safety: no preexisting qemu pgrep conflict
res = subprocess.run("pgrep -f 'qemu-system-x86_64'", shell=True, capture_output=True, text=True)
pids_before = set(res.stdout.split())

if os.path.exists("uefi_debug.log"):
    os.remove("uefi_debug.log")
if os.path.exists("esp/efi/boot/test_mode"):
    os.remove("esp/efi/boot/test_mode")
subprocess.run(["debugfs", "-w", "-R", "rm /test_mode", "disk.img"], check=False)
if os.path.exists("/tmp/dragos-qmp.sock"):
    os.remove("/tmp/dragos-qmp.sock")

tracefile = "/tmp/trace_virgl2.log"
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
    "-qmp", "unix:/tmp/dragos-qmp.sock,server,nowait",
    "-device", "qemu-xhci",
    "-device", "usb-kbd",
    "-device", "usb-tablet",
    "-device", "usb-mouse",
    "-no-reboot",
]

env = os.environ.copy()
if traced:
    env["LD_PRELOAD"] = "/home/jyash8/Projects/drag_os/scratch/libtrace_virgl2.so"
    env["TRACE_VIRGL2_OUT"] = tracefile
    env["TRACE_FULLDUMP_OUT"] = "/tmp/trace_fulldump_dragos.log"
    if os.path.exists(tracefile):
        os.remove(tracefile)
else:
    if "LD_PRELOAD" in env:
        del env["LD_PRELOAD"]

def grab(tag):
    try:
        res = subprocess.run(["hyprctl", "clients", "-j"], capture_output=True, text=True, check=True)
        import json as _json
        clients = _json.loads(res.stdout)
        geom = None
        for c in clients:
            if c.get("class", "").lower() == "qemu" and c.get("pid") == proc.pid:
                geom = (c["at"][0], c["at"][1], c["size"][0], c["size"][1])
                break
        if geom:
            gx, gy, gw, gh = geom
            subprocess.run(["grim", "-g", f"{gx},{gy} {gw}x{gh}", f"/tmp/verify_shots/live_{tag}.png"], env=env, check=False)
            print(f"grab {tag} ok")
    except Exception as e:
        print(f"grab {tag} failed:", e)

print("Starting QEMU traced=%s ..." % traced)
proc = subprocess.Popen(cmd, env=env, stderr=subprocess.PIPE)
print("QEMU PID", proc.pid)

# wait until compositor rendering detected in debugcon log
start_time = time.time()
compositor_ready = False
for i in range(50):
    time.sleep(1)
    if os.path.exists("uefi_debug.log"):
        with open("uefi_debug.log", "r", errors="ignore") as f:
            content = f.read()
        if "exec#15" in content or "[flip] #2" in content:
            print(f"Compositor rendering detected after {time.time() - start_time:.1f}s")
            compositor_ready = True
            break
if not compositor_ready:
    print("Waiting extra 20s for rendering...")
    time.sleep(20)

# give the wallpaper decode + compositor settle time, then take spaced captures
for wait_s, tag in ((25, "t25"), (15, "t40"), (20, "t60")):
    time.sleep(wait_s)
    grab(tag)

# QMP screendump
try:
    import socket, json
    qmp_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    qmp_sock.connect("/tmp/dragos-qmp.sock")
    qmp_sock.recv(4096)
    qmp_sock.sendall(json.dumps({"execute": "qmp_capabilities"}).encode() + b"\n")
    qmp_sock.recv(4096)
    qmp_sock.sendall(json.dumps({"execute": "screendump", "arguments": {"filename": "/tmp/dragos_screen.ppm"}}).encode() + b"\n")
    res = qmp_sock.recv(4096)
    print("QMP screendump response:", res.decode('utf-8', errors='ignore'))
    qmp_sock.close()
except Exception as e:
    print("QMP screendump failed:", e)
time.sleep(1)

os.makedirs("/tmp/verify_shots", exist_ok=True)



print("Terminating QEMU", proc.pid)
proc.terminate()
try:
    proc.wait(timeout=5)
except subprocess.TimeoutExpired:
    proc.kill()
err = proc.stderr.read().decode("utf-8", errors="ignore")
with open("/tmp/qemu_err2.log", "w") as ef:
    ef.write(err)
print("qemu stderr len", len(err))

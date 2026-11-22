import subprocess
import time
import os
import socket
import json
from PIL import Image
import numpy as np

# Safety: record running qemu pids before start
res = subprocess.run("pgrep -f 'qemu-system-x86_64'", shell=True, capture_output=True, text=True)
pids_before = set(res.stdout.split())

if os.path.exists("uefi_debug.log"):
    os.remove("uefi_debug.log")

if os.path.exists("esp/efi/boot/test_mode"):
    os.remove("esp/efi/boot/test_mode")
subprocess.run(["debugfs", "-w", "-R", "rm /test_mode", "disk.img"], check=False)

if os.path.exists("/tmp/dragos-qmp.sock"):
    os.remove("/tmp/dragos-qmp.sock")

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
# Do not inject broken trace hooks that crash virgl
if "LD_PRELOAD" in env:
    del env["LD_PRELOAD"]

print("Starting QEMU...")


proc = subprocess.Popen(cmd, env=env, stderr=subprocess.PIPE)

my_pid = proc.pid
print(f"Started QEMU PID={my_pid}")

start_time = time.time()
compositor_ready = False
for i in range(50):
    time.sleep(1)
    if os.path.exists("uefi_debug.log"):
        with open("uefi_debug.log", "r", errors="ignore") as f:
            content = f.read()
        if "exec#15" in content or "[flip] #2" in content:
            print(f"Compositor rendering detected after {time.time() - start_time:.1f}s!")
            compositor_ready = True
            break
        if i % 5 == 0 and len(content.splitlines()) > 100:
            print(f"t={i}s: {len(content.splitlines())} lines in log")

if not compositor_ready:
    print("Waiting 10 more seconds for rendering...")
    time.sleep(10)

time.sleep(5)

# Capture via grim while QEMU is still active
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
            # focuswindow omitted
            break
    # Capture directly from QEMU via QMP screendump!
    try:
        qmp_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        qmp_sock.connect("/tmp/dragos-qmp.sock")
        # Read greeting
        qmp_sock.recv(4096)
        # Enable capabilities
        qmp_sock.sendall(json.dumps({"execute": "qmp_capabilities"}).encode() + b"\n")
        qmp_sock.recv(4096)
        # Issue screendump
        qmp_sock.sendall(json.dumps({"execute": "screendump", "arguments": {"filename": "/tmp/dragos_screen.ppm"}}).encode() + b"\n")
        res = qmp_sock.recv(4096)
        print("QMP screendump response:", res.decode('utf-8', errors='ignore'))
        qmp_sock.close()
    except Exception as e:
        print("QMP screendump failed:", e)
    time.sleep(1)
except Exception as e:
    print(f"Failed to query hyprctl: {e}")


# Capture shots
os.makedirs("/tmp/verify_shots", exist_ok=True)
shot_path = "/tmp/verify_shots/captured_qemu.png"
if qemu_geom:
    gx, gy, gw, gh = qemu_geom
    subprocess.run(["grim", "-g", f"{gx},{gy} {gw}x{gh}", shot_path], env=env, check=False)
else:
    subprocess.run(["grim", shot_path], env=env, check=False)
print("Saved shot to", shot_path)




# Stop our QEMU process safely
print("Terminating QEMU PID", my_pid)
proc.terminate()
try:
    proc.wait(timeout=5)
except subprocess.TimeoutExpired:
    proc.kill()

err = proc.stderr.read().decode("utf-8", errors="ignore")
with open("/tmp/qemu_err.log", "w") as ef:
    ef.write(err)
print("Saved stderr to /tmp/qemu_err.log, length:", len(err))

if os.path.exists(shot_path):
    img = Image.open(shot_path)
    arr = np.array(img)
    print("Screenshot size:", arr.shape)
    
    # Check middle area for wallpaper
    h, w = arr.shape[:2]
    wall_crop = arr[int(h*0.3):int(h*0.7), int(w*0.2):int(w*0.8), :3]
    crop_path = "/tmp/verify_shots/captured_crop.png"
    Image.fromarray(wall_crop).save(crop_path)
    print("Saved crop to", crop_path)
    
    # Autocorrelation of row to detect periodic shear
    row = wall_crop[wall_crop.shape[0]//2, :, 0].astype(float)
    ac = [np.corrcoef(row[:-k], row[k:])[0, 1] for k in range(1, 80)]
    peaks = [(k, round(float(ac[k-1]), 3)) for k in range(2, 78) if ac[k-1] > ac[k-2] and ac[k-1] > ac[k] and ac[k-1] > 0.35]
    print("Autocorrelation peaks in wallpaper:", peaks)
else:
    print("No screenshot was produced!")

if os.path.exists("/tmp/dragos_screen.ppm"):
    subprocess.run(["ffmpeg", "-y", "-i", "/tmp/dragos_screen.ppm", "/tmp/dragos_screen.png"], check=False)
    print("Converted to /tmp/dragos_screen.png")
    
    img = Image.open("/tmp/dragos_screen.png")
    arr = np.array(img)
    print("Screenshot size:", arr.shape)
    
    # Check middle area for wallpaper
    h, w = arr.shape[:2]
    wall_crop = arr[int(h*0.3):int(h*0.7), int(w*0.2):int(w*0.8), :3]
    Image.fromarray(wall_crop).save("/tmp/dragos_wall_crop.png")
    
    # Autocorrelation of row to detect periodic shear
    row = wall_crop[wall_crop.shape[0]//2, :, 0].astype(float)
    ac = [np.corrcoef(row[:-k], row[k:])[0, 1] for k in range(1, 80)]
    peaks = [(k, ac[k-1]) for k in range(2, 78) if ac[k-1] > ac[k-2] and ac[k-1] > ac[k] and ac[k-1] > 0.35]
    print("Autocorrelation peaks in wallpaper:", peaks)
else:
    print("No /tmp/dragos_screen.ppm was produced!")

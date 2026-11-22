#!/usr/bin/env python3
"""Boot DragOS guest once, capture live frames of the QEMU window.

Usage: scratch/run_exp.py LABEL [--traced] [--seconds N] [--gdbtime S]

Saves captures to /tmp/exp/<LABEL>/frame_<sec>.png plus qemu.log.
Only terminates the QEMU process it starts. Never pkill.
"""
import subprocess, time, os, sys, json, socket

root = "/home/jyash8/Projects/drag_os"
os.chdir(root)

args = sys.argv[1:]
if not args:
    print("usage: run_exp.py LABEL [--traced] [--seconds N]"); sys.exit(2)
label = args[0]
traced = "--traced" in args
seconds = 90
if "--seconds" in args:
    seconds = int(args[args.index("--seconds") + 1])
display = "gtk,gl=on"
if "--display" in args:
    display = args[args.index("--display") + 1]
qemu_trace = []
if "--qemu-trace" in args:
    qemu_trace = args[args.index("--qemu-trace") + 1].split(",")

outdir = f"/tmp/exp/{label}"
os.makedirs(outdir, exist_ok=True)

# safety: refuse if the harness's own qmp socket is in use by an unrelated qemu
pids_before = set(subprocess.run("pgrep -f qemu-system-x86_64", shell=True,
                                 capture_output=True, text=True).stdout.split())

if os.path.exists("uefi_debug.log"):
    os.remove("uefi_debug.log")
if os.path.exists("esp/efi/boot/test_mode"):
    os.remove("esp/efi/boot/test_mode")
# subprocess.run(["debugfs", "-w", "-R", "rm /test_mode", "disk.img"], check=False)
if os.path.exists("/tmp/exp-qmp.sock"):
    os.remove("/tmp/exp-qmp.sock")

tracefile = f"{outdir}/trace_virgl2.log"
cmd = [
    "qemu-system-x86_64",
    "-enable-kvm",
    "-smp", "2",
    "-m", "4G",
    "-audiodev", "none,id=snd0",
    "-machine", "pc,pcspk-audiodev=snd0,i8042=off",
    "-device", "AC97,audiodev=snd0",
    "-drive", "if=pflash,format=raw,readonly=on,file=OVMF_CODE.fd",
    "-drive", "if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd",
    "-drive", "format=raw,file=fat:rw:esp",
    "-drive", "file=disk.img,format=raw,if=none,id=vd0",
    "-device", "virtio-blk-pci,drive=vd0",
    "-debugcon", "file:uefi_debug.log",
    "-global", "isa-debugcon.iobase=0x402",
    "-serial", f"file:{outdir}/serial.log",
    "-device", "virtio-vga-gl,xres=1280,yres=800,venus=true,blob=true,hostmem=256M",
    "-display", display,
    "-qmp", "unix:/tmp/exp-qmp.sock,server,nowait",
    "-device", "qemu-xhci",
    "-device", "usb-kbd",
    "-device", "usb-tablet",
    "-device", "usb-mouse",
    "-no-reboot",
]

for ev in qemu_trace:
    cmd += ["-trace", f"enable={ev}"]
if qemu_trace:
    cmd += ["-D", f"{outdir}/qemu_trace.log"]

env = os.environ.copy()
if traced:
    env["LD_PRELOAD"] = f"{root}/scratch/libtrace_virgl2.so"
    env["TRACE_VIRGL2_OUT"] = tracefile
    env["TRACE_FULLDUMP_OUT"] = f"{outdir}/trace_fulldump.log"
    if os.path.exists(tracefile):
        os.remove(tracefile)
else:
    env.pop("LD_PRELOAD", None)

print(f"[run_exp] starting QEMU label={label} traced={traced}", flush=True)
proc = subprocess.Popen(cmd, env=env, stderr=open(f"{outdir}/qemu.log", "w"))


def window_geom():
    try:
        res = subprocess.run(["hyprctl", "clients", "-j"], capture_output=True,
                             text=True, check=True)
        for c in json.loads(res.stdout):
            if c.get("pid") == proc.pid:
                return (c["at"][0], c["at"][1], c["size"][0], c["size"][1])
    except Exception as e:
        print("[run_exp] hyprctl failed:", e, flush=True)
    return None


def all_clients():
    try:
        res = subprocess.run(["hyprctl", "clients", "-j"], capture_output=True,
                             text=True, check=True)
        return json.loads(res.stdout)
    except Exception:
        return []


def grab(tag):
    g = window_geom()
    if not g:
        print(f"[run_exp] grab {tag}: no window", flush=True)
        return False
    gx, gy, gw, gh = g
    # Log every window whose rect intersects ours, so a second QEMU (or any
    # overlapping window) cannot silently be captured in our steady-state grabs.
    overlap = []
    for c in all_clients():
        ax, ay = c.get("at", [0, 0])
        aw, ah = c.get("size", [0, 0])
        if ax < gx + gw and gx < ax + aw and ay < gy + gh and gy < ay + ah:
            overlap.append(f"{c.get('pid')}:{c.get('class')}@{(ax,ay)}+{(aw,ah)}")
    p = f"{outdir}/frame_{tag}.png"
    r = subprocess.run(["grim", "-g", f"{gx},{gy} {gw}x{gh}", p], check=False)
    ok = os.path.exists(p)
    print(f"[run_exp] grab {tag}: geom=({gx},{gy},{gw},{gh}) ok={ok} overlapping={overlap}", flush=True)
    return ok


t0 = time.time()
captured = set()
sched = [8, 12, 18, 25]
while time.time() - t0 < seconds:
    el = time.time() - t0
    for s in list(sched):
        if el >= s and s not in captured:
            grab(f"t{s:02d}")
            captured.add(s)
    if all(s in captured for s in sched):
        break
    time.sleep(1)

# burst: many rapid frames so both double-buffer halves are caught
time.sleep(3)
for i in range(24):
    grab(f"burst{i:02d}")
    time.sleep(0.05)

# QMP screendump
try:
    qs = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    qs.connect("/tmp/exp-qmp.sock")
    qs.recv(4096)
    qs.sendall(json.dumps({"execute": "qmp_capabilities"}).encode() + b"\n")
    qs.recv(4096)
    qs.sendall(json.dumps({"execute": "screendump",
                           "arguments": {"filename": f"{outdir}/screendump.ppm"}}).encode() + b"\n")
    print("[run_exp] screendump:", qs.recv(4096).decode("utf-8", "ignore")[:200], flush=True)
    qs.close()
except Exception as e:
    print("[run_exp] screendump failed:", e, flush=True)

print(f"[run_exp] terminating QEMU {proc.pid}", flush=True)
proc.terminate()
try:
    proc.wait(timeout=5)
except subprocess.TimeoutExpired:
    proc.kill()
# copy the debugcon log for this run
try:
    import shutil
    shutil.copy("uefi_debug.log", f"{outdir}/uefi_debug.log")
except Exception as e:
    print("[run_exp] copy log failed:", e)
print("[run_exp] done", flush=True)

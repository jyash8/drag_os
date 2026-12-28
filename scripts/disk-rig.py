#!/usr/bin/env python3
"""Create the disk-discovery test images used by `tools test disk_probe`.

Usage: disk-rig.py <output-dir>

Creates:
  gpt.img    - 64 MiB GPT: p1 FAT16 (UUID CAFE-BABE, PARTUUID 1111...5555),
               p2 ext4 (UUID 12345678-..., PARTUUID 6666...AAAA)
  mbr.img    - 64 MiB MBR with primary FAT + extended/logical ext4/FAT:
               p1 FAT16 (deadbeef-01), p5 ext4 (deadbeef-05), p6 FAT16 (deadbeef-06)
  backup.img - 32 MiB GPT whose primary header is destroyed; one FAT16 p1
               (UUID 0BAD-F00D, PARTUUID 7777...BBBB) reachable via backup GPT.
"""
import os
import struct
import subprocess
import sys

OUT = sys.argv[1] if len(sys.argv) > 1 else ".disk-rig"
os.makedirs(OUT, exist_ok=True)


def run(args):
    subprocess.run(args, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def make_raw(path, size_mb):
    if os.path.exists(path):
        os.unlink(path)
    with open(path, "wb") as f:
        f.truncate(size_mb * 1024 * 1024)


def dd_at(dest, src, sector):
    run([
        "dd", f"if={src}", f"of={dest}", "bs=512", f"seek={sector}",
        "conv=notrunc", "status=none",
    ])


def make_fat(path, size_mb, serial, marker):
    make_raw(path, size_mb)
    run(["mkfs.vfat", "-i", serial, path])
    marker_file = path + ".marker"
    with open(marker_file, "w") as f:
        f.write(marker + "\n")
    run(["mcopy", "-i", path, marker_file, "::/marker.txt"])
    os.unlink(marker_file)


def make_ext4(path, size_mb, uuid, marker):
    make_raw(path, size_mb)
    run(["mkfs.ext4", "-q", "-F", "-O", "^has_journal", "-U", uuid, path])
    marker_file = path + ".marker"
    with open(marker_file, "w") as f:
        f.write(marker + "\n")
    run(["debugfs", "-w", "-R", f"write {marker_file} /marker.txt", path])
    os.unlink(marker_file)


# --- GPT image (primary table) -------------------------------------------
gpt = os.path.join(OUT, "gpt.img")
make_raw(gpt, 64)
script = """label: gpt
label-id: A0A1A2A3-B0B1-C0C1-D0D1-E0E1E2E3E4E5
unit: sectors

start=2048, size=32768, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, uuid=11111111-2222-3333-4444-555555555555, name="rigfat"
start=34816, size=65536, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, uuid=66666666-7777-8888-9999-AAAAAAAAAAAA, name="rigext"
"""
subprocess.run(
    ["sfdisk", gpt], input=script, text=True, check=True,
    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
)
part = os.path.join(OUT, "part.img")
make_fat(part, 16, "CAFEBABE", "GPT-FAT")
dd_at(gpt, part, 2048)
make_ext4(part, 32, "12345678-1234-5678-9abc-def012345678", "GPT-EXT4")
dd_at(gpt, part, 34816)
os.unlink(part)

# --- MBR image with primary + extended/logical partitions ----------------
mbr = os.path.join(OUT, "mbr.img")
make_raw(mbr, 64)


def mbr_entry(buf, index, ptype, start, count):
    off = 446 + index * 16
    buf[off + 4] = ptype
    struct.pack_into("<II", buf, off + 8, start, count)


def write_mbr_struct(path):
    buf = bytearray(512)
    struct.pack_into("<I", buf, 440, 0xDEADBEEF)
    mbr_entry(buf, 0, 0x83, 2048, 8192)        # primary 1: p1
    mbr_entry(buf, 1, 0x05, 10240, 49152)      # extended container
    buf[510] = 0x55
    buf[511] = 0xAA
    with open(path, "r+b") as f:
        f.seek(0)
        f.write(buf)

    ebr1 = bytearray(512)
    mbr_entry(ebr1, 0, 0x83, 2048, 16384)      # logical p5 at 10240+2048
    mbr_entry(ebr1, 1, 0x05, 18432, 16384)     # next EBR at 10240+18432
    ebr1[510] = 0x55
    ebr1[511] = 0xAA
    with open(path, "r+b") as f:
        f.seek(10240 * 512)
        f.write(ebr1)

    ebr2 = bytearray(512)
    mbr_entry(ebr2, 0, 0x83, 2048, 16384)      # logical p6 at 28672+2048
    ebr2[510] = 0x55
    ebr2[511] = 0xAA
    with open(path, "r+b") as f:
        f.seek(28672 * 512)
        f.write(ebr2)


write_mbr_struct(mbr)
make_fat(part, 4, "1234ABCD", "MBR-FAT1")
dd_at(mbr, part, 2048)
make_ext4(part, 8, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "MBR-LOG5")
dd_at(mbr, part, 12288)
make_fat(part, 8, "A1B2C3D4", "MBR-LOG6")
dd_at(mbr, part, 30720)
os.unlink(part)

# --- GPT image with destroyed primary header (backup fallback) -----------
backup = os.path.join(OUT, "backup.img")
make_raw(backup, 32)
script = """label: gpt
label-id: B0B1B2B3-C0C1-D0D1-E0E1-F0F1F2F3F4F5
unit: sectors

start=2048, size=16384, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, uuid=77777777-8888-9999-AAAA-BBBBBBBBBBBB, name="bakfat"
"""
subprocess.run(
    ["sfdisk", backup], input=script, text=True, check=True,
    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
)
make_fat(part, 8, "0BADF00D", "BAK-FAT")
dd_at(backup, part, 2048)
os.unlink(part)
with open(backup, "r+b") as f:
    f.seek(512)
    f.write(b"\0" * 512)

print(f"[disk-rig] images written to {OUT}")

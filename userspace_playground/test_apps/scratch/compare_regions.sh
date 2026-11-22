#!/bin/bash
timeout 6 qemu-system-x86_64 -enable-kvm -cpu host -smp 2 -m 4G \
    -audiodev none,id=snd0 -machine pc,pcspk-audiodev=snd0,i8042=off \
    -drive if=pflash,format=raw,readonly=on,file=OVMF_CODE.fd \
    -drive if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd \
    -drive format=raw,file=fat:rw:esp \
    -device edu \
    -device virtio-vga,xres=1280,yres=800 \
    -display none -serial stdio > /tmp/working_serial.log 2>&1 || true
grep "\[mm\]   region" /tmp/working_serial.log | head -n 30

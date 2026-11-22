#!/bin/bash
set -e
mkdir -p /tmp/dragos-backup
cp esp/efi/boot/bootx64.efi /tmp/dragos-backup/bootx64.saved.efi
cp esp/efi/boot/dragos_bootx64.efi esp/efi/boot/bootx64.efi

echo "Running QEMU with dragos_bootx64.efi and -no-reboot..."
timeout 6 qemu-system-x86_64 -enable-kvm -cpu host -smp 2 -m 4G \
    -audiodev none,id=snd0 -machine pc,pcspk-audiodev=snd0,i8042=off \
    -drive if=pflash,format=raw,readonly=on,file=OVMF_CODE.fd \
    -drive if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd \
    -drive format=raw,file=fat:rw:esp \
    -drive file=disk.img,format=raw,if=none,id=vd0 \
    -device virtio-blk-pci,drive=vd0 \
    -device edu \
    -device virtio-vga,xres=1280,yres=800 \
    -no-reboot -d int,cpu_reset -D /tmp/dragos_reset.log \
    -display none -serial stdio 2>&1 || true

cp /tmp/dragos-backup/bootx64.saved.efi esp/efi/boot/bootx64.efi
echo "Restored original bootx64.efi"

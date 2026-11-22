#!/bin/bash
set -e
mkdir -p /tmp/dragos-backup
cp esp/efi/boot/bootx64.efi /tmp/dragos-backup/bootx64.saved.efi
cp esp/efi/boot/dragos_bootx64.efi esp/efi/boot/bootx64.efi

echo "Running QEMU TCG direct..."
rm -f /tmp/tcg.log
timeout 6 qemu-system-x86_64 -smp 1 -m 4G \
    -audiodev none,id=snd0 -machine pc,pcspk-audiodev=snd0,i8042=off \
    -drive if=pflash,format=raw,readonly=on,file=OVMF_CODE.fd \
    -drive if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd \
    -drive format=raw,file=fat:rw:esp \
    -drive file=disk.img,format=raw,if=none,id=vd0 \
    -device virtio-blk-pci,drive=vd0 \
    -device edu \
    -device virtio-vga,xres=1280,yres=800 \
    -d int,cpu_reset -D /tmp/tcg.log \
    -display none -serial stdio

cp /tmp/dragos-backup/bootx64.saved.efi esp/efi/boot/bootx64.efi
echo "Restored original bootx64.efi"

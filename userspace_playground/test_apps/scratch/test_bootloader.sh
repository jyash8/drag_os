#!/bin/bash
set -e
mkdir -p /tmp/dragos-backup
cp esp/efi/boot/bootx64.efi /tmp/dragos-backup/bootx64.efi.tmp
cp esp/efi/boot/dragos_bootx64.efi esp/efi/boot/bootx64.efi

echo "Running QEMU headless with timeout 10s..."
rm -f uefi_debug.log
# Run QEMU in test mode / headless
timeout 10 qemu-system-x86_64 \
    -enable-kvm -cpu host -smp 2 -m 4G \
    -audiodev none,id=snd0 -machine pc,pcspk-audiodev=snd0,i8042=off \
    -drive if=pflash,format=raw,readonly=on,file=OVMF_CODE.fd \
    -drive if=pflash,format=raw,readonly=on,file=OVMF_VARS.fd \
    -drive format=raw,file=fat:rw:esp \
    -drive file=disk.img,format=raw,if=none,id=vd0 \
    -device virtio-blk-pci,drive=vd0 \
    -device edu \
    -debugcon file:uefi_debug.log \
    -global isa-debugcon.iobase=0x402 \
    -display none \
    -serial stdio || true

# Restore
cp /tmp/dragos-backup/bootx64.efi.tmp esp/efi/boot/bootx64.efi
echo "Restored bootx64.efi."
echo "--- uefi_debug.log (size $(wc -c < uefi_debug.log) bytes) ---"
cat uefi_debug.log
echo "--- end log ---"

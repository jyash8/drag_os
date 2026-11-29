# Dropbear SSH Fix — Todo Status

## Root Causes (confirmed)
1. Dropbear binary NOT packaged in guest image (draginit main.rs:271-296 was dead code)
2. No /etc/shadow (password auth impossible; /etc/passwd had `x` shadow placeholder)
3. OpenSSH sshd-session aborts on this kernel (main.rs:266-269) — can't use OpenSSH
4. authorized_keys WAS present (key auth works IF a daemon runs)

## Changes Made
- [x] `crates/tools/src/build_fs.rs`:
  - Added `stage_dropbear()` — copies dropbear binary to /usr/sbin/dropbear, generates dropbear host keys (RSA/ECDSA/Ed25519) at /etc/dropbear/, ensures authorized_keys present
  - Added `stage_dropbear()` call to `build_fs()`
  - Added /etc/shadow with root password hash (SHA-512, password: "dragos") to `stage_configs()`
  - Removed OpenSSH sshd launch from init.sh (avoids port conflict with dropbear)
- [x] `scripts/build-fs.sh`: Same changes for shell-script build path
- [x] `initrd/dropbear` — prebuilt dropbear server binary (built from dropbear 2026.94 source)
- [x] `initrd/dropbearkey` — prebuilt dropbearkey key generator

## Verification
- [x] `cargo run -p tools -- build-kernel` — PASSED
- [x] `cargo run -p tools -- build-fs` — PASSED
- [x] Staging verified: dropbear binary at usr/sbin/dropbear, host keys at etc/dropbear/, /etc/shadow with root hash, authorized_keys present

## How to use
- Public key auth: `ssh -p 2222 -i .dragos_dev_key root@localhost` (private key at .dragos_dev_key)
- Password auth: `ssh -p 2222 root@localhost` (password: "dragos")

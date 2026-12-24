//! Kernel CSPRNG engine: ChaCha20 with fast key erasure.
//!
//! Moved from the kernel's `arch/x86_64/random.rs` (ARCH SEAM tail). The
//! engine is HAL-free by construction: `random::init` runs *before*
//! `kernel-hal`'s service table is published, so this crate must never touch
//! a HAL service. Entropy that comes from kernel state (the bootloader ASLR
//! seed, the monotonic tick counter, the current CPU id) is gathered by the
//! kernel wrapper and passed to [`seed`]; RDRAND and RDTSC are instructions
//! and stay here.
//!
//! Construction: each [`fill_random`] generates keystream blocks from the
//! current key+counter, then replaces the key with the next keystream
//! block (fast key erasure) — compromise of emitted bytes does not
//! reveal future bytes, and past keys are unrecoverable from state.
//! RDRAND is used only to seed at boot (and as fallback mixing when
//! absent), never emitted directly.

use kernel_sync::spinlock::SpinLock;

struct Rng {
    key: [u32; 8],
    ctr: u64,
}

static RNG: SpinLock<Rng> = SpinLock::new(Rng {
    key: [0; 8],
    ctr: 0,
});

pub fn rdrand_u64() -> Option<u64> {
    let cpuid = crate::cpuid::cpuid(1);
    if (cpuid.ecx & (1 << 30)) == 0 {
        return None;
    }
    let mut val: u64 = 0;
    let mut ok: u8 = 0;
    // SAFETY: RDRAND sets CF=1 iff the value is valid; `setc` captures
    // exactly that flag. On a CPU advertising RDRAND (checked above)
    // the instruction cannot fault.
    unsafe {
        core::arch::asm!(
            "rdrand {0}",
            "setc {1}",
            out(reg) val,
            out(reg_byte) ok,
            options(nomem, nostack)
        );
    }
    if ok != 0 {
        Some(val)
    } else {
        None
    }
}

#[inline(always)]
fn qr(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

fn chacha_block(key: &[u32; 8], ctr: u64) -> [u32; 16] {
    let mut s = [
        0x61707865, 0x3320646e, 0x79622d32, 0x6b206574, key[0], key[1], key[2], key[3], key[4],
        key[5], key[6], key[7], ctr as u32, (ctr >> 32) as u32, 0, 0,
    ];
    let init = s;
    for _ in 0..10 {
        qr(&mut s, 0, 4, 8, 12);
        qr(&mut s, 1, 5, 9, 13);
        qr(&mut s, 2, 6, 10, 14);
        qr(&mut s, 3, 7, 11, 15);
        qr(&mut s, 0, 5, 10, 15);
        qr(&mut s, 1, 6, 11, 12);
        qr(&mut s, 2, 7, 8, 13);
        qr(&mut s, 3, 4, 9, 14);
    }
    for i in 0..16 {
        s[i] = s[i].wrapping_add(init[i]);
    }
    s
}

/// Seed the CSPRNG from boot entropy.
///
/// `ts` is the RDTSC reading at boot (also the initial block counter),
/// `ticks` the monotonic tick count and `cpu_id` the boot CPU. Called once
/// from kernel init (pre-heap safe: the state is a static SpinLock, seeding
/// is pure arithmetic).
pub fn seed(boot_seed: u64, ts: u64, ticks: u64, cpu_id: u32) {
    // Mix every available entropy source into the seed material:
    // RDRAND words (preferred), the bootloader seed, rdtsc, tick and
    // CPU id. On RDRAND-less hosts the mix still varies per boot via
    // rdtsc/boot seed, though with less entropy than hardware RNG.
    let mut material = [0u64; 4];
    for i in 0..4 {
        let mut v = rdrand_u64().unwrap_or(0);
        for _ in 0..8 {
            if v != 0 {
                break;
            }
            v = rdrand_u64().unwrap_or(0);
        }
        material[i] = v;
    }
    material[0] ^= boot_seed;
    material[1] ^= ts ^ boot_seed.rotate_left(17);
    material[2] ^= ticks.wrapping_mul(0x2545F4914F6CDD1D) ^ ts.rotate_left(23);
    material[3] ^= (cpu_id as u64) << 32 ^ boot_seed;

    let mut r = RNG.lock();
    for i in 0..4 {
        r.key[2 * i] = material[i] as u32;
        r.key[2 * i + 1] = (material[i] >> 32) as u32;
    }
    r.ctr = ts;
}

/// Fill `buf` with CSPRNG bytes (fast key erasure per call).
pub fn fill_random(buf: &mut [u8]) {
    let mut r = RNG.lock();
    let mut off = 0;
    while off < buf.len() {
        let block = chacha_block(&r.key, r.ctr);
        r.ctr += 1;
        // SAFETY: [u32; 16] and [u8; 64] have identical size/alignment
        // and [u32] has no invalid bit patterns; this is a byte view of
        // the keystream words (little-endian target).
        let bytes: [u8; 64] = unsafe { core::mem::transmute(block) };
        let n = (buf.len() - off).min(64);
        buf[off..off + n].copy_from_slice(&bytes[..n]);
        off += n;
    }
    // Fast key erasure: replace the key with fresh keystream so the
    // emitted bytes cannot be used to derive future output.
    let k = chacha_block(&r.key, r.ctr);
    r.ctr += 1;
    r.key.copy_from_slice(&k[..8]);
}

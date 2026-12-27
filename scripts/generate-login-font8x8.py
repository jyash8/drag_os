#!/usr/bin/env python3
"""Generate userspace/login/font8x8_basic.h from the vendored font8x8 crate.

The login(1) KMS backend renders text with the classic public-domain 8x8
ASCII font (dhepper/font8x8, the same data the Rust `font8x8` crate wraps
under MIT). Rather than hand-typing 128 glyphs into C, this script parses
BASIC_LEGACY out of the crate source in the local cargo registry and emits
a standalone C header.

Data layout: font8x8_basic[128][8], one byte per row, bit 7 = leftmost
pixel (verified against the rendered glyphs: 'A', 'Q', 'p', '2' come out
correct with MSB-left).

Usage:
    python3 scripts/generate-login-font8x8.py [crate-src-dir] [out-header]

With no arguments the script locates the crate under
~/.cargo/registry/src/*/font8x8-*/src/legacy.rs (it is a workspace
dependency, so the registry copy is always present) and writes
userspace/login/font8x8_basic.h.
"""

import glob
import os
import re
import sys

OUT = os.path.join(os.path.dirname(__file__), "..", "userspace", "login", "font8x8_basic.h")


def find_legacy_rs():
    if len(sys.argv) > 3:
        sys.exit("usage: generate-login-font8x8.py [crate-src-dir] [out-header]")
    if len(sys.argv) >= 2:
        cand = os.path.join(sys.argv[1], "legacy.rs")
        if not os.path.isfile(cand):
            sys.exit(f"no legacy.rs under {sys.argv[1]}")
        return cand
    home = os.path.expanduser("~")
    matches = sorted(
        glob.glob(os.path.join(home, ".cargo", "registry", "src", "*", "font8x8-*", "src", "legacy.rs"))
    )
    if not matches:
        sys.exit("font8x8 crate not found in the cargo registry; pass the src dir explicitly")
    return matches[-1]


def parse_basic_legacy(path):
    src = open(path, encoding="utf-8").read()
    m = re.search(r"pub const BASIC_LEGACY: \[\[u8; 8\]; 128\] = \[(.*?)\n\];", src, re.S)
    if not m:
        sys.exit(f"BASIC_LEGACY not found in {path}")
    body = m.group(1)
    glyphs = []
    i, n = 0, len(body)
    while i < n:
        if body.startswith("NOTHING_TO_DISPLAY", i):
            glyphs.append([0] * 8)
            i += len("NOTHING_TO_DISPLAY")
        elif body[i] == "[":
            j = body.index("]", i)
            vals = re.findall(r"0x[0-9A-Fa-f]{2}", body[i:j])
            if len(vals) != 8:
                sys.exit(f"malformed glyph at offset {i}: {len(vals)} bytes")
            glyphs.append([int(v, 16) for v in vals])
            i = j + 1
        elif body[i] in ", \n\r\t":
            i += 1
        else:
            sys.exit(f"parse error at offset {i}: {body[i:i+40]!r}")
    if len(glyphs) != 128:
        sys.exit(f"expected 128 glyphs, parsed {len(glyphs)}")
    return glyphs


def main():
    legacy = find_legacy_rs()
    glyphs = parse_basic_legacy(legacy)
    out = os.path.normpath(sys.argv[2]) if len(sys.argv) == 3 else os.path.normpath(OUT)
    with open(out, "w", encoding="utf-8") as f:
        f.write("""/* GENERATED FILE - do not edit.
 *
 * 8x8 ASCII bitmap font (U+0000-U+007F), emitted by
 * scripts/generate-login-font8x8.py from the BASIC_LEGACY table of the
 * font8x8 crate (cargo registry src, legacy.rs).
 * The underlying glyph data is public domain (dhepper/font8x8); the crate
 * wrapper is MIT.
 *
 * Layout: font8x8_basic[ch][row], bit 7 = leftmost pixel of the row.
 */
#pragma once

static const unsigned char font8x8_basic[128][8] = {
""")
        for ch in range(128):
            g = glyphs[ch]
            f.write("    {" + ", ".join(f"0x{b:02X}" for b in g) + "},")
            f.write("\n" if ch % 4 == 3 else " ")
        f.write("};\n")
    print(f"wrote {out} ({len(glyphs)} glyphs) from {legacy}")


if __name__ == "__main__":
    main()
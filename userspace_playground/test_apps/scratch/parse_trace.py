#!/usr/bin/env python3
"""Parse /tmp/trace_full_dump.log (from libtrace_virgl2) into structured commands.

Format:
=== SUBMIT #N ctx=C ndw=D ===
  cmd type=T len=L hdr=XXXXXXXX
 (@OFF)
    payload: 00000064 ...

Also extracts CREATE_OBJECT(SHADER) payloads to /tmp/shaders/*.tgsi (text decode).
"""
import re, struct, sys

def f(w): return struct.unpack("<f", struct.pack("<I", w))[0]

def parse(path=None, lines=None):
    if lines is None:
        lines = open(path).read().splitlines()
    subs = []  # list of dicts {n, ctx, ndw, cmds: [(type,len,hdr,off,payload_words)]}
    cur = None
    j = 0
    while j < len(lines):
        ln = lines[j]
        m = re.match(r"=== SUBMIT #(\d+) ctx=(\d+) ndw=(\d+)", ln)
        if m:
            cur = {"n": int(m.group(1)), "ctx": int(m.group(2)), "ndw": int(m.group(3)), "cmds": []}
            subs.append(cur)
            j += 1
            continue
        m = re.match(r"\s+cmd type=(\d+) len=(\d+) hdr=(\w+)", ln)
        if m and cur is not None:
            t, l, hdr = int(m.group(1)), int(m.group(2)), int(m.group(3), 16)
            om = re.search(r"\(@(\d+)\)", ln)
            off = int(om.group(1)) if om else None
            if off is not None:
                j += 1
            elif j + 1 < len(lines):
                om2 = re.search(r"\(@(\d+)\)", lines[j+1])
                if om2:
                    off = int(om2.group(1))
                    j += 2
                else:
                    j += 1
            else:
                j += 1
            pl = []
            if j < len(lines) and "payload:" in lines[j]:
                pl = [int(h, 16) for h in lines[j].split("payload:", 1)[1].split()]
                j += 1
            cur["cmds"].append((t, l, hdr, off, pl))
            continue
        j += 1
    return subs

if __name__ == "__main__":
    path = sys.argv[1] if len(sys.argv) > 1 else "/tmp/trace_full_dump.log"
    lines = open(path).read().splitlines()
    subs = parse(path)
    print(f"{len(subs)} submits")
    # summary of types
    from collections import Counter
    c = Counter()
    for s in subs:
        for (t, l, h, o, p) in s["cmds"]:
            c[t] += 1
    print("type counts:", dict(sorted(c.items())))

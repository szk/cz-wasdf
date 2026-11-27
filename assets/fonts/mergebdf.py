#!/usr/bin/env python3
"""Merge BDF fonts into one (PCF cannot hold >U+FFFF, so --remap moves code points).
usage: mergebdf.py -o out.bdf base.bdf extra1.bdf extra2.bdf [--remap 1F600=E000 ...]
First file wins on duplicate code points. Output goes to bdftopcf."""
import re, sys

def parse(path):
    head, chars, cur, inchar = [], {}, None, False
    for line in open(path, encoding="utf-8", errors="replace"):
        s = line.rstrip("\n")
        if s.startswith("STARTCHAR"):
            inchar, cur = True, [s]
        elif inchar:
            cur.append(s)
            if s.startswith("ENCODING"):
                enc = int(s.split()[1])
            if s == "ENDCHAR":
                inchar = False
                chars[enc] = cur
        elif not s.startswith(("CHARS ", "ENDFONT")):
            head.append(s)
    return head, chars

def main(a):
    out, srcs, remap, i = None, [], {}, 0
    while i < len(a):
        if a[i] == "-o": out = a[i + 1]; i += 2
        elif a[i] == "--remap":
            i += 1
            while i < len(a) and "=" in a[i]:
                k, v = a[i].split("="); remap[int(k, 16)] = int(v, 16); i += 1
        else: srcs.append(a[i]); i += 1
    if not out or not srcs: sys.exit(__doc__)
    head, merged = parse(srcs[0])
    ab = [l for l in head if l.startswith(("FONT_ASCENT", "FONT_DESCENT"))]
    for p in srcs[1:]:
        h, ch = parse(p)
        if [l for l in h if l.startswith(("FONT_ASCENT", "FONT_DESCENT"))] != ab:
            print(f"warning: {p} ascent/descent differs from base", file=sys.stderr)
        for enc, blk in ch.items():
            merged.setdefault(enc, blk)
    for src, dst in remap.items():
        if src in merged:
            blk = [re.sub(r"^ENCODING .*", f"ENCODING {dst}", l) for l in merged.pop(src)]
            merged[dst] = blk
    skipped = [e for e in merged if e > 0xFFFF]
    with open(out, "w", encoding="utf-8") as f:
        f.write("\n".join(l for l in head if not l.startswith("CHARS")) + "\n")
        keep = sorted(e for e in merged if e <= 0xFFFF)
        f.write(f"CHARS {len(keep)}\n")
        for e in keep: f.write("\n".join(merged[e]) + "\n")
        f.write("ENDFONT\n")
    print(f"{len(keep)} glyphs, dropped {len(skipped)} above U+FFFF")

main(sys.argv[1:])

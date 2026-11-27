#!/usr/bin/env python3
"""Write THIRD-PARTY-LICENSES.txt for the device build.

usage: cargo metadata --format-version 1 --filter-platform TARGET \\
         | python3 -I packaging/third_party.py ROOT OUT

Every crate linked into the binary is listed with its license expression, and
the license files it ships (LICENSE*, COPYING*, NOTICE*, UNLICENSE*) are
included verbatim — identical texts once, referenced by the crates sharing
them. A crate that ships no file gets the canonical text from
packaging/licenses/ (MIT with its authors as the copyright line). The bundled
font's OFL texts close the file. Exits non-zero on a license this project has
not reviewed, so a new dependency cannot slip into a release unexamined.
"""
import hashlib
import json
import os
import re
import sys

# License expressions reviewed for redistribution in an Apache-2.0 binary.
# LGPL-3.0-only and MPL-2.0 carry conditions met in NOTICE (source offer,
# license texts); everything else is permissive.
REVIEWED = {
    "MIT", "Apache-2.0", "MIT OR Apache-2.0", "Apache-2.0 OR MIT", "MIT/Apache-2.0", "Apache-2.0/MIT",
    "Apache-2.0 / MIT", "Unlicense OR MIT", "Unlicense/MIT", "MIT OR Unlicense", "Zlib", "ISC",
    "BSD-3-Clause", "BSD-2-Clause", "0BSD OR MIT OR Apache-2.0", "MIT OR Apache-2.0 OR Zlib",
    "MIT OR Zlib OR Apache-2.0", "Zlib OR Apache-2.0 OR MIT", "Apache-2.0 OR BSL-1.0",
    "BSD-2-Clause OR Apache-2.0", "BSD-3-Clause OR Apache-2.0", "BSD-2-Clause OR Apache-2.0 OR MIT",
    "BlueOak-1.0.0 OR MIT OR Apache-2.0", "MIT OR Apache-2.0 OR CC0-1.0",
    "Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT", "(MIT OR Apache-2.0) AND Unicode-3.0",
    "(MIT OR Apache-2.0) AND Unicode-DFS-2016", "MIT AND Unicode-DFS-2016", "Unicode-3.0",
    "WTFPL", "MPL-2.0+", "MPL-2.0", "LGPL-3.0-only",
}
FILE_RE = re.compile(r"(?i)^(licen[cs]e|copying|notice|unlicense)")
MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
"""
RULE = "=" * 78


def canonical(root, pkg):
    """Texts for a crate that ships no license file."""
    lic = pkg.get("license") or ""
    authors = ", ".join(pkg.get("authors") or []) or "the " + pkg["name"] + " authors"
    read = lambda n: open(os.path.join(root, "packaging", "licenses", n), encoding="utf-8").read()
    if lic == "LGPL-3.0-only":
        return [("LGPL-3.0 (canonical text)", read("LGPL-3.0.txt")), ("GPL-3.0 (canonical text)", read("GPL-3.0.txt"))]
    if "Apache-2.0" in lic:  # dual MIT/Apache crates: used under Apache-2.0
        return [("Apache-2.0 (canonical text)", read("Apache-2.0.txt"))]
    if lic == "MIT":
        return [("MIT (canonical text)", "MIT License\n\nCopyright (c) " + authors + "\n\n" + MIT)]
    raise SystemExit(f"third_party: {pkg['name']} ships no license file and {lic!r} has no canonical text")


def main():
    root, out = sys.argv[1], sys.argv[2]
    meta = json.load(sys.stdin)
    resolved = {n["id"] for n in meta["resolve"]["nodes"]}
    pkgs = sorted((p for p in meta["packages"] if p["id"] in resolved and p.get("source")),
                  key=lambda p: (p["name"], p["version"]))
    unreviewed = sorted({p.get("license") or "(none)" for p in pkgs} - REVIEWED)
    if unreviewed:
        raise SystemExit("third_party: unreviewed license(s): " + "; ".join(unreviewed))

    texts = {}  # hash -> (title, text)
    rows = []
    for p in pkgs:
        d = os.path.dirname(p["manifest_path"])
        files = sorted(f for f in os.listdir(d) if FILE_RE.match(f) and os.path.isfile(os.path.join(d, f)))
        entries = [(f, open(os.path.join(d, f), encoding="utf-8", errors="replace").read()) for f in files]
        if not entries:
            entries = canonical(root, p)
        refs = []
        for title, text in entries:
            h = hashlib.sha256(text.strip().encode()).hexdigest()[:12]
            texts.setdefault(h, (f"{p['name']} {p['version']}: {title}", text))
            refs.append(h)
        rows.append((p, refs))

    with open(out, "w", encoding="utf-8") as o:
        o.write("THIRD-PARTY LICENSES — cz-wasdf\n" + RULE + "\n\n")
        o.write("cz-wasdf is Apache-2.0 (LICENSE, NOTICE). It statically links the Rust crates\n"
                "below; each is listed with its license expression and the license texts it\n"
                "ships, by reference [#…] to the texts that follow (identical texts once).\n"
                "chafa-syms-rs is LGPL-3.0-only: see NOTICE for the source and relinking offer.\n\n")
        for p, refs in rows:
            o.write(f"{p['name']} {p['version']}  —  {p.get('license')}  [{', '.join('#' + r for r in refs)}]\n")
            if p.get("repository"):
                o.write(f"    {p['repository']}\n")
        for h, (title, text) in texts.items():
            o.write(f"\n{RULE}\n[#{h}] {title}\n{RULE}\n\n{text.rstrip()}\n")
        o.write(f"\n{RULE}\nFONT: assets/fonts/font.pcf — Fusion Pixel Font and components (SIL OFL 1.1)\n{RULE}\n")
        fonts = [os.path.join(root, "assets", "fonts", "OFL.txt")]
        lic_dir = os.path.join(root, "assets", "fonts", "LICENSES")
        for sub in sorted(os.listdir(lic_dir)):
            for f in sorted(os.listdir(os.path.join(lic_dir, sub))):
                fonts.append(os.path.join(lic_dir, sub, f))
        for f in fonts:
            o.write(f"\n--- {os.path.relpath(f, root)} ---\n\n")
            o.write(open(f, encoding="utf-8", errors="replace").read().rstrip() + "\n")
    print(f"{out}: {len(rows)} crates, {len(texts)} distinct license texts")


main()

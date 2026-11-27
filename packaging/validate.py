#!/usr/bin/env python3
"""Check app-builder.json (and optionally the built .deb) against the
CardputerZero store contract — what `czdev publish` and the store CI check,
per CardputerZero-AppBuilder docs/APP_BUILDER_JSON.md.

usage: python3 -I packaging/validate.py ROOT [PACKAGE.deb]

Identity and version come from Cargo.toml.
Standard library only (no dpkg-deb needed). Exit 1 with every problem listed.
"""
import io
import json
import os
import re
import struct
import sys
import tarfile
import tomllib

CATEGORIES = {"System Tools", "Development", "Hardware & IoT", "Security", "Radio & Comms", "AI",
              "Creative & Office", "Media", "Games", "Emulators", "Education", "Lifestyle", "Other"}
PERMISSIONS = ["camera", "microphone", "imu", "network", "additional_hardware", "background_service",
               "external_display"]
# Placeholder values the store auto-rejects.
PLACEHOLDERS = re.compile(r"(?i)^todo|your name|you@example\.com|CardputerZero/Template")


def png_size(path):
    with open(path, "rb") as f:
        head = f.read(24)
    if head[:8] != b"\x89PNG\r\n\x1a\n":
        return None
    return struct.unpack(">II", head[16:24])


def ar_members(path):
    """{name: bytes} of a Debian ar archive."""
    data = open(path, "rb").read()
    if not data.startswith(b"!<arch>\n"):
        raise ValueError("not an ar archive")
    out, i = {}, 8
    while i + 60 <= len(data):
        name = data[i:i + 16].decode().strip().rstrip("/")
        size = int(data[i + 48:i + 58].decode().strip())
        out[name] = data[i + 60:i + 60 + size]
        i += 60 + size + (size & 1)
    return out


def tar_of(members, stem):
    key = next((k for k in members if k.startswith(stem)), None)
    if key is None:
        raise ValueError(f"{stem}.* missing")
    return tarfile.open(fileobj=io.BytesIO(members[key]))  # gz / xz detected


def check_deb(deb, m, err):
    name = os.path.basename(deb)
    if not re.search(rf"_{re.escape(m['version'])}(-[^_]+)?_arm64\.deb$", name):
        err(f"package file {name}: not <name>_{m['version']}[-rev]_arm64.deb")
    try:
        members = ar_members(deb)
        control = tar_of(members, "control.tar")
        ctl_member = next(x for x in control.getmembers() if x.name.lstrip("./") == "control")
        fields = dict(
            line.split(": ", 1) for line in control.extractfile(ctl_member).read().decode().splitlines()
            if ": " in line and not line.startswith(" ")
        )
        data = tar_of(members, "data.tar")
        files = {x.name.lstrip("./"): x for x in data.getmembers() if x.isfile()}
    except (ValueError, StopIteration, tarfile.TarError) as e:
        err(f"package unreadable: {e}")
        return
    if fields.get("Package") != m["package_name"]:
        err(f"control Package {fields.get('Package')!r} != package_name {m['package_name']!r}")
    if not (fields.get("Version", "") + "-").startswith(m["version"] + "-") and fields.get("Version") != m["version"]:
        err(f"control Version {fields.get('Version')!r} does not start with {m['version']!r}")
    if fields.get("Architecture") != "arm64":
        err(f"control Architecture {fields.get('Architecture')!r} is not arm64")
    maint = fields.get("Maintainer", "")
    if not re.match(r"^[^<>]+ <[^@<>\s]+@[^@<>\s]+>$", maint) or PLACEHOLDERS.search(maint):
        err(f"control Maintainer {maint!r} is missing or a placeholder")
    bin_path = f"usr/share/APPLaunch/bin/{m['bin_name']}"
    if bin_path not in files:
        err(f"{bin_path} not in the package")
    elif not files[bin_path].mode & 0o111:
        err(f"{bin_path} is not executable")
    desktop_path = f"usr/share/APPLaunch/applications/{m['package_name']}.desktop"
    if desktop_path not in files:
        err(f"{desktop_path} not in the package")
    else:
        desk = dict(
            line.split("=", 1) for line in data.extractfile(files[desktop_path]).read().decode().splitlines()
            if "=" in line
        )
        if desk.get("Exec", "").split()[:1] != ["/" + bin_path]:
            err(f".desktop Exec {desk.get('Exec')!r} is not /{bin_path}")
        icon = desk.get("Icon", "")
        if "usr/share/APPLaunch/" + icon not in files:
            err(f".desktop Icon {icon!r} is not installed under usr/share/APPLaunch/")
    stray = [f for f in files if not f.startswith(("usr/share/APPLaunch/", "usr/share/doc/"))]
    if stray:
        err(f"files outside usr/share/APPLaunch and usr/share/doc: {stray}")
    if any(f.startswith(("lib/systemd/", "etc/systemd/")) for f in files) and not m["store"]["permissions"].get("background_service"):
        err("a systemd unit is installed but permissions.background_service is false")


def main():
    root = sys.argv[1]
    deb = sys.argv[2] if len(sys.argv) > 2 else None
    problems = []
    err = problems.append
    m = json.load(open(os.path.join(root, "app-builder.json"), encoding="utf-8"))
    cargo = tomllib.load(open(os.path.join(root, "Cargo.toml"), "rb"))
    pkg, debmeta = cargo["package"], cargo["package"]["metadata"]["deb"]
    bins = [b["name"] for b in cargo.get("bin", [])] or [pkg["name"]]

    missing = [k for k in ["app_name", "package_name", "bin_name", "version", "store"] if not m.get(k)]
    if missing:
        return finish([f"{k} is missing" for k in missing])
    s = m["store"]
    if not re.fullmatch(r"[a-z][a-z0-9.+-]*", m["package_name"]):
        err(f"package_name {m['package_name']!r} is not a Debian package name")
    if m["package_name"] != debmeta.get("name", pkg["name"]):
        err(f"package_name {m['package_name']!r} != Cargo deb name {debmeta.get('name')!r}")
    if m["bin_name"] not in bins:
        err(f"bin_name {m['bin_name']!r} is not a Cargo binary {bins}")
    if m["version"] != pkg["version"]:
        err(f"version {m['version']!r} != Cargo.toml {pkg['version']!r}")
    missing = [k for k in ["summary", "categories", "screenshots", "icon", "license", "author", "share_code", "permissions"] if k not in s]
    if missing:
        return finish(problems + [f"store.{k} is missing" for k in missing])
    if len(s["summary"]) > 80:
        err(f"store.summary is {len(s['summary'])} chars (max 80)")
    cats = s["categories"]
    if not 1 <= len(cats) <= 2 or any(c not in CATEGORIES for c in cats):
        err(f"store.categories {cats} must be 1-2 of {sorted(CATEGORIES)}")
    shots = s["screenshots"]
    if not 1 <= len(shots) <= 6:
        err(f"store.screenshots has {len(shots)} entries (1-6)")
    for p in shots:
        full = os.path.join(root, p)
        if not os.path.isfile(full):
            err(f"screenshot {p} does not exist")
        elif png_size(full) != (320, 170):
            err(f"screenshot {p} is {png_size(full)}, not a 320x170 PNG")
    icon = os.path.join(root, s["icon"])
    size = png_size(icon) if os.path.isfile(icon) else None
    if not size:
        err(f"store.icon {s['icon']} is not a PNG file")
    elif size[0] != size[1] or not 128 <= size[0] <= 512:
        err(f"store.icon is {size}, not a square 128-512 px")
    if s["license"] != pkg.get("license"):
        err(f"store.license {s['license']!r} != Cargo.toml license {pkg.get('license')!r}")
    if not s.get("author", {}).get("display_name"):
        err("store.author.display_name is missing")
    if not re.fullmatch(r"[A-Z0-9]{4}", s["share_code"]) or s["share_code"] in ("TEMP", "TODO"):
        err(f"store.share_code {s['share_code']!r} is not 4 of A-Z/0-9 (or is a placeholder)")
    perms = s["permissions"]
    if sorted(perms) != sorted(PERMISSIONS) or not all(isinstance(perms[p], bool) for p in perms):
        err(f"store.permissions must be exactly 7 booleans: {PERMISSIONS}")
    if s.get("source_repo") and not re.match(r"https?://", s["source_repo"]):
        err("store.source_repo is not an http(s) URL")

    def walk(v, path):
        if isinstance(v, dict):
            for k, x in v.items():
                walk(x, f"{path}.{k}")
        elif isinstance(v, list):
            for i, x in enumerate(v):
                walk(x, f"{path}[{i}]")
        elif isinstance(v, str) and PLACEHOLDERS.search(v):
            err(f"{path} looks like a template placeholder: {v!r}")
    walk(m, "app-builder")
    if s.get("author", {}).get("display_name", "").lower() == "m5stack":
        err("store.author is the template's M5Stack identity")
    if PLACEHOLDERS.search(debmeta.get("maintainer", "")):
        err(f"Cargo deb maintainer {debmeta.get('maintainer')!r} is a placeholder")

    if deb:
        check_deb(deb, m, err)
    return finish(problems)


def finish(problems):
    if problems:
        print("app-builder/package validation failed:")
        for p in problems:
            print("  -", p)
        sys.exit(1)
    print("app-builder/package validation passed")


main()

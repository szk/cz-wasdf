#!/usr/bin/env bash
# Cross-build the cz-wasdf .deb (Debian 13 trixie / arm64) with cargo-zigbuild
# on the host — no Docker — and deploy it via adb.
# Usage: ./build.sh [clean] [--no-deploy] [--update-wasdf] [--setup] [-h|--help]
#
# wasdf is a submodule pinned to one commit, and that commit is what gets
# built — the package must match a known source (NOTICE: the LGPL source
# offer). `--update-wasdf` moves the pin to GitHub main first; every build
# reports how the pin compares with GitHub main.
set -euo pipefail
cd "$(dirname "$0")"

print_workflow() {
cat <<'EOF'
=== cargo-zigbuild cross build ===
1. Once:            ./build.sh --setup
   (rustup target, cargo-zigbuild, cargo-deb; zig itself: `brew install zig`)
2. Build + deploy:  ./build.sh [clean] [--no-deploy] [--update-wasdf]
   --update-wasdf    move the wasdf submodule to GitHub main and record it
                     (git add wasdf; commit it with the release)
env: TARGET (aarch64-unknown-linux-gnu)  GLIBC (2.36: lowest glibc the binary needs)
==================================
EOF
}

TARGET="${TARGET:-aarch64-unknown-linux-gnu}"
GLIBC="${GLIBC:-2.36}"   # trixie ships 2.41; any lower floor is fine
DEPLOY=1; CLEAN=0; SETUP=0; UPDATE_WASDF=0

for arg in "$@"; do
  case "$arg" in
    clean) CLEAN=1 ;;
    --no-deploy) DEPLOY=0 ;;
    --setup) SETUP=1 ;;
    --update-wasdf) UPDATE_WASDF=1 ;;
    -h|--help) print_workflow; exit 0 ;;
    *) echo "Unknown option: $arg" >&2; print_workflow >&2; exit 1 ;;
  esac
done

# Use rustup's toolchain even when another cargo (e.g. Homebrew's) is first on
# PATH: only rustup can add the cross target's std.
if command -v rustup >/dev/null; then
  TOOLBIN="$(dirname "$(rustup which cargo)")"
  export PATH="$TOOLBIN:$PATH" RUSTC="$TOOLBIN/rustc"
fi

if [ "$SETUP" = 1 ]; then
  rustup target add "$TARGET"
  command -v cargo-zigbuild >/dev/null || cargo install cargo-zigbuild --locked
  command -v cargo-deb >/dev/null || cargo install cargo-deb --locked
  command -v zig >/dev/null || echo "zig not found: install it (macOS: brew install zig)" >&2
  echo "Setup done."
  exit 0
fi

command -v zig >/dev/null || { echo "zig not found. Run ./build.sh --setup" >&2; exit 1; }
command -v cargo-zigbuild >/dev/null || { echo "cargo-zigbuild not found. Run ./build.sh --setup" >&2; exit 1; }
# --- wasdf: the recorded commit, moved only on request -----------------------
pinned() { git ls-files -s wasdf | awk '{print $2}'; }
short() { printf '%.7s' "$1"; }
if [ "$UPDATE_WASDF" = 1 ]; then
  OLD="$(pinned)"
  git submodule update --init --remote wasdf
  git add wasdf
  NEW="$(pinned)"
  if [ "$OLD" = "$NEW" ]; then
    echo "wasdf: already at GitHub main ($(short "$NEW"))"
  else
    echo "wasdf: $(short "$OLD") -> $(short "$NEW") recorded (staged; commit it with this release):"
    git -C wasdf log --oneline "$OLD..$NEW" | head -20
  fi
elif [ ! -f wasdf/Cargo.toml ]; then
  # Missing checkout: restore the recorded commit. An existing one is left
  # alone — the report below says if it is not the recorded commit.
  git submodule update --init wasdf
fi
wasdf_report() {
  local pin head url remote behind
  pin="$(pinned)"
  head="$(git -C wasdf rev-parse HEAD)"
  if [ "$head" != "$pin" ]; then
    echo "WARNING wasdf: checked out $(short "$head"), recorded $(short "$pin") — this build does not match the recorded source" >&2
  fi
  if [ -n "$(git -C wasdf status --porcelain)" ]; then
    echo "WARNING wasdf: uncommitted changes in the submodule go into this build" >&2
  fi
  url="$(git config -f .gitmodules submodule.wasdf.url)"
  remote="$(git ls-remote "$url" refs/heads/main 2>/dev/null | cut -f1 || true)"
  if [ -z "$remote" ]; then
    echo "wasdf: $(short "$pin") (GitHub main unreachable — not compared)"
  elif [ "$remote" = "$pin" ]; then
    echo "wasdf: $(short "$pin") = GitHub main"
  else
    behind="$(git -C wasdf rev-list --count "$pin..$remote" 2>/dev/null || true)"
    echo "NOTE wasdf: recorded $(short "$pin"), GitHub main is $(short "$remote")${behind:+ ($behind commits ahead)} — ./build.sh --update-wasdf to take it" >&2
  fi
}
wasdf_report

[ -f assets/fonts/font.pcf ] || { echo "assets/fonts/font.pcf missing (Fusion Pixel 10px monospaced PCF)." >&2; exit 1; }

[ "$CLEAN" = 1 ] && rm -rf target

# The store manifest first: a broken one should stop the build, not the upload.
python3 -I packaging/validate.py "$PWD"

cargo zigbuild --release --locked --target "$TARGET.$GLIBC"
# License notices for every crate actually linked into the device binary.
mkdir -p target/doc
cargo metadata --format-version 1 --locked --filter-platform "$TARGET" \
  | python3 -I packaging/third_party.py "$PWD" target/doc/THIRD-PARTY-LICENSES.txt
# cargo-deb maps the target/release/ asset paths to target/$TARGET/release/.
cargo deb --target "$TARGET" --no-build --no-strip
DEB="$(ls -t target/"$TARGET"/debian/*.deb | head -n1)"
python3 -I packaging/validate.py "$PWD" "$DEB"
# czdev publish looks in ./build/ by default.
mkdir -p build
cp "$DEB" build/
DEB="build/$(basename "$DEB")"
echo "Built: $DEB (wasdf $(short "$(git -C wasdf rev-parse HEAD)"))"

if [ "$DEPLOY" = 1 ]; then
  command -v adb >/dev/null || { echo "adb not found" >&2; exit 1; }
  adb start-server >/dev/null 2>&1 || true
  adb get-state >/dev/null 2>&1 || { echo "No adb device. USB-SW=Slave, Settings > Developer > ADB, USB-C2." >&2; exit 1; }
  REMOTE="/tmp/$(basename "$DEB")"
  adb push "$DEB" "$REMOTE"
  adb shell "sudo apt install -y $REMOTE"
  adb shell 'for d in /run/user/*; do u=${d##*/}; [ "$u" = 0 ] && continue; E="XDG_RUNTIME_DIR=$d DBUS_SESSION_BUS_ADDRESS=unix:path=$d/bus"; if sudo -u "#$u" env $E systemctl --user is-active --quiet APPLaunch.service; then sudo -u "#$u" env $E systemctl --user restart APPLaunch.service; fi; done' || true
  echo "Deployed: $REMOTE"
fi

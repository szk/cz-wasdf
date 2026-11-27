#!/usr/bin/env bash
# Publish cz-wasdf to the CardputerZero app store (cardputer.cc).
#
#   ./deploy.sh            build, validate, then `czdev publish` the .deb
#   ./deploy.sh --meta     update only the store listing (app-builder.json)
#   ./deploy.sh --check    build and validate, publish nothing
#
# czdev opens a pull request against the store's packages repo; the store CI
# re-checks it. A first release is not auto-merged: post a video of the app
# running on a real device in the PR. To install on a device instead, use
# ./build.sh (adb).
set -euo pipefail
cd "$(dirname "$0")"

MODE=publish
for arg in "$@"; do
  case "$arg" in
    --meta) MODE=meta ;;
    --check) MODE=check ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) echo "Unknown option: $arg" >&2; exit 1 ;;
  esac
done

need_czdev() {
  command -v czdev >/dev/null && return 0
  cat >&2 <<'EOF'
czdev not found. Install it from CardputerZero-AppBuilder
(https://github.com/m5stack/CardputerZero-AppBuilder, "The czdev CLI"),
then sign in once with:  czdev login
EOF
  exit 1
}

if [ "$MODE" = meta ]; then
  python3 -I packaging/validate.py "$PWD"
  need_czdev
  czdev publish --meta-only
  exit 0
fi

./build.sh --no-deploy
VERSION="$(python3 -I -c 'import json; print(json.load(open("app-builder.json"))["version"])')"
DEB="$(ls -t build/cz-wasdf_"$VERSION"-*_arm64.deb | head -n1)"
python3 -I packaging/validate.py "$PWD" "$DEB"
echo "Ready: $DEB"
[ "$MODE" = check ] && exit 0

need_czdev
czdev publish --deb "$DEB"

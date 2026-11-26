#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -z "${NDK_BIN:-}" ]; then
  NDK_ROOT="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-}}"
  if [ -z "$NDK_ROOT" ] && [ -d "$HOME/Android/Sdk/ndk" ]; then
    NDK_ROOT="$(ls -1d "$HOME/Android/Sdk/ndk/"* 2>/dev/null | sort -V | tail -n 1 || true)"
  fi
  if [ -n "$NDK_ROOT" ]; then
    NDK_BIN="$NDK_ROOT/toolchains/llvm/prebuilt/linux-x86_64/bin"
  fi
fi

if [ -z "${NDK_BIN:-}" ]; then
  echo "ERROR: Android NDK not found. Set NDK_BIN, ANDROID_NDK_HOME, or ANDROID_NDK_ROOT." >&2
  exit 1
fi
CLANG="$NDK_BIN/aarch64-linux-android31-clang"
AR="$NDK_BIN/llvm-ar"

if [ ! -x "$CLANG" ]; then
  echo "ERROR: Android NDK clang not found at $CLANG" >&2
  exit 1
fi

echo "==> Cross-compiling zepp-sync for aarch64-linux-android..."
(
  cd "$ROOT/zepp-sync"
  export CC_aarch64_linux_android="$CLANG"
  export AR_aarch64_linux_android="$AR"
  export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CLANG"
  cargo build --release --target aarch64-linux-android
)

BIN="$ROOT/zepp-sync/target/aarch64-linux-android/release/zepp-sync"
file "$BIN"
ls -lh "$BIN"
"$NDK_BIN/llvm-readelf" -d "$BIN" | grep NEEDED

VER="$(sed -n 's/^version=//p' "$ROOT/ksu-module/module.prop" | head -n 1)"
MODID="$(sed -n 's/^id=//p' "$ROOT/ksu-module/module.prop" | head -n 1)"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

cp -a "$ROOT/ksu-module/." "$STAGE/"
mkdir -p "$STAGE/bin"
cp "$BIN" "$STAGE/bin/zepp-sync"
chmod 0755 "$STAGE/bin/zepp-sync" "$STAGE/boot-completed.sh" "$STAGE/action.sh" "$STAGE/uninstall.sh"

mkdir -p "$ROOT/dist"
OUT="$ROOT/dist/${MODID}-${VER}.zip"
rm -f "$OUT"

# Ensure UNIX LF line endings and build clean ZIP with preserved UNIX permissions
python3 - "$STAGE" "$OUT" <<'EOF'
import os, stat, sys, zipfile
from pathlib import Path

root = Path(sys.argv[1])
out_zip = Path(sys.argv[2])

for p in root.rglob("*"):
    if p.is_file() and (p.suffix in (".sh", ".prop", ".html") or p.name == "skip_mount"):
        b = p.read_bytes()
        if b"\r\n" in b:
            p.write_bytes(b.replace(b"\r\n", b"\n"))

with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
    for p in sorted(root.rglob("*")):
        rel = p.relative_to(root).as_posix()
        if p.name == ".DS_Store":
            continue
        if p.is_dir():
            continue
        zi = zipfile.ZipInfo(rel)
        zi.compress_type = zipfile.ZIP_DEFLATED
        mode = stat.S_IMODE(p.stat().st_mode)
        zi.external_attr = (stat.S_IFREG | mode) << 16
        zf.writestr(zi, p.read_bytes())

with zipfile.ZipFile(out_zip, "r") as zf:
    print("ZIP contents:")
    for info in zf.infolist():
        mode = (info.external_attr >> 16) & 0o777
        print(f"  {mode:04o}  {info.file_size:9d}  {info.filename}")
EOF

echo "==> Built KernelSU module zip:"
ls -lh "$OUT"

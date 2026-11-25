#!/system/bin/sh
# Runs asynchronously after sys.boot_completed=1 (non-blocking, zero bootloop risk).
MODDIR=${0%/*}
BIN="$MODDIR/bin/zepp-sync"
CFG="/data/adb/zepp-sync/config.json"

[ -x "$BIN" ] || exit 0
[ -f "$CFG" ] || exit 0

setsid nice -n 10 "$BIN" daemon --config "$CFG" </dev/null >/dev/null 2>&1 &

#!/system/bin/sh
# Cleanly stop daemon and remove temporary snapshots/runtime files on uninstall.
MODDIR=${0%/*}
BIN="$MODDIR/bin/zepp-sync"
CFG="/data/adb/zepp-sync/config.json"

if [ -x "$BIN" ]; then
  "$BIN" stop --config "$CFG" >/dev/null 2>&1
fi

rm -rf /dev/.zepp_sync_snap_* /data/local/tmp/.zepp_sync_snap_*
rm -f /data/adb/zepp-sync/daemon.pid /data/adb/zepp-sync/daemon.lock /data/adb/zepp-sync/sync.lock /data/adb/zepp-sync/trigger_now /data/adb/zepp-sync/sync.log /data/adb/zepp-sync/status.json /data/adb/zepp-sync/state.json

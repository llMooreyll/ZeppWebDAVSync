#!/system/bin/sh
# Interactive Action button script in KernelSU Manager.
MODDIR=${0%/*}
BIN="$MODDIR/bin/zepp-sync"
CFG="/data/adb/zepp-sync/config.json"

if [ ! -x "$BIN" ]; then
  echo "ERROR: missing $BIN"
  exit 1
fi

if [ ! -f "$CFG" ]; then
  echo "ERROR: missing $CFG (configure via WebUI first)"
  exit 1
fi

# Ensure daemon is running (handy right after install before reboot)
PID_FILE="/data/adb/zepp-sync/daemon.pid"
RUNNING=0
if [ -f "$PID_FILE" ]; then
  PID=$(cat "$PID_FILE" 2>/dev/null)
  if [ -n "$PID" ] && [ -d "/proc/$PID" ] && grep -q "zepp-sync" "/proc/$PID/cmdline" 2>/dev/null; then
    RUNNING=1
  fi
fi

if [ "$RUNNING" = "0" ]; then
  echo "Starting zepp-sync daemon..."
  setsid nice -n 10 "$BIN" daemon --config "$CFG" </dev/null >/dev/null 2>&1 &
  sleep 1
fi

echo "Running immediate read-only snapshot sync..."
"$BIN" sync-now --config "$CFG"

# Sourced by KernelSU installer.sh in BusyBox ash standalone mode.
# Never call raw 'exit' here; always use 'abort' on fatal errors.

if [ "$ARCH" != "arm64" ]; then
  abort "! Unsupported architecture: $ARCH (arm64 required)"
fi

if [ "$API" -lt 29 ]; then
  abort "! Android 10 (API 29) or newer required (current API=$API)"
fi

if [ ! -f "$MODPATH/bin/zepp-sync" ]; then
  abort "! Missing binary: $MODPATH/bin/zepp-sync"
fi

ui_print "- Setting executable permissions"
# Official KernelSU spec: set_perm <target> <owner> <group> <permission> [context]
# Do NOT manually change $MODPATH/webroot permissions (KernelSU manages webroot itself).
set_perm "$MODPATH/bin/zepp-sync" 0 0 0755
set_perm "$MODPATH/boot-completed.sh" 0 0 0755
set_perm "$MODPATH/action.sh" 0 0 0755
set_perm "$MODPATH/uninstall.sh" 0 0 0755

DATA_DIR="/data/adb/zepp-sync"
mkdir -p "$DATA_DIR"
chmod 0700 "$DATA_DIR"

if [ ! -f "$DATA_DIR/config.json" ]; then
  cat > "$DATA_DIR/config.json" <<'EOF'
{
  "webdav_url": "https://dav.orey.one:18443/dav",
  "webdav_user": "",
  "webdav_pass": "",
  "remote_prefix": "band-health",
  "zepp_dir": "/data/data/com.huami.watch.hmwatchmanager",
  "data_dir": "/data/adb/zepp-sync",
  "window_days": 3,
  "debounce_sec": 30,
  "daytime_interval_sec": 7200,
  "fallback_poll_sec": 7200,
  "bedtime_sync": "22:30",
  "force_ipv4": true,
  "sleep_fallback_min": 45
}
EOF
  chmod 0600 "$DATA_DIR/config.json"
  ui_print "- Created template config at $DATA_DIR/config.json"
  ui_print "  Open KernelSU Manager -> Modules -> WebUI to enter WebDAV credentials"
else
  chmod 0600 "$DATA_DIR/config.json"
  ui_print "- Preserved existing $DATA_DIR/config.json"
fi

ui_print "- Install complete. Reboot to start background daemon (zero /system modifications)."

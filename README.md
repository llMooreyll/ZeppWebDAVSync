# ZeppWebDAVSync

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

**ZeppWebDAVSync** is a KernelSU module and Rust daemon (`zepp-sync`) that performs read-only snapshot extraction of local Zepp (`com.huami.watch.hmwatchmanager`) SQLite databases on rooted Android devices, detects wake-up sleep settlement, and incrementally syncs health data to a WebDAV server.

---

## Features

- **Read-Only Database Snapshots**: Safely copies Zepp's local SQLite databases into temporary snapshots before reading, avoiding lock contention or corruption of the app's live databases.
- **Zero `/system` Modifications**: Runs purely as a KernelSU module (`skip_mount`), starting asynchronously via `boot-completed.sh` with `nice -n 10` so there is zero bootloop risk.
- **Incremental WebDAV Sync**: Tracks sync state and manifest hashes locally, uploading gzipped payloads over HTTP/HTTPS WebDAV (with optional IPv4 enforcement).
- **KernelSU WebUI & Action Button**:
  - Configure WebDAV URL, credentials, remote prefix, sync window, intervals, and bedtime sync directly in **KernelSU Manager → Modules → WebUI**.
  - Tap the **Action** button in KernelSU Manager to ensure the daemon is running and trigger an immediate `sync-now`.
  - Existing `/data/adb/zepp-sync/config.json` is preserved across module upgrades.

---

## Requirements

- Rooted Android device (`arm64` / `aarch64`, Android 10 / API 29 or newer)
- KernelSU (with WebUI support)
- Zepp app (`com.huami.watch.hmwatchmanager`) installed
- A WebDAV server

---

## Repository Layout

```text
ZeppWebDAVSync/
├── build-module.sh          # Cross-compiles zepp-sync and packages KernelSU module zip
├── ksu-module/              # KernelSU module files & WebUI
│   ├── module.prop
│   ├── customize.sh         # Installer script (preserves existing config.json)
│   ├── boot-completed.sh    # Starts daemon asynchronously after boot
│   ├── action.sh            # KernelSU Action button handler
│   ├── uninstall.sh         # Stops daemon and cleans runtime files
│   └── webroot/index.html   # KernelSU WebUI
└── zepp-sync/               # Rust daemon & CLI
    ├── Cargo.toml
    └── src/
```

---

## Installation & Configuration

1. Download the module `.zip` from [Releases](../../releases) (or build it from source).
2. Install the `.zip` in **KernelSU Manager** and reboot (or tap **Action** to start without rebooting).
3. Open **KernelSU Manager → Modules → Zepp Health WebDAV Sync → WebUI** to enter your WebDAV URL, username, and password.
   - Configuration is stored in `/data/adb/zepp-sync/config.json` (`0600` permissions).

---

## Building from Source

### Prerequisites

- Rust toolchain with the Android `aarch64` target:
  ```bash
  rustup target add aarch64-linux-android
  ```
- Android NDK (API 31+ `aarch64-linux-android31-clang` available)
- Python 3 (used by `build-module.sh` to normalize line endings and build the zip)

### Build

`build-module.sh` automatically looks for the Android NDK via `NDK_BIN`, `ANDROID_NDK_HOME`, `ANDROID_NDK_ROOT`, or `$HOME/Android/Sdk/ndk/`:

```bash
./build-module.sh
```

The packaged KernelSU module will be generated at `dist/zepp_webdav_sync-v1.0.0.zip`.

---

## CLI Reference (`zepp-sync`)

```text
Usage: zepp-sync <command> [options]
Commands:
  daemon [--config PATH]
  sync-now [--config PATH] [--backfill] [--force]
  trigger [--config PATH] [--backfill]
  status [--config PATH]
  diag [--config PATH] [--zepp-dir PATH]
  test-webdav [--config PATH] [--write-probe]
  dry-run [--config PATH] [--zepp-dir PATH] [--days N]
  inspect-day --date YYYY-MM-DD [--config PATH] [--zepp-dir PATH]
  logs [--config PATH] [--lines N] [--clear]
  reset-state [--config PATH]
  set-config [--config PATH] --b64 <BASE64_JSON>
  stop [--config PATH]
  export-dir --zepp-dir PATH --out-dir PATH [--days N | --all]
```

---

## License

This project is licensed under the **GNU General Public License v3.0 or later** — see [LICENSE](LICENSE) for details.

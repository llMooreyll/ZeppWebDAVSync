use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_DATA_DIR: &str = "/data/adb/zepp-sync";
pub const DEFAULT_ZEPP_DIR: &str = "/data/data/com.huami.watch.hmwatchmanager";
pub const DEFAULT_CONFIG_PATH: &str = "/data/adb/zepp-sync/config.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub webdav_url: String,
    pub webdav_user: String,
    pub webdav_pass: String,
    pub remote_prefix: String,
    pub zepp_dir: String,
    pub data_dir: String,
    pub window_days: usize,
    pub debounce_sec: u64,
    pub daytime_interval_sec: u64,
    pub fallback_poll_sec: u64,
    pub bedtime_sync: String,
    pub force_ipv4: bool,
    pub sleep_fallback_min: i64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            webdav_url: "https://dav.orey.one:18443/dav".to_string(),
            webdav_user: String::new(),
            webdav_pass: String::new(),
            remote_prefix: "band-health".to_string(),
            zepp_dir: DEFAULT_ZEPP_DIR.to_string(),
            data_dir: DEFAULT_DATA_DIR.to_string(),
            window_days: 3,
            debounce_sec: 30,
            daytime_interval_sec: 7200,
            fallback_poll_sec: 7200,
            bedtime_sync: "22:30".to_string(),
            force_ipv4: true,
            sleep_fallback_min: 45,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config {}: {}", path.display(), e))?;
        serde_json::from_str(&raw)
            .map_err(|e| format!("failed to parse config {}: {}", path.display(), e))
    }

    pub fn save_private(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serialize config: {}", e))?;
        atomic_write_file(path, body.as_bytes(), 0o600)
    }

    pub fn state_path(&self) -> PathBuf {
        PathBuf::from(&self.data_dir).join("state.json")
    }

    pub fn status_path(&self) -> PathBuf {
        PathBuf::from(&self.data_dir).join("status.json")
    }

    pub fn log_path(&self) -> PathBuf {
        PathBuf::from(&self.data_dir).join("sync.log")
    }

    pub fn pid_path(&self) -> PathBuf {
        PathBuf::from(&self.data_dir).join("daemon.pid")
    }

    pub fn lock_path(&self) -> PathBuf {
        PathBuf::from(&self.data_dir).join("sync.lock")
    }

    pub fn daemon_lock_path(&self) -> PathBuf {
        PathBuf::from(&self.data_dir).join("daemon.lock")
    }

    pub fn trigger_path(&self) -> PathBuf {
        PathBuf::from(&self.data_dir).join("trigger_now")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncState {
    pub meta_sha256: String,
    pub daily_hashes: BTreeMap<String, DailyStateEntry>,
    pub sport_hashes: BTreeMap<String, SportStateEntry>,
    pub last_sync_epoch: i64,
    pub last_bedtime_date: String,
    pub last_max_track_id: i64,
    pub last_origin_sig: String,
    pub last_hm_sig: String,
    pub today_date: String,
    pub today_sleep_finalized: bool,
    pub today_sleep_digest: String,
    pub today_sleep_end: i64,
    pub today_wake_charge_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DailyStateEntry {
    pub sha256: String,
    pub sleep_finalized: bool,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SportStateEntry {
    pub sha256: String,
    pub date: String,
    #[serde(rename = "type")]
    pub sport_type: i64,
}

impl SyncState {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serialize state: {}", e))?;
        atomic_write_file(path, body.as_bytes(), 0o600)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StatusReport {
    pub updated_at: i64,
    pub last_sync_epoch: i64,
    pub last_reason: String,
    pub last_result: String,
    pub last_error: String,
    pub today: String,
    pub today_sleep_finalized: bool,
    pub today_sleep_reason: String,
    pub today_sleep_tst_min: i64,
    pub today_sleep_score: i64,
    pub today_sleep_hrv: Option<f64>,
    pub today_readiness: Option<f64>,
    pub uploaded_daily: usize,
    pub uploaded_sports: usize,
    pub total_days_synced: usize,
    pub total_sports_synced: usize,
}

impl StatusReport {
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serialize status: {}", e))?;
        atomic_write_file(path, body.as_bytes(), 0o600)
    }
}

pub fn atomic_write_file(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| format!("create {}: {}", tmp.display(), e))?;
        f.write_all(data)
            .map_err(|e| format!("write {}: {}", tmp.display(), e))?;
        let _ = f.sync_all();
    }
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename {} -> {}: {}", tmp.display(), path.display(), e)
    })
}

pub fn append_log(log_path: &Path, msg: &str) {
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("[{}] {}\n", ts, msg);
    eprint!("{}", line);

    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    // Rotate log if > 512 KiB so it never bloats storage
    if let Ok(meta) = fs::metadata(log_path) {
        if meta.len() > 512 * 1024 {
            if let Ok(bytes) = fs::read(log_path) {
                let keep = bytes.len().saturating_sub(256 * 1024);
                let start = bytes[keep..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|p| keep + p + 1)
                    .unwrap_or(keep);
                let _ = atomic_write_file(log_path, &bytes[start..], 0o600);
            }
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = f.write_all(line.as_bytes());
    }
}

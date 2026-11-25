use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SNAP_PREFIX: &str = ".zepp_sync_snap_";
static SNAP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Safe RAII snapshot directory.
/// ALWAYS copies source DB files in read-only mode into an isolated temporary directory
/// (preferring tmpfs to avoid flash wear) and ALWAYS deletes the entire directory on Drop.
pub struct SnapDir {
    pub path: PathBuf,
}

impl SnapDir {
    pub fn create(min_free_bytes: u64) -> Result<Self, String> {
        let parent = choose_snap_parent(min_free_bytes)?;
        let seq = SNAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("{}{}_{}", SNAP_PREFIX, std::process::id(), seq);
        let dir = parent.join(name);
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(&dir)
            .map_err(|e| format!("create snap dir {}: {}", dir.display(), e))?;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        Ok(Self { path: dir })
    }

    /// Copy a SQLite database and any companion WAL/SHM/journal files into the snapshot.
    /// Source files are ONLY ever opened read-only. Returns the path to the copied main DB.
    pub fn copy_sqlite(&self, src_db: &Path) -> Result<PathBuf, String> {
        let fname = src_db
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("invalid db path: {}", src_db.display()))?;
        let dst_db = self.path.join(fname);
        copy_readonly(src_db, &dst_db)?;

        for suffix in ["-wal", "-shm", "-journal"] {
            let mut companion_src = src_db.as_os_str().to_os_string();
            companion_src.push(suffix);
            let companion_src = PathBuf::from(companion_src);
            if companion_src.is_file() {
                let mut companion_dst = dst_db.as_os_str().to_os_string();
                companion_dst.push(suffix);
                let companion_dst = PathBuf::from(companion_dst);
                // Companion may vanish right after checkpoint; ignore NotFound cleanly
                if let Err(e) = copy_readonly(&companion_src, &companion_dst) {
                    if !e.contains("No such file") {
                        return Err(e);
                    }
                }
            }
        }
        Ok(dst_db)
    }
}

impl Drop for SnapDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Remove any leftover snapshot dirs from an unclean shutdown/crash.
pub fn cleanup_stale_snapshots() -> usize {
    let mut removed = 0;
    for base in candidate_parents() {
        let Ok(rd) = fs::read_dir(&base) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            if let Some(s) = name.to_str() {
                if s.starts_with(SNAP_PREFIX) {
                    if fs::remove_dir_all(entry.path()).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
    }
    removed
}

/// Inspect candidate temporary storage directories & verify zero stale snapshots remain.
pub fn storage_diagnostics() -> serde_json::Value {
    let mut dirs = Vec::new();
    let mut stale = Vec::new();
    for base in candidate_parents() {
        let avail_mb = free_bytes(&base).map(|b| b / (1024 * 1024));
        let writable = is_dir_writable(&base);
        dirs.push(serde_json::json!({
            "path": base.display().to_string(),
            "writable": writable,
            "free_mib": avail_mb,
        }));
        if let Ok(rd) = fs::read_dir(&base) {
            for entry in rd.flatten() {
                if let Some(s) = entry.file_name().to_str() {
                    if s.starts_with(SNAP_PREFIX) {
                        stale.push(entry.path().display().to_string());
                    }
                }
            }
        }
    }
    let chosen = choose_snap_parent(384 * 1024 * 1024)
        .ok()
        .map(|p| p.display().to_string());
    serde_json::json!({
        "chosen_for_full_snap": chosen,
        "stale_snapshot_count": stale.len(),
        "stale_snapshots": stale,
        "candidates": dirs,
    })
}

fn candidate_parents() -> Vec<PathBuf> {
    let mut v = Vec::new();
    // Desktop Linux tmpfs first (/dev/shm)
    if Path::new("/dev/shm").is_dir() {
        v.push(PathBuf::from("/dev/shm"));
    }
    // Android tmpfs (/dev) — avoids flash wear completely on rooted phones
    if Path::new("/dev").is_dir() {
        v.push(PathBuf::from("/dev"));
    }
    if Path::new("/data/local/tmp").is_dir() {
        v.push(PathBuf::from("/data/local/tmp"));
    }
    let env_tmp = std::env::temp_dir();
    if !v.contains(&env_tmp) {
        v.push(env_tmp);
    }
    v
}

fn choose_snap_parent(min_free_bytes: u64) -> Result<PathBuf, String> {
    for p in candidate_parents() {
        if let Some(avail) = free_bytes(&p) {
            if avail >= min_free_bytes {
                // Verify writability by probing directory permissions
                if is_dir_writable(&p) {
                    return Ok(p);
                }
            }
        }
    }
    // Last resort: std::env::temp_dir()
    let t = std::env::temp_dir();
    if is_dir_writable(&t) {
        return Ok(t);
    }
    Err(format!(
        "no writable temporary directory with >= {} MiB free",
        min_free_bytes / (1024 * 1024)
    ))
}

fn is_dir_writable(p: &Path) -> bool {
    let Ok(c) = CString::new(p.to_string_lossy().as_bytes()) else {
        return false;
    };
    unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

fn free_bytes(p: &Path) -> Option<u64> {
    let c = CString::new(p.to_string_lossy().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

pub fn copy_readonly(src: &Path, dst: &Path) -> Result<(), String> {
    let mut reader = OpenOptions::new()
        .read(true)
        .open(src)
        .map_err(|e| format!("open ro {}: {}", src.display(), e))?;
    let mut writer = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dst)
        .map_err(|e| format!("create {}: {}", dst.display(), e))?;
    let _ = fs::set_permissions(dst, fs::Permissions::from_mode(0o600));
    io::copy(&mut reader, &mut writer)
        .map_err(|e| format!("copy {} -> {}: {}", src.display(), dst.display(), e))?;
    Ok(())
}

/// Verify file starts with SQLite 3 magic header (read-only check; also confirms Android FBE is unlocked).
pub fn is_sqlite_readable(path: &Path) -> bool {
    let Ok(mut f) = OpenOptions::new().read(true).open(path) else {
        return false;
    };
    let mut buf = [0u8; 16];
    use std::io::Read;
    matches!(f.read_exact(&mut buf), Ok(())) && &buf == b"SQLite format 3\0"
}

use crate::config::{append_log, Config, DailyStateEntry, SportStateEntry, StatusReport, SyncState};
use crate::extract::{extract_bundle, probe_origin_fast, sha256_hex16, ZeppPaths};
use crate::snap::cleanup_stale_snapshots;
use crate::webdav::{gzip_bytes, Manifest, WebDavClient};
use chrono::{Local, Timelike};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static MANUAL_SIGNAL: AtomicBool = AtomicBool::new(false);
static STOP_SIGNAL: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigusr1(_: libc::c_int) {
    MANUAL_SIGNAL.store(true, Ordering::SeqCst);
}

extern "C" fn on_term(_: libc::c_int) {
    STOP_SIGNAL.store(true, Ordering::SeqCst);
}

pub struct FileLock {
    _file: File,
}

impl FileLock {
    pub fn acquire(path: &Path, non_blocking: bool) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {}: {}", parent.display(), e))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| format!("open lock {}: {}", path.display(), e))?;
        let flags = if non_blocking {
            libc::LOCK_EX | libc::LOCK_NB
        } else {
            libc::LOCK_EX
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), flags) };
        if rc != 0 {
            return Err(format!("lock {} busy", path.display()));
        }
        Ok(Self { _file: file })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncReason {
    MorningSleep,
    NewSport,
    DaytimePeriodic,
    Bedtime,
    InitialBackfill,
    Manual,
    ManualBackfill,
}

impl SyncReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            SyncReason::MorningSleep => "morning_sleep",
            SyncReason::NewSport => "new_sport",
            SyncReason::DaytimePeriodic => "daytime_periodic",
            SyncReason::Bedtime => "bedtime",
            SyncReason::InitialBackfill => "initial_backfill",
            SyncReason::Manual => "manual",
            SyncReason::ManualBackfill => "manual_backfill",
        }
    }
}

pub fn run_sync_once(
    cfg: &Config,
    reason: SyncReason,
    backfill: bool,
    force_upload: bool,
    require_sleep_finalized: bool,
) -> Result<StatusReport, String> {
    if cfg.webdav_user.is_empty() || cfg.webdav_pass.is_empty() {
        return Err("WebDAV credentials not configured in config.json".to_string());
    }
    let _lock = FileLock::acquire(&cfg.lock_path(), false)?;
    let log_path = cfg.log_path();
    let paths = ZeppPaths::discover(Path::new(&cfg.zepp_dir))?;
    if !paths.is_decrypted() {
        return Err("Zepp DB not yet readable (device locked / BFU?)".to_string());
    }

    let (orig_sig, hm_sig) = paths.file_signatures();
    let mut state = SyncState::load(&cfg.state_path());

    // First run ever: automatically backfill if state has no days yet
    let effective_backfill = backfill || state.daily_hashes.is_empty();
    let window = if effective_backfill {
        None
    } else {
        Some(cfg.window_days.max(2))
    };
    let since_track = if effective_backfill {
        None
    } else {
        Some(state.last_max_track_id)
    };

    let bundle = extract_bundle(&paths, window, since_track, cfg.sleep_fallback_min)?;
    let today = Local::now().format("%Y-%m-%d").to_string();
    let now_epoch = Local::now().timestamp();

    // Find today's entry (or latest day if after midnight before today row exists)
    let today_entry = bundle.daily.iter().find(|d| d.date == today);

    let mut status = StatusReport {
        updated_at: now_epoch,
        last_sync_epoch: state.last_sync_epoch,
        last_reason: reason.as_str().to_string(),
        today: today.clone(),
        ..Default::default()
    };

    if let Some(td) = today_entry {
        status.today_sleep_finalized = td.sleep_finalized;
        status.today_sleep_reason = td.sleep_finalized_reason.clone();
        status.today_sleep_tst_min = td.sleep.deep + td.sleep.light + td.sleep.rem;
        status.today_sleep_score = td.sleep.score;
        status.today_sleep_hrv = td.extended.readiness.as_ref().and_then(|r| r.sleep_hrv);
        status.today_readiness = td.extended.readiness.as_ref().and_then(|r| r.score);
    } else {
        status.today_sleep_reason = "no_today_row".to_string();
    }

    // Morning gate: if triggered purely for morning sleep and Zepp hasn't settled
    // WakeCharge + Readiness yet, do NOT upload half-baked sleep!
    if require_sleep_finalized {
        let settled = today_entry.map(|d| d.sleep_finalized).unwrap_or(false);
        if !settled {
            status.last_result = "deferred_waiting_sleep_settle".to_string();
            status.total_days_synced = state.daily_hashes.len();
            status.total_sports_synced = state.sport_hashes.len();
            let _ = status.save(&cfg.status_path());
            append_log(
                &log_path,
                &format!(
                    "skip upload ({}): today {} sleep not settled yet ({})",
                    reason.as_str(),
                    today,
                    status.today_sleep_reason
                ),
            );
            return Ok(status);
        }
    }

    let mut dav = WebDavClient::new(
        &cfg.webdav_url,
        &cfg.webdav_user,
        &cfg.webdav_pass,
        &cfg.remote_prefix,
        cfg.force_ipv4,
    );

    // On fresh state, try adopting existing remote manifest so we don't re-upload unchanged history
    if state.daily_hashes.is_empty() && !force_upload {
        if let Ok(Some(remote_m)) = dav.get_manifest() {
            state.meta_sha256 = remote_m.meta_sha256;
            state.daily_hashes = remote_m.daily;
            state.sport_hashes = remote_m.sports;
        }
    }

    let mut changed = false;

    // 1. Upload meta.json if changed
    let meta_json =
        serde_json::to_vec(&bundle.meta).map_err(|e| format!("serialize meta: {}", e))?;
    let meta_hash = sha256_hex16(&meta_json);
    if force_upload || meta_hash != state.meta_sha256 {
        dav.put_bytes("meta.json", &meta_json, "application/json")?;
        state.meta_sha256 = meta_hash;
        changed = true;
    }

    // 2. Upload changed daily slices
    let mut uploaded_daily = 0usize;
    for day in &bundle.daily {
        // Guard: during daytime/bedtime sync, never push an unfinalized *today* sleep block if
        // we haven't finalized today's sleep yet AND today has partial sleep — wait, we STILL
        // preserve `sleep_finalized: false` in JSON so PC knows not to overwrite report with incomplete sleep,
        // and daytime steps/HR/BioCharge remain fresh.
        let raw = serde_json::to_vec(day).map_err(|e| format!("serialize {}: {}", day.date, e))?;
        let hash = sha256_hex16(&raw);
        let prev_hash = state
            .daily_hashes
            .get(&day.date)
            .map(|e| e.sha256.as_str())
            .unwrap_or("");
        if force_upload || hash != prev_hash {
            let gz = gzip_bytes(&raw)?;
            dav.put_bytes(
                &format!("daily/{}.json.gz", day.date),
                &gz,
                "application/gzip",
            )?;
            state.daily_hashes.insert(
                day.date.clone(),
                DailyStateEntry {
                    sha256: hash,
                    sleep_finalized: day.sleep_finalized,
                    updated_at: now_epoch,
                },
            );
            uploaded_daily += 1;
            changed = true;
        }
    }

    // 3. Upload changed/new sports
    let mut uploaded_sports = 0usize;
    for sp in &bundle.sports {
        let key = sp.track_id.to_string();
        let raw = serde_json::to_vec(sp).map_err(|e| format!("serialize sport {}: {}", key, e))?;
        let hash = sha256_hex16(&raw);
        let prev_hash = state
            .sport_hashes
            .get(&key)
            .map(|e| e.sha256.as_str())
            .unwrap_or("");
        if force_upload || hash != prev_hash {
            let gz = gzip_bytes(&raw)?;
            dav.put_bytes(
                &format!("sports/{}.json.gz", key),
                &gz,
                "application/gzip",
            )?;
            state.sport_hashes.insert(
                key,
                SportStateEntry {
                    sha256: hash,
                    date: sp.date.clone(),
                    sport_type: sp.sport_type,
                },
            );
            uploaded_sports += 1;
            changed = true;
        }
    }

    // Update today's sleep tracking state
    state.today_date = today.clone();
    if let Some(td) = today_entry {
        state.today_sleep_finalized = td.sleep_finalized;
        state.today_sleep_digest = td.sleep_digest.clone();
        state.today_sleep_end = td.sleep.stop;
        state.today_wake_charge_at = td.wake_charge_at;
    } else {
        state.today_sleep_finalized = false;
        state.today_sleep_digest.clear();
        state.today_sleep_end = 0;
        state.today_wake_charge_at = 0;
    }

    // 4. Upload manifest.json LAST (atomic commit marker for PC!)
    if changed || force_upload {
        let manifest = Manifest {
            schema_version: 1,
            user_id: bundle.meta.user.user_id.clone(),
            device_sn: bundle.meta.device_sn.clone(),
            updated_at: now_epoch,
            today: today.clone(),
            today_sleep_finalized: state.today_sleep_finalized,
            today_sleep_reason: status.today_sleep_reason.clone(),
            today_sleep_digest: state.today_sleep_digest.clone(),
            today_sleep_end: state.today_sleep_end,
            today_wake_charge_at: state.today_wake_charge_at,
            meta_sha256: state.meta_sha256.clone(),
            daily: state.daily_hashes.clone(),
            sports: state.sport_hashes.clone(),
        };
        let m_bytes =
            serde_json::to_vec_pretty(&manifest).map_err(|e| format!("serialize manifest: {}", e))?;
        dav.put_bytes("manifest.json", &m_bytes, "application/json")?;
    }

    state.last_sync_epoch = now_epoch;
    state.last_max_track_id = state.last_max_track_id.max(bundle.max_track_id);
    state.last_origin_sig = orig_sig;
    state.last_hm_sig = hm_sig;
    if reason == SyncReason::Bedtime {
        state.last_bedtime_date = today.clone();
    }
    state.save(&cfg.state_path())?;

    status.last_sync_epoch = now_epoch;
    status.uploaded_daily = uploaded_daily;
    status.uploaded_sports = uploaded_sports;
    status.total_days_synced = state.daily_hashes.len();
    status.total_sports_synced = state.sport_hashes.len();
    status.last_result = if changed {
        format!("ok_uploaded_{}d_{}s", uploaded_daily, uploaded_sports)
    } else {
        "ok_no_changes".to_string()
    };
    status.save(&cfg.status_path())?;

    append_log(
        &log_path,
        &format!(
            "sync done ({}): {} | sleep_finalized={} ({}) tst={}m score={} hrv={:?} readiness={:?}",
            reason.as_str(),
            status.last_result,
            status.today_sleep_finalized,
            status.today_sleep_reason,
            status.today_sleep_tst_min,
            status.today_sleep_score,
            status.today_sleep_hrv,
            status.today_readiness
        ),
    );

    Ok(status)
}

fn parse_hhmm(s: &str) -> (u32, u32) {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() == 2 {
        if let (Ok(h), Ok(m)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
            if h < 24 && m < 60 {
                return (h, m);
            }
        }
    }
    (22, 30)
}

fn past_bedtime(bedtime_hhmm: &str) -> bool {
    let (bh, bm) = parse_hhmm(bedtime_hhmm);
    let now = Local::now();
    (now.hour(), now.minute()) >= (bh, bm)
}

struct InotifyWatch {
    fd: i32,
}

impl InotifyWatch {
    fn open(dir: &Path) -> Result<Self, String> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err("inotify_init1 failed".to_string());
        }
        let real_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let cpath = CString::new(real_dir.to_string_lossy().as_bytes())
            .map_err(|_| "invalid dir path".to_string())?;
        // Include IN_MODIFY so live SQLite WAL appends (without close) wake us immediately;
        // the 30s debounce loop coalesces bursts cleanly.
        let mask = libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE;
        let wd = unsafe { libc::inotify_add_watch(fd, cpath.as_ptr(), mask) };
        if wd < 0 {
            unsafe { libc::close(fd) };
            return Err(format!("inotify_add_watch({}) failed", real_dir.display()));
        }
        Ok(Self { fd })
    }

    /// Block efficiently in kernel poll() until a relevant Zepp DB write occurs or timeout_ms expires.
    fn wait_db_event(&self, timeout_ms: i32) -> Vec<String> {
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc <= 0 || (pfd.revents & libc::POLLIN) == 0 {
            return Vec::new();
        }
        self.drain_relevant()
    }

    fn drain_relevant(&self) -> Vec<String> {
        let mut buf = [0u8; 8192];
        let mut hits = Vec::new();
        loop {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut _, buf.len()) };
            if n <= 0 {
                break;
            }
            let n = n as usize;
            let mut off = 0usize;
            while off + std::mem::size_of::<libc::inotify_event>() <= n {
                let ev = unsafe { &*(buf.as_ptr().add(off) as *const libc::inotify_event) };
                let name_off = off + std::mem::size_of::<libc::inotify_event>();
                let name_len = ev.len as usize;
                if name_off + name_len <= n && name_len > 0 {
                    let slice = &buf[name_off..name_off + name_len];
                    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                    if let Ok(fname) = std::str::from_utf8(&slice[..end]) {
                        if fname.starts_with("origin_db_")
                            || fname.starts_with("HealthMatrix_")
                            || fname.starts_with("RestHeartDb")
                        {
                            let s = fname.to_string();
                            if !hits.contains(&s) {
                                hits.push(s);
                            }
                        }
                    }
                }
                off = name_off + name_len;
            }
        }
        hits
    }
}

impl Drop for InotifyWatch {
    fn drop(&mut self) {
        unsafe { libc::close(self.fd) };
    }
}

pub fn run_daemon(config_path: &Path) -> Result<(), String> {
    cleanup_stale_snapshots();
    let cfg = Config::load(config_path)?;
    fs::create_dir_all(&cfg.data_dir)
        .map_err(|e| format!("mkdir {}: {}", cfg.data_dir, e))?;

    let _daemon_lock = FileLock::acquire(&cfg.daemon_lock_path(), true)
        .map_err(|_| "another zepp-sync daemon is already running".to_string())?;

    let pid_str = format!("{}\n", std::process::id());
    let _ = fs::write(cfg.pid_path(), pid_str);

    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGUSR1, on_sigusr1 as *const () as usize);
        libc::signal(libc::SIGTERM, on_term as *const () as usize);
        libc::signal(libc::SIGINT, on_term as *const () as usize);
    }

    let log_path = cfg.log_path();
    append_log(
        &log_path,
        &format!(
            "zepp-sync daemon started (pid={}, debounce={}s, daytime_interval={}s, bedtime={})",
            std::process::id(),
            cfg.debounce_sec,
            cfg.daytime_interval_sec,
            cfg.bedtime_sync
        ),
    );

    // Wait gracefully for Android FBE unlock (/data/data decrypted) after boot-completed
    let paths = loop {
        if STOP_SIGNAL.load(Ordering::SeqCst) {
            append_log(&log_path, "daemon stopped during boot wait");
            return Ok(());
        }
        if let Ok(p) = ZeppPaths::discover(Path::new(&cfg.zepp_dir)) {
            if p.is_decrypted() {
                break p;
            }
        }
        thread::sleep(Duration::from_secs(10));
    };

    append_log(
        &log_path,
        &format!(
            "Zepp DB ready: origin={}, hm={}",
            paths.origin_db.display(),
            paths.health_matrix_db.display()
        ),
    );

    let mut watcher = InotifyWatch::open(&paths.db_dir).ok();
    if watcher.is_some() {
        append_log(&log_path, "inotify watch attached (zero-polling idle)");
    } else {
        append_log(&log_path, "inotify unavailable, using fallback polling");
    }

    // Backoff state for offline retries
    let mut retry_delay_sec: u64 = 0;
    let mut next_retry_at: Option<Instant> = None;
    let mut pending_reason: Option<(SyncReason, bool)> = None;
    let mut last_fallback_check = Instant::now();

    // Perform an initial check right after startup (if first run, does initial backfill!)
    let mut need_eval = true;
    let mut manual_requested = false;
    let mut manual_backfill = false;

    while !STOP_SIGNAL.load(Ordering::SeqCst) {
        // Reload config on each wake so WebUI edits take effect immediately without restart!
        let cfg = Config::load(config_path).unwrap_or_else(|_| cfg.clone());

        // Check manual trigger file (written by WebUI / action.sh)
        if cfg.trigger_path().exists() {
            let content = fs::read_to_string(cfg.trigger_path()).unwrap_or_default();
            let _ = fs::remove_file(cfg.trigger_path());
            manual_requested = true;
            manual_backfill = content.contains("backfill");
            need_eval = true;
        }
        if MANUAL_SIGNAL.swap(false, Ordering::SeqCst) {
            manual_requested = true;
            need_eval = true;
        }

        // Check if retry timer fired
        if let Some(at) = next_retry_at {
            if Instant::now() >= at {
                next_retry_at = None;
                need_eval = true;
            }
        }

        // Check if fallback timer elapsed (default every 2h)
        if last_fallback_check.elapsed() >= Duration::from_secs(cfg.fallback_poll_sec.max(300)) {
            last_fallback_check = Instant::now();
            need_eval = true;
        }

        if need_eval {
            need_eval = false;
            let result = if manual_requested {
                let bf = manual_backfill;
                manual_requested = false;
                manual_backfill = false;
                run_sync_once(
                    &cfg,
                    if bf {
                        SyncReason::ManualBackfill
                    } else {
                        SyncReason::Manual
                    },
                    bf,
                    bf,
                    false,
                )
            } else if let Some((pr, req_settle)) = pending_reason.take() {
                run_sync_once(&cfg, pr, false, false, req_settle)
            } else {
                evaluate_and_sync(&cfg, &paths)
            };

            match result {
                Ok(_) => {
                    retry_delay_sec = 0;
                    next_retry_at = None;
                    pending_reason = None;
                }
                Err(e) => {
                    append_log(&log_path, &format!("sync error (will retry): {}", e));
                    let mut st = fs::read_to_string(cfg.status_path())
                        .ok()
                        .and_then(|s| serde_json::from_str::<StatusReport>(&s).ok())
                        .unwrap_or_default();
                    st.updated_at = Local::now().timestamp();
                    st.last_result = "error".to_string();
                    st.last_error = e;
                    let _ = st.save(&cfg.status_path());

                    retry_delay_sec = match retry_delay_sec {
                        0 => 120,
                        120 => 300,
                        _ => 900,
                    };
                    next_retry_at = Some(Instant::now() + Duration::from_secs(retry_delay_sec));
                    if pending_reason.is_none() {
                        pending_reason = Some((SyncReason::DaytimePeriodic, false));
                    }
                }
            }
        }

        if STOP_SIGNAL.load(Ordering::SeqCst) {
            break;
        }

        // Sleep cleanly inside kernel poll() (max 60s chunk so trigger_now/bedtime stays responsive)
        let poll_ms: i32 = 60_000;
        let mut ev_files = if let Some(ref w) = watcher {
            w.wait_db_event(poll_ms)
        } else {
            thread::sleep(Duration::from_secs(60));
            Vec::new()
        };

        if !ev_files.is_empty() {
            // Debounce Zepp's burst of multi-table writes (default 30s)
            let debounce_end = Instant::now() + Duration::from_secs(cfg.debounce_sec);
            while Instant::now() < debounce_end && !STOP_SIGNAL.load(Ordering::SeqCst) {
                let rem = debounce_end
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .min(2000) as i32;
                if let Some(ref w) = watcher {
                    for f in w.wait_db_event(rem.max(100)) {
                        if !ev_files.contains(&f) {
                            ev_files.push(f);
                        }
                    }
                } else {
                    thread::sleep(Duration::from_millis(rem.max(100) as u64));
                }
            }
            append_log(
                &log_path,
                &format!("inotify event coalesced ({}s): [{}]", cfg.debounce_sec, ev_files.join(", ")),
            );
            need_eval = true;
        } else {
            // Re-attach watcher if Zepp recreated databases dir (app update)
            if watcher.is_none() {
                watcher = InotifyWatch::open(&paths.db_dir).ok();
            }
            // Check bedtime trigger even if no fresh inotify event in the last minute
            let state = SyncState::load(&cfg.state_path());
            let today = Local::now().format("%Y-%m-%d").to_string();
            if state.last_bedtime_date != today && past_bedtime(&cfg.bedtime_sync) {
                need_eval = true;
            }
        }
    }

    let _ = fs::remove_file(cfg.pid_path());
    cleanup_stale_snapshots();
    append_log(&log_path, "zepp-sync daemon exited cleanly");
    Ok(())
}

/// Decides whether a full HealthMatrix copy + sync is warranted right now,
/// using ONLY a lightweight 7 MB origin_db probe first!
fn evaluate_and_sync(cfg: &Config, paths: &ZeppPaths) -> Result<StatusReport, String> {
    let state = SyncState::load(&cfg.state_path());
    let log_path = cfg.log_path();
    let today = Local::now().format("%Y-%m-%d").to_string();
    let now_epoch = Local::now().timestamp();

    // 0. First run ever -> initial backfill
    if state.daily_hashes.is_empty() {
        append_log(&log_path, "first run detected: starting full historical backfill");
        return run_sync_once(cfg, SyncReason::InitialBackfill, true, false, false);
    }

    let (orig_sig, hm_sig) = paths.file_signatures();
    let files_changed = orig_sig != state.last_origin_sig || hm_sig != state.last_hm_sig;

    // If neither origin_db nor HealthMatrix changed at all since last sync -> zero-work skip!
    let want_bedtime = state.last_bedtime_date != today && past_bedtime(&cfg.bedtime_sync);
    if !files_changed && !want_bedtime {
        return Ok(StatusReport::default());
    }

    // Fast 7 MB probe on origin_db ONLY (never copies 224 MB HealthMatrix unnecessarily!)
    let probe = probe_origin_fast(paths, &today)?;

    let sleep_not_yet_finalized_today =
        state.today_date != today || !state.today_sleep_finalized;
    let sleep_revised_today = state.today_date == today
        && state.today_sleep_finalized
        && probe.has_main_sleep
        && probe.sleep_digest != state.today_sleep_digest;

    // Priority 1: Morning sleep settlement (or nap/back-to-sleep revision) -> IMMEDIATE check!
    if probe.has_main_sleep && (sleep_not_yet_finalized_today || sleep_revised_today) {
        return run_sync_once(cfg, SyncReason::MorningSleep, false, false, true);
    }

    // Priority 2: New workout recorded -> IMMEDIATE sync!
    if probe.max_track_id > state.last_max_track_id {
        return run_sync_once(cfg, SyncReason::NewSport, false, false, false);
    }

    // Priority 3: Bedtime fixed sync point (once per evening, e.g. 22:30)
    if want_bedtime {
        return run_sync_once(cfg, SyncReason::Bedtime, false, false, false);
    }

    // Priority 4: Low-frequency daytime throttle (default every 2 hours)
    let elapsed = now_epoch - state.last_sync_epoch;
    if files_changed && elapsed >= cfg.daytime_interval_sec as i64 {
        return run_sync_once(cfg, SyncReason::DaytimePeriodic, false, false, false);
    }

    append_log(
        &log_path,
        &format!(
            "eval skip: files_changed={} has_sleep={} sleep_finalized_today={} elapsed={}s/{}s bedtime_done={}",
            files_changed,
            probe.has_main_sleep,
            !sleep_not_yet_finalized_today,
            elapsed,
            cfg.daytime_interval_sec,
            state.last_bedtime_date == today
        ),
    );

    Ok(StatusReport::default())
}

/// Pure read-only preview of what `evaluate_and_sync` would decide right now (for Debug UI).
pub fn preview_decision(cfg: &Config, paths: &ZeppPaths) -> serde_json::Value {
    let state = SyncState::load(&cfg.state_path());
    let today = Local::now().format("%Y-%m-%d").to_string();
    let now_epoch = Local::now().timestamp();

    let (orig_sig, hm_sig) = paths.file_signatures();
    let files_changed = orig_sig != state.last_origin_sig || hm_sig != state.last_hm_sig;
    let want_bedtime = state.last_bedtime_date != today && past_bedtime(&cfg.bedtime_sync);
    let elapsed = now_epoch - state.last_sync_epoch;

    let t0 = Instant::now();
    let probe = probe_origin_fast(paths, &today);
    let probe_ms = t0.elapsed().as_millis() as u64;

    let (action, detail, probe_json) = match probe {
        Err(e) => ("error".to_string(), e, serde_json::json!(null)),
        Ok(p) => {
            let sleep_not_yet = state.today_date != today || !state.today_sleep_finalized;
            let sleep_revised = state.today_date == today
                && state.today_sleep_finalized
                && p.has_main_sleep
                && p.sleep_digest != state.today_sleep_digest;
            let (act, det) = if state.daily_hashes.is_empty() {
                ("initial_backfill", "state 为空，将执行首次全量回填".to_string())
            } else if !files_changed && !want_bedtime {
                ("skip", "数据库签名无变化且未到睡前同步点".to_string())
            } else if p.has_main_sleep && (sleep_not_yet || sleep_revised) {
                (
                    "morning_sleep_gate",
                    if sleep_revised {
                        "今日睡眠摘要变化（回笼觉/午睡修订），进入完整度门控检查".to_string()
                    } else {
                        "检测到今日主睡眠且尚未结算上传，进入 WakeCharge+Readiness 门控检查".to_string()
                    },
                )
            } else if p.max_track_id > state.last_max_track_id {
                (
                    "new_sport",
                    format!("检测到新运动 TRACKID={} > {}", p.max_track_id, state.last_max_track_id),
                )
            } else if want_bedtime {
                ("bedtime", format!("已到达睡前同步时刻 {}", cfg.bedtime_sync))
            } else if files_changed && elapsed >= cfg.daytime_interval_sec as i64 {
                (
                    "daytime_periodic",
                    format!("距上次同步已 {}s >= {}s 且库有变化", elapsed, cfg.daytime_interval_sec),
                )
            } else {
                (
                    "throttled_skip",
                    format!(
                        "白天低频节流中（距上次同步 {}s / 间隔 {}s）",
                        elapsed, cfg.daytime_interval_sec
                    ),
                )
            };
            (
                act.to_string(),
                det,
                serde_json::json!({
                    "has_main_sleep": p.has_main_sleep,
                    "sleep_digest": p.sleep_digest,
                    "max_track_id": p.max_track_id,
                    "probe_ms": probe_ms,
                }),
            )
        }
    };

    serde_json::json!({
        "today": today,
        "action": action,
        "detail": detail,
        "files_changed": files_changed,
        "elapsed_since_last_sync_sec": elapsed,
        "daytime_interval_sec": cfg.daytime_interval_sec,
        "want_bedtime": want_bedtime,
        "origin_probe": probe_json,
    })
}

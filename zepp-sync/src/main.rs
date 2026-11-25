mod config;
mod daemon;
mod extract;
mod snap;
mod webdav;

use base64::Engine;
use config::{Config, StatusReport, SyncState, DEFAULT_CONFIG_PATH};
use daemon::{preview_decision, run_daemon, run_sync_once, SyncReason};
use extract::{extract_bundle, sha256_hex16, ZeppPaths};
use serde_json::{json, Value};
use snap::{cleanup_stale_snapshots, is_sqlite_readable, storage_diagnostics};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;
use webdav::{gzip_bytes, Manifest, WebDavClient};

fn usage() {
    eprintln!(
        "Usage: zepp-sync <command> [options]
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
  export-dir --zepp-dir PATH --out-dir PATH [--days N | --all]"
    );
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn daemon_pid(cfg: &Config) -> Option<i32> {
    let txt = fs::read_to_string(cfg.pid_path()).ok()?;
    let pid: i32 = txt.trim().parse().ok()?;
    if pid <= 1 {
        return None;
    }
    let cmd = fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
    if cmd.windows(9).any(|w| w == b"zepp-sync") {
        Some(pid)
    } else {
        None
    }
}

fn daemon_rss_kb(pid: i32) -> Option<u64> {
    let txt = fs::read_to_string(format!("/proc/{}/status", pid)).ok()?;
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

fn file_meta_json(p: &Path) -> Value {
    let mut obj = json!({
        "path": p.display().to_string(),
        "exists": p.is_file(),
    });
    if let Ok(m) = fs::metadata(p) {
        let mt = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        obj["size_bytes"] = json!(m.len());
        obj["mtime_epoch"] = json!(mt);
        obj["sqlite_header_ok"] = json!(is_sqlite_readable(p));
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut os = p.as_os_str().to_os_string();
        os.push(suffix);
        let cp = PathBuf::from(os);
        if let Ok(m) = fs::metadata(&cp) {
            obj[format!("size{}", suffix)] = json!(m.len());
        }
    }
    obj
}

fn cmd_diag(cfg_path: &Path, args: &[String]) -> Result<(), String> {
    let mut cfg = Config::load(cfg_path).unwrap_or_default();
    if let Some(zd) = arg_val(args, "--zepp-dir") {
        cfg.zepp_dir = zd;
    }
    let pid = daemon_pid(&cfg);
    let rss_kb = pid.and_then(daemon_rss_kb);
    let log_size = fs::metadata(cfg.log_path()).map(|m| m.len()).unwrap_or(0);
    let uid = unsafe { libc::geteuid() };

    let storage_before = storage_diagnostics();
    let paths_res = ZeppPaths::discover(Path::new(&cfg.zepp_dir));

    let (db_info, decision, latest_days, extract_ms, err) = match paths_res {
        Err(e) => (json!(null), json!(null), json!([]), 0u64, Some(e)),
        Ok(paths) => {
            let (orig_sig, hm_sig) = paths.file_signatures();
            let sports_files_cnt = fs::read_dir(&paths.sports_dir)
                .map(|rd| rd.flatten().count())
                .unwrap_or(0);
            let db_j = json!({
                "decrypted": paths.is_decrypted(),
                "origin_db": file_meta_json(&paths.origin_db),
                "health_matrix_db": file_meta_json(&paths.health_matrix_db),
                "rest_heart_db": paths.rest_heart_db.as_ref().map(|p| file_meta_json(p)),
                "phndata_db": paths.phndata_db.as_ref().map(|p| file_meta_json(p)),
                "sports_detail_files": sports_files_cnt,
                "origin_sig": orig_sig,
                "hm_sig": hm_sig,
            });
            let dec = preview_decision(&cfg, &paths);
            let t0 = Instant::now();
            match extract_bundle(&paths, Some(3), None, cfg.sleep_fallback_min) {
                Ok(b) => {
                    let ms = t0.elapsed().as_millis() as u64;
                    let summaries: Vec<Value> = b
                        .daily
                        .iter()
                        .map(|d| {
                            let raw = serde_json::to_vec(d).unwrap_or_default();
                            let gz = gzip_bytes(&raw).unwrap_or_default();
                            let max_cad = d.activity_minute.iter().map(|x| x[1]).max().unwrap_or(0);
                            json!({
                                "date": d.date,
                                "sleep_finalized": d.sleep_finalized,
                                "sleep_finalized_reason": d.sleep_finalized_reason,
                                "sleep_digest": d.sleep_digest,
                                "wake_charge_at": d.wake_charge_at,
                                "sleep_start": d.sleep.start,
                                "sleep_stop": d.sleep.stop,
                                "tst_min": d.sleep.deep + d.sleep.light + d.sleep.rem,
                                "deep_min": d.sleep.deep,
                                "light_min": d.sleep.light,
                                "rem_min": d.sleep.rem,
                                "wake_min": d.sleep.wake,
                                "sleep_score": d.sleep.score,
                                "nap_segments": d.sleep.naps.len(),
                                "steps": d.activity.steps,
                                "max_cadence_spm": max_cad,
                                "hr_minutes": d.heartrate_auto.len(),
                                "resp_minutes": d.extended.sleep_resp_rate.len(),
                                "hrv_minutes": d.extended.sleep_hrv_rmssd.len(),
                                "spo2_points": d.extended.spo2_auto.len(),
                                "stress_points": d.extended.stress.len(),
                                "biocharge_points": d.extended.biocharge.as_ref().map(|x| x.series.len()).unwrap_or(0),
                                "readiness_score": d.extended.readiness.as_ref().and_then(|r| r.score),
                                "sleep_hrv": d.extended.readiness.as_ref().and_then(|r| r.sleep_hrv),
                                "skin_temp_c": d.extended.readiness.as_ref().and_then(|r| r.skin_temp_c100).map(|v| v / 100.0),
                                "sleep_rhr": d.extended.readiness.as_ref().and_then(|r| r.sleep_rhr),
                                "json_bytes": raw.len(),
                                "gzip_bytes": gz.len(),
                            })
                        })
                        .collect();
                    (db_j, dec, json!(summaries), ms, None)
                }
                Err(e) => (db_j, dec, json!([]), t0.elapsed().as_millis() as u64, Some(e)),
            }
        }
    };

    // Re-check snapshot storage AFTER extraction to prove zero leftovers!
    let storage_after = storage_diagnostics();

    let out = json!({
        "timestamp": chrono::Local::now().to_rfc3339(),
        "env": {
            "euid": uid,
            "arch": env::consts::ARCH,
            "os": env::consts::OS,
            "daemon_running": pid.is_some(),
            "daemon_pid": pid,
            "daemon_rss_kb": rss_kb,
            "log_size_bytes": log_size,
            "config_path": cfg_path.display().to_string(),
            "configured": !cfg.webdav_user.is_empty() && !cfg.webdav_pass.is_empty(),
        },
        "storage_before": storage_before,
        "storage_after": storage_after,
        "databases": db_info,
        "decision_preview": decision,
        "extract_3d_ms": extract_ms,
        "extract_error": err,
        "latest_3_days": latest_days,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn cmd_test_webdav(cfg_path: &Path, write_probe: bool) -> Result<(), String> {
    let cfg = Config::load(cfg_path)?;
    if cfg.webdav_user.is_empty() || cfg.webdav_pass.is_empty() {
        return Err("WebDAV credentials not configured yet".to_string());
    }
    let mut dav = WebDavClient::new(
        &cfg.webdav_url,
        &cfg.webdav_user,
        &cfg.webdav_pass,
        &cfg.remote_prefix,
        cfg.force_ipv4,
    );
    let rep = dav.diagnose(cfg.force_ipv4, write_probe);
    println!(
        "{}",
        serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn cmd_dry_run(cfg_path: &Path, args: &[String]) -> Result<(), String> {
    let mut cfg = Config::load(cfg_path).unwrap_or_default();
    if let Some(zd) = arg_val(args, "--zepp-dir") {
        cfg.zepp_dir = zd;
    }
    let days = arg_val(args, "--days")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(cfg.window_days);

    let paths = ZeppPaths::discover(Path::new(&cfg.zepp_dir))?;
    let state = SyncState::load(&cfg.state_path());

    let t0 = Instant::now();
    let bundle = extract_bundle(&paths, Some(days), Some(state.last_max_track_id), cfg.sleep_fallback_min)?;
    let extract_ms = t0.elapsed().as_millis() as u64;

    let meta_bytes = serde_json::to_vec(&bundle.meta).map_err(|e| e.to_string())?;
    let meta_sha = sha256_hex16(&meta_bytes);
    let meta_changed = meta_sha != state.meta_sha256;

    let mut day_items = Vec::new();
    let mut would_upload_bytes = 0usize;
    for d in &bundle.daily {
        let raw = serde_json::to_vec(d).map_err(|e| e.to_string())?;
        let sha = sha256_hex16(&raw);
        let gz = gzip_bytes(&raw)?;
        let prev = state
            .daily_hashes
            .get(&d.date)
            .map(|e| e.sha256.as_str())
            .unwrap_or("");
        let changed = sha != prev;
        if changed {
            would_upload_bytes += gz.len();
        }
        day_items.push(json!({
            "date": d.date,
            "would_upload": changed,
            "sha256": sha,
            "prev_sha256": prev,
            "sleep_finalized": d.sleep_finalized,
            "sleep_finalized_reason": d.sleep_finalized_reason,
            "gzip_bytes": gz.len(),
        }));
    }

    let mut sport_items = Vec::new();
    for sp in &bundle.sports {
        let key = sp.track_id.to_string();
        let raw = serde_json::to_vec(sp).map_err(|e| e.to_string())?;
        let sha = sha256_hex16(&raw);
        let gz = gzip_bytes(&raw)?;
        let prev = state
            .sport_hashes
            .get(&key)
            .map(|e| e.sha256.as_str())
            .unwrap_or("");
        let changed = sha != prev;
        if changed {
            would_upload_bytes += gz.len();
        }
        sport_items.push(json!({
            "track_id": sp.track_id,
            "date": sp.date,
            "type": sp.sport_type,
            "would_upload": changed,
            "gzip_bytes": gz.len(),
        }));
    }

    let snap_after = storage_diagnostics();
    let out = json!({
        "dry_run": true,
        "extract_ms": extract_ms,
        "meta_changed": meta_changed,
        "meta_bytes": meta_bytes.len(),
        "would_upload_bytes": would_upload_bytes,
        "daily": day_items,
        "sports": sport_items,
        "stale_snapshots_after": snap_after["stale_snapshot_count"],
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn cmd_inspect_day(cfg_path: &Path, args: &[String]) -> Result<(), String> {
    let mut cfg = Config::load(cfg_path).unwrap_or_default();
    if let Some(zd) = arg_val(args, "--zepp-dir") {
        cfg.zepp_dir = zd;
    }
    let target_date = arg_val(args, "--date")
        .unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string());

    let paths = ZeppPaths::discover(Path::new(&cfg.zepp_dir))?;
    // Extract recent 14 days first (fast); fall back to full if older date requested
    let bundle = extract_bundle(&paths, Some(14), None, cfg.sleep_fallback_min)?;
    let found = bundle
        .daily
        .iter()
        .find(|d| d.date == target_date)
        .cloned()
        .or_else(|| {
            let full = extract_bundle(&paths, None, None, cfg.sleep_fallback_min).ok()?;
            full.daily.into_iter().find(|d| d.date == target_date)
        })
        .ok_or_else(|| format!("date {} not found in DATE_DATA", target_date))?;

    // Return full structured overview (truncate huge minute arrays to sample + counts for readable WebUI output)
    let max_cad = found.activity_minute.iter().map(|x| x[1]).max().unwrap_or(0);
    let gt127_mins = found.activity_minute.iter().filter(|x| x[1] >= 128).count();
    let hr_first = found.heartrate_auto.first().copied();
    let hr_last = found.heartrate_auto.last().copied();
    let out = json!({
        "date": found.date,
        "tz_offset": found.tz_offset,
        "sleep_finalized": found.sleep_finalized,
        "sleep_finalized_reason": found.sleep_finalized_reason,
        "sleep_digest": found.sleep_digest,
        "wake_charge_at": found.wake_charge_at,
        "activity": found.activity,
        "activity_stages_count": found.activity_stage.len(),
        "activity_minute_summary": {
            "nonzero_minutes": found.activity_minute.len(),
            "max_cadence_spm": max_cad,
            "vigorous_ge128_minutes": gt127_mins,
        },
        "heartrate_auto_summary": {
            "minutes": found.heartrate_auto.len(),
            "first": hr_first,
            "last": hr_last,
        },
        "sleep": {
            "deep": found.sleep.deep,
            "light": found.sleep.light,
            "rem": found.sleep.rem,
            "wake": found.sleep.wake,
            "tst": found.sleep.deep + found.sleep.light + found.sleep.rem,
            "start": found.sleep.start,
            "stop": found.sleep.stop,
            "score": found.sleep.score,
            "wake_count": found.sleep.wake_count,
            "on_bed_offset": found.sleep.on_bed_offset,
            "out_bed_offset": found.sleep.out_bed_offset,
            "fall_asleep_min": found.sleep.fall_asleep_min,
            "lazy_bed_min": found.sleep.lazy_bed_min,
            "stage_segments": found.sleep.stages.len(),
            "nap_segments": found.sleep.naps,
        },
        "extended": {
            "readiness": found.extended.readiness,
            "spo2_odi": found.extended.spo2_odi,
            "spo2_auto_count": found.extended.spo2_auto.len(),
            "resp_min": found.extended.resp_min,
            "resp_avg": found.extended.resp_avg,
            "resp_max": found.extended.resp_max,
            "sleep_resp_rate_count": found.extended.sleep_resp_rate.len(),
            "sleep_hrv_rmssd_count": found.extended.sleep_hrv_rmssd.len(),
            "stress_count": found.extended.stress.len(),
            "biocharge_summary": found.extended.biocharge.as_ref().map(|b| json!({
                "wake_charge": b.wake_charge,
                "physical_wake": b.physical_wake,
                "mental_wake": b.mental_wake,
                "max_charge": b.max_charge,
                "min_charge": b.min_charge,
                "consumption": b.consumption,
                "series_points": b.series.len(),
            })),
            "pai": found.extended.pai,
            "training_load": found.extended.training_load,
            "vo2max": found.extended.vo2max,
            "rest_hr": found.extended.rest_hr,
            "exertion": found.extended.exertion,
        }
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn cmd_logs(cfg_path: &Path, args: &[String]) -> Result<(), String> {
    let cfg = Config::load(cfg_path).unwrap_or_default();
    if has_flag(args, "--clear") {
        let _ = fs::write(cfg.log_path(), b"");
        println!("Logs cleared");
        return Ok(());
    }
    let lines_n = arg_val(args, "--lines")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(200);
    let txt = fs::read_to_string(cfg.log_path()).unwrap_or_default();
    let tail: Vec<&str> = txt
        .lines()
        .rev()
        .take(lines_n)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    println!("{}", tail.join("\n"));
    Ok(())
}

fn cmd_reset_state(cfg_path: &Path) -> Result<(), String> {
    let cfg = Config::load(cfg_path).unwrap_or_default();
    let _ = fs::remove_file(cfg.state_path());
    let _ = fs::remove_file(cfg.status_path());
    let removed = cleanup_stale_snapshots();
    println!(
        "State reset (config.json preserved; removed {} stale snapshots)",
        removed
    );
    Ok(())
}

fn cmd_export_dir(args: &[String]) -> Result<(), String> {
    let zepp_dir = arg_val(args, "--zepp-dir").ok_or("--zepp-dir required")?;
    let out_dir = arg_val(args, "--out-dir").ok_or("--out-dir required")?;
    let window = if has_flag(args, "--all") {
        None
    } else {
        let n = arg_val(args, "--days")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(3);
        Some(n)
    };

    cleanup_stale_snapshots();
    let paths = ZeppPaths::discover(Path::new(&zepp_dir))?;
    let bundle = extract_bundle(&paths, window, None, 45)?;

    let out = PathBuf::from(&out_dir);
    fs::create_dir_all(out.join("daily")).map_err(|e| e.to_string())?;
    fs::create_dir_all(out.join("sports")).map_err(|e| e.to_string())?;

    let meta_bytes = serde_json::to_vec_pretty(&bundle.meta).map_err(|e| e.to_string())?;
    let meta_sha = sha256_hex16(&meta_bytes);
    fs::write(out.join("meta.json"), &meta_bytes).map_err(|e| e.to_string())?;

    let now_epoch = chrono::Local::now().timestamp();
    let mut daily_map = BTreeMap::new();
    let mut total_gz_daily = 0usize;
    for d in &bundle.daily {
        let raw = serde_json::to_vec(d).map_err(|e| e.to_string())?;
        let sha = sha256_hex16(&raw);
        let gz = gzip_bytes(&raw)?;
        total_gz_daily += gz.len();
        fs::write(out.join("daily").join(format!("{}.json.gz", d.date)), &gz)
            .map_err(|e| e.to_string())?;
        daily_map.insert(
            d.date.clone(),
            config::DailyStateEntry {
                sha256: sha,
                sleep_finalized: d.sleep_finalized,
                updated_at: now_epoch,
            },
        );
    }

    let mut sport_map = BTreeMap::new();
    let mut total_gz_sport = 0usize;
    for sp in &bundle.sports {
        let raw = serde_json::to_vec(sp).map_err(|e| e.to_string())?;
        let sha = sha256_hex16(&raw);
        let gz = gzip_bytes(&raw)?;
        total_gz_sport += gz.len();
        fs::write(
            out.join("sports").join(format!("{}.json.gz", sp.track_id)),
            &gz,
        )
        .map_err(|e| e.to_string())?;
        sport_map.insert(
            sp.track_id.to_string(),
            config::SportStateEntry {
                sha256: sha,
                date: sp.date.clone(),
                sport_type: sp.sport_type,
            },
        );
    }

    let latest = bundle.daily.last();
    let manifest = Manifest {
        schema_version: 1,
        user_id: bundle.meta.user.user_id.clone(),
        device_sn: bundle.meta.device_sn.clone(),
        updated_at: now_epoch,
        today: latest.map(|d| d.date.clone()).unwrap_or_default(),
        today_sleep_finalized: latest.map(|d| d.sleep_finalized).unwrap_or(false),
        today_sleep_reason: latest
            .map(|d| d.sleep_finalized_reason.clone())
            .unwrap_or_default(),
        today_sleep_digest: latest.map(|d| d.sleep_digest.clone()).unwrap_or_default(),
        today_sleep_end: latest.map(|d| d.sleep.stop).unwrap_or(0),
        today_wake_charge_at: latest.map(|d| d.wake_charge_at).unwrap_or(0),
        meta_sha256: meta_sha,
        daily: daily_map,
        sports: sport_map,
    };
    fs::write(
        out.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;

    println!(
        "Exported {} days ({:.1} KiB gz) + {} sports ({:.1} KiB gz) -> {}",
        bundle.daily.len(),
        total_gz_daily as f64 / 1024.0,
        bundle.sports.len(),
        total_gz_sport as f64 / 1024.0,
        out.display()
    );
    if let Some(ld) = latest {
        println!(
            "Latest day {}: sleep_finalized={} ({}) tst={}m score={} hrv={:?} readiness={:?} wake_charge={:?}",
            ld.date,
            ld.sleep_finalized,
            ld.sleep_finalized_reason,
            ld.sleep.deep + ld.sleep.light + ld.sleep.rem,
            ld.sleep.score,
            ld.extended.readiness.as_ref().and_then(|r| r.sleep_hrv),
            ld.extended.readiness.as_ref().and_then(|r| r.score),
            ld.extended.biocharge.as_ref().and_then(|b| b.wake_charge),
        );
    }
    Ok(())
}

fn cmd_status(cfg_path: &Path) -> Result<(), String> {
    let cfg = Config::load(cfg_path).unwrap_or_default();
    let pid = daemon_pid(&cfg);
    let rss_kb = pid.and_then(daemon_rss_kb);
    let status: StatusReport = fs::read_to_string(cfg.status_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let state = SyncState::load(&cfg.state_path());
    let logs: Vec<String> = fs::read_to_string(cfg.log_path())
        .unwrap_or_default()
        .lines()
        .rev()
        .take(35)
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();

    let out = json!({
        "daemon_running": pid.is_some(),
        "daemon_pid": pid,
        "daemon_rss_kb": rss_kb,
        "configured": !cfg.webdav_user.is_empty() && !cfg.webdav_pass.is_empty(),
        "config": {
            "webdav_url": cfg.webdav_url,
            "webdav_user": cfg.webdav_user,
            "has_password": !cfg.webdav_pass.is_empty(),
            "remote_prefix": cfg.remote_prefix,
            "window_days": cfg.window_days,
            "daytime_interval_sec": cfg.daytime_interval_sec,
            "bedtime_sync": cfg.bedtime_sync,
            "force_ipv4": cfg.force_ipv4,
        },
        "status": status,
        "state_summary": {
            "days_synced": state.daily_hashes.len(),
            "sports_synced": state.sport_hashes.len(),
            "today_date": state.today_date,
            "today_sleep_finalized": state.today_sleep_finalized,
        },
        "logs": logs,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn cmd_set_config(cfg_path: &Path, b64: &str) -> Result<(), String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|e| format!("invalid base64: {}", e))?;
    let patch: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("invalid json: {}", e))?;
    let mut cfg = Config::load(cfg_path).unwrap_or_default();
    if let Some(s) = patch.get("webdav_url").and_then(|v| v.as_str()) {
        if !s.trim().is_empty() {
            cfg.webdav_url = s.trim().to_string();
        }
    }
    if let Some(s) = patch.get("webdav_user").and_then(|v| v.as_str()) {
        cfg.webdav_user = s.trim().to_string();
    }
    if let Some(s) = patch.get("webdav_pass").and_then(|v| v.as_str()) {
        if !s.is_empty() {
            cfg.webdav_pass = s.to_string();
        }
    }
    if let Some(s) = patch.get("remote_prefix").and_then(|v| v.as_str()) {
        if !s.trim().is_empty() {
            cfg.remote_prefix = s.trim().trim_matches('/').to_string();
        }
    }
    if let Some(s) = patch.get("bedtime_sync").and_then(|v| v.as_str()) {
        if !s.trim().is_empty() {
            cfg.bedtime_sync = s.trim().to_string();
        }
    }
    if let Some(n) = patch.get("daytime_interval_sec").and_then(|v| v.as_u64()) {
        cfg.daytime_interval_sec = n.max(600);
    }
    if let Some(b) = patch.get("force_ipv4").and_then(|v| v.as_bool()) {
        cfg.force_ipv4 = b;
    }
    cfg.save_private(cfg_path)?;
    println!("Config saved safely (0600) to {}", cfg_path.display());
    Ok(())
}

fn cmd_stop(cfg_path: &Path) -> Result<(), String> {
    let cfg = Config::load(cfg_path).unwrap_or_default();
    if let Some(pid) = daemon_pid(&cfg) {
        unsafe { libc::kill(pid, libc::SIGTERM) };
        for _ in 0..30 {
            if daemon_pid(&cfg).is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        println!("Stopped daemon pid {}", pid);
    } else {
        println!("Daemon not running");
    }
    cleanup_stale_snapshots();
    Ok(())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        usage();
        std::process::exit(2);
    }
    let cmd = args[1].as_str();
    let cfg_path = PathBuf::from(
        arg_val(&args[2..], "--config").unwrap_or_else(|| DEFAULT_CONFIG_PATH.to_string()),
    );

    let res = match cmd {
        "daemon" => run_daemon(&cfg_path),
        "sync-now" => {
            let backfill = has_flag(&args[2..], "--backfill");
            let force = has_flag(&args[2..], "--force");
            Config::load(&cfg_path).and_then(|cfg| {
                run_sync_once(
                    &cfg,
                    if backfill {
                        SyncReason::ManualBackfill
                    } else {
                        SyncReason::Manual
                    },
                    backfill,
                    force,
                    false,
                )
                .map(|st| {
                    println!(
                        "Sync {}: uploaded {} days, {} sports | today={} sleep_finalized={} ({})",
                        st.last_result,
                        st.uploaded_daily,
                        st.uploaded_sports,
                        st.today,
                        st.today_sleep_finalized,
                        st.today_sleep_reason
                    );
                })
            })
        }
        "trigger" => {
            let backfill = has_flag(&args[2..], "--backfill");
            Config::load(&cfg_path).and_then(|cfg| {
                fs::create_dir_all(&cfg.data_dir).map_err(|e| e.to_string())?;
                fs::write(cfg.trigger_path(), if backfill { "backfill" } else { "now" })
                    .map_err(|e| e.to_string())?;
                if let Some(pid) = daemon_pid(&cfg) {
                    unsafe { libc::kill(pid, libc::SIGUSR1) };
                    println!("Signaled daemon pid {}", pid);
                } else {
                    println!("Daemon not running; trigger file queued");
                }
                Ok(())
            })
        }
        "status" => cmd_status(&cfg_path),
        "diag" => cmd_diag(&cfg_path, &args[2..]),
        "test-webdav" => cmd_test_webdav(&cfg_path, has_flag(&args[2..], "--write-probe")),
        "dry-run" => cmd_dry_run(&cfg_path, &args[2..]),
        "inspect-day" => cmd_inspect_day(&cfg_path, &args[2..]),
        "logs" => cmd_logs(&cfg_path, &args[2..]),
        "reset-state" => cmd_reset_state(&cfg_path),
        "set-config" => match arg_val(&args[2..], "--b64") {
            Some(b64) => cmd_set_config(&cfg_path, &b64),
            None => Err("--b64 required".to_string()),
        },
        "stop" => cmd_stop(&cfg_path),
        "export-dir" => cmd_export_dir(&args[2..]),
        _ => {
            usage();
            Err(format!("unknown command: {}", cmd))
        }
    };

    if let Err(e) = res {
        eprintln!("ERROR: {}", e);
        std::process::exit(1);
    }
}

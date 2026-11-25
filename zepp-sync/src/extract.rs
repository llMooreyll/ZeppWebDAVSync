use crate::snap::{is_sqlite_readable, SnapDir};
use chrono::{NaiveDate, NaiveTime};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ZeppPaths {
    pub db_dir: PathBuf,
    pub sports_dir: PathBuf,
    pub origin_db: PathBuf,
    pub health_matrix_db: PathBuf,
    pub rest_heart_db: Option<PathBuf>,
    pub phndata_db: Option<PathBuf>,
}

impl ZeppPaths {
    pub fn discover(zepp_dir: &Path) -> Result<Self, String> {
        let db_dir = zepp_dir.join("databases");
        let sports_dir = zepp_dir.join("files").join("sportsData");
        let rd = fs::read_dir(&db_dir)
            .map_err(|e| format!("read_dir {}: {}", db_dir.display(), e))?;

        let mut origin_db = None;
        let mut health_matrix_db = None;
        let mut rest_heart_db = None;
        let mut phndata_db = None;

        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.ends_with("-wal")
                || name.ends_with("-shm")
                || name.ends_with("-journal")
                || name.ends_with(".lck")
            {
                continue;
            }
            if name.starts_with("origin_db_") && name != "origin_db_default" {
                origin_db = Some(p);
            } else if name.starts_with("HealthMatrix_") && name.ends_with(".db") {
                health_matrix_db = Some(p);
            } else if name == "RestHeartDb" {
                rest_heart_db = Some(p);
            } else if name.starts_with("phndata-") && name.ends_with(".db") {
                phndata_db = Some(p);
            }
        }

        let origin_db =
            origin_db.ok_or_else(|| format!("origin_db_* not found in {}", db_dir.display()))?;
        let health_matrix_db = health_matrix_db
            .ok_or_else(|| format!("HealthMatrix_*.db not found in {}", db_dir.display()))?;

        Ok(Self {
            db_dir,
            sports_dir,
            origin_db,
            health_matrix_db,
            rest_heart_db,
            phndata_db,
        })
    }

    pub fn is_decrypted(&self) -> bool {
        is_sqlite_readable(&self.origin_db) && is_sqlite_readable(&self.health_matrix_db)
    }

    /// Lightweight mtime+size signature without reading file contents.
    pub fn file_signatures(&self) -> (String, String) {
        let sig = |p: &Path| -> String {
            let mut parts = Vec::new();
            for suffix in ["", "-wal", "-journal"] {
                let mut os = p.as_os_str().to_os_string();
                os.push(suffix);
                let cp = PathBuf::from(os);
                if let Ok(m) = fs::metadata(&cp) {
                    let mt = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    parts.push(format!("{}:{}:{}", suffix, m.len(), mt));
                }
            }
            parts.join(",")
        };
        (sig(&self.origin_db), sig(&self.health_matrix_db))
    }
}

#[derive(Debug, Clone)]
pub struct OriginProbe {
    pub has_main_sleep: bool,
    pub sleep_digest: String,
    pub max_track_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetaPayload {
    pub schema_version: u32,
    pub user: UserInfo,
    pub device_sn: String,
    pub body: Vec<BodyRecord>,
    pub heartrate_manual: Vec<ManualHrRecord>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserInfo {
    pub user_id: String,
    pub gender: i64,
    pub height: f64,
    pub weight: f64,
    pub nick_name: String,
    pub avatar: String,
    pub birthday: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BodyRecord {
    pub time_epoch: i64,
    pub weight: f64,
    pub height: f64,
    pub bmi: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualHrRecord {
    pub time_epoch: i64,
    pub heart_rate: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyPayload {
    pub schema_version: u32,
    pub date: String,
    pub tz_offset: i64,
    pub sleep_finalized: bool,
    pub sleep_finalized_reason: String,
    pub sleep_digest: String,
    pub wake_charge_at: i64,
    pub activity: ActivitySummary,
    pub activity_stage: Vec<ActivityStage>,
    pub activity_minute: Vec<[u16; 2]>,
    pub heartrate_auto: Vec<[u16; 2]>,
    pub sleep: SleepSummary,
    pub extended: ExtendedDaily,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActivitySummary {
    pub steps: i64,
    pub distance: i64,
    pub run_distance: i64,
    pub calories: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityStage {
    pub start_min: i64,
    pub stop_min: i64,
    pub distance: i64,
    pub calories: i64,
    pub steps: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SleepSummary {
    pub deep: i64,
    pub light: i64,
    pub rem: i64,
    pub wake: i64,
    pub start: i64,
    pub stop: i64,
    pub wake_count: i64,
    pub score: i64,
    pub on_bed_offset: i64,
    pub out_bed_offset: i64,
    pub fall_asleep_min: i64,
    pub lazy_bed_min: i64,
    /// [start_offset_min, stop_offset_min, mode] (4=LIGHT,5=DEEP,7=WAKE,8=REM)
    pub stages: Vec<[i64; 3]>,
    pub naps: Vec<[i64; 3]>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtendedDaily {
    pub readiness: Option<ReadinessSummary>,
    pub spo2_odi: Option<OdiSummary>,
    pub spo2_auto: Vec<[i64; 2]>,
    pub sleep_resp_rate: Vec<[i64; 2]>,
    pub resp_min: Option<f64>,
    pub resp_avg: Option<f64>,
    pub resp_max: Option<f64>,
    pub sleep_hrv_rmssd: Vec<[i64; 2]>,
    pub stress: Vec<[i64; 2]>,
    pub biocharge: Option<BioChargeSummary>,
    pub pai: Option<PaiSummary>,
    pub training_load: Option<TrainingLoadSummary>,
    pub vo2max: Option<f64>,
    pub rest_hr: Option<i64>,
    pub exertion: Option<ExertionSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReadinessSummary {
    pub score: Option<f64>,
    pub sleep_hrv: Option<f64>,
    pub sleep_hrv_baseline: Option<f64>,
    pub sleep_hrv_score: Option<f64>,
    pub skin_temp_c100: Option<f64>,
    pub skin_temp_baseline_c100: Option<f64>,
    pub skin_temp_score: Option<f64>,
    pub sleep_rhr: Option<f64>,
    pub sleep_rhr_baseline: Option<f64>,
    pub sleep_rhr_score: Option<f64>,
    pub breathing_score: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OdiSummary {
    pub odi_num: f64,
    pub score: f64,
    pub valid_time_sec: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BioChargeSummary {
    pub wake_charge: Option<f64>,
    pub physical_wake: Option<f64>,
    pub mental_wake: Option<f64>,
    pub max_charge: Option<f64>,
    pub min_charge: Option<f64>,
    pub consumption: Option<f64>,
    pub daily_fitness: Option<f64>,
    pub stress_fitness: Option<f64>,
    /// [minute_of_day, charge, phys_x10, ment_x10]
    pub series: Vec<[i32; 4]>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PaiSummary {
    pub daily: Option<f64>,
    pub total: Option<f64>,
    pub low_min: Option<f64>,
    pub med_min: Option<f64>,
    pub high_min: Option<f64>,
    pub rest_hr: Option<f64>,
    pub max_hr: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrainingLoadSummary {
    pub wtl_sum: f64,
    pub optimal_min: f64,
    pub optimal_max: f64,
    pub overreaching: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExertionSummary {
    pub target_score: i64,
    pub total_score: i64,
    pub atl_total: f64,
    pub ctl_total: f64,
    pub tsb_total: f64,
    pub recovery_factor: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SportPayload {
    pub schema_version: u32,
    pub track_id: i64,
    pub date: String,
    #[serde(rename = "type")]
    pub sport_type: i64,
    pub start_time: i64,
    pub end_time: i64,
    pub sport_time_s: i64,
    pub distance_m: f64,
    pub calories_kcal: f64,
    pub avg_pace: f64,
    pub max_pace: f64,
    pub min_pace: f64,
    pub avg_hr: i64,
    pub max_hr: i64,
    pub min_hr: i64,
    pub avg_cadence: i64,
    pub total_step: i64,
    pub avg_stride_cm: i64,
    pub te_aerobic: i64,
    pub te_anaerobic: i64,
    pub altitude_ascend: f64,
    pub altitude_descend: f64,
    pub location_desc: String,
    pub heart_range: String,
    pub detail: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct ExtractedBundle {
    pub meta: MetaPayload,
    pub daily: Vec<DailyPayload>,
    pub sports: Vec<SportPayload>,
    pub max_track_id: i64,
}

pub fn sha256_hex16(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    let dig = h.finalize();
    let mut s = String::with_capacity(16);
    for b in &dig[..8] {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn open_snapshot_db(path: &Path) -> Result<Connection, String> {
    // Open our PRIVATE temporary copy in READ_WRITE so SQLite can cleanly replay any
    // copied -wal frames without touching the original Zepp database directory.
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .or_else(|_| Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY))
        .map_err(|e| format!("open snapshot {}: {}", path.display(), e))?;
    let _ = conn.busy_timeout(Duration::from_millis(5000));
    Ok(conn)
}

fn compute_sleep_digest(s: &SleepSummary) -> String {
    let key = serde_json::json!([
        s.start, s.stop, s.deep, s.light, s.rem, s.wake, s.score, &s.stages, &s.naps
    ]);
    sha256_hex16(key.to_string().as_bytes())
}

fn parse_sleep_from_summary(summ: &Value) -> SleepSummary {
    let mut s = SleepSummary::default();
    let Some(slp) = summ.get("slp").and_then(|v| v.as_object()) else {
        return s;
    };
    let get_i = |k: &str| slp.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
    s.deep = get_i("dp");
    s.light = get_i("lt");
    s.rem = get_i("dt");
    s.wake = get_i("wk");
    s.start = get_i("st");
    s.stop = get_i("ed");
    s.wake_count = get_i("wc");
    s.score = get_i("ss");
    s.on_bed_offset = get_i("obt");
    s.out_bed_offset = get_i("ebt");
    s.fall_asleep_min = get_i("is");
    s.lazy_bed_min = get_i("lb");

    for (key, dst) in [("stage", &mut s.stages), ("odd_stage", &mut s.naps)] {
        if let Some(arr) = slp.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                let st = item.get("start").and_then(|v| v.as_i64()).unwrap_or(0);
                let sp = item.get("stop").and_then(|v| v.as_i64()).unwrap_or(0);
                let md = item.get("mode").and_then(|v| v.as_i64()).unwrap_or(0);
                if sp >= st && md > 0 {
                    dst.push([st, sp, md]);
                }
            }
        }
    }
    s
}

/// Fast 7 MB probe: copies ONLY origin_db to tmpfs, inspects today's sleep & max TRACKID,
/// and deletes the copy immediately on return.
pub fn probe_origin_fast(paths: &ZeppPaths, today: &str) -> Result<OriginProbe, String> {
    let mut last_err = String::new();
    for attempt in 0..3 {
        let snap = SnapDir::create(32 * 1024 * 1024)?;
        let res = (|| -> Result<OriginProbe, String> {
            let orig_copy = snap.copy_sqlite(&paths.origin_db)?;
            let orig = open_snapshot_db(&orig_copy)?;

            let max_track_id: i64 = orig
                .query_row("SELECT COALESCE(MAX(TRACKID), 0) FROM TRACKRECORD", [], |r| {
                    r.get(0)
                })
                .unwrap_or(0);

            let summ_opt: Option<String> = orig
                .query_row(
                    "SELECT SUMMARY FROM DATE_DATA WHERE DATE = ?1 LIMIT 1",
                    [today],
                    |r| r.get(0),
                )
                .ok();

            let mut slp = SleepSummary::default();
            if let Some(ref s) = summ_opt {
                if let Ok(v) = serde_json::from_str::<Value>(s) {
                    slp = parse_sleep_from_summary(&v);
                }
            }
            let tst = slp.deep + slp.light + slp.rem;
            let has_main_sleep = slp.stop > slp.start && tst > 0 && slp.score > 0;
            let sleep_digest = compute_sleep_digest(&slp);

            Ok(OriginProbe {
                has_main_sleep,
                sleep_digest,
                max_track_id,
            })
        })();
        drop(snap); // Explicit immediate deletion before any retry or return
        match res {
            Ok(p) => return Ok(p),
            Err(e) => {
                last_err = e;
                if attempt < 2 {
                    thread::sleep(Duration::from_secs(2));
                }
            }
        }
    }
    Err(last_err)
}

/// Full safe snapshot extraction. Copies required DBs to tmpfs, reads into memory,
/// and ALWAYS deletes the tmpfs snapshot before returning.
pub fn extract_bundle(
    paths: &ZeppPaths,
    window_days: Option<usize>,
    since_track_id: Option<i64>,
    sleep_fallback_min: i64,
) -> Result<ExtractedBundle, String> {
    let mut last_err = String::new();
    for attempt in 0..3 {
        let snap = SnapDir::create(384 * 1024 * 1024)?;
        let res = extract_from_snap(&snap, paths, window_days, since_track_id, sleep_fallback_min);
        drop(snap); // Guaranteed cleanup BEFORE network or return!
        match res {
            Ok(bundle) => return Ok(bundle),
            Err(e) => {
                last_err = e;
                if attempt < 2 {
                    thread::sleep(Duration::from_secs(3));
                }
            }
        }
    }
    Err(last_err)
}

fn extract_from_snap(
    snap: &SnapDir,
    paths: &ZeppPaths,
    window_days: Option<usize>,
    since_track_id: Option<i64>,
    sleep_fallback_min: i64,
) -> Result<ExtractedBundle, String> {
    let orig_copy = snap.copy_sqlite(&paths.origin_db)?;
    let hm_copy = snap.copy_sqlite(&paths.health_matrix_db)?;
    let rest_copy = match &paths.rest_heart_db {
        Some(p) => snap.copy_sqlite(p).ok(),
        None => None,
    };
    let phn_copy = match &paths.phndata_db {
        Some(p) => snap.copy_sqlite(p).ok(),
        None => None,
    };

    let orig = open_snapshot_db(&orig_copy)?;
    let hm = open_snapshot_db(&hm_copy)?;
    let rest_conn = rest_copy.as_deref().and_then(|p| open_snapshot_db(p).ok());
    let phn_conn = phn_copy.as_deref().and_then(|p| open_snapshot_db(p).ok());

    // 1. Metadata: USER_INFOS, DEVICE, HEART_RATE (manual), BODY (HealthMatrix 1001/1003)
    let user = orig
        .query_row(
            "SELECT USER_ID, GENDER, HEIGHT, WEIGHT, NAME, AVATAR_URL, BIRTHDAY FROM USER_INFOS LIMIT 1",
            [],
            |r| {
                let raw_bd: String = r.get::<_, Option<String>>(6)?.unwrap_or_default();
                // Normalize '2007-5' -> '2007-05' to match GDPR USER.csv
                let bd = normalize_birthday(&raw_bd);
                let av: String = r.get::<_, Option<String>>(5)?.unwrap_or_default();
                let w: f64 = r.get::<_, Option<f64>>(3)?.unwrap_or(0.0);
                Ok(UserInfo {
                    user_id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    gender: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    height: r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                    weight: (w * 10.0).round() / 10.0,
                    nick_name: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    avatar: if av.is_empty() { "null".to_string() } else { av },
                    birthday: bd,
                })
            },
        )
        .unwrap_or_default();

    let device_sn: String = orig
        .query_row("SELECT SN FROM DEVICE LIMIT 1", [], |r| r.get::<_, Option<String>>(0))
        .ok()
        .flatten()
        .unwrap_or_default();

    let mut heartrate_manual = Vec::new();
    {
        let mut stmt = orig
            .prepare("SELECT TIME, HR FROM HEART_RATE ORDER BY TIME ASC")
            .map_err(|e| format!("prepare HEART_RATE: {}", e))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ManualHrRecord {
                    time_epoch: r.get(0)?,
                    heart_rate: r.get(1)?,
                })
            })
            .map_err(|e| format!("query HEART_RATE: {}", e))?;
        for r in rows.flatten() {
            heartrate_manual.push(r);
        }
    }

    // HealthMatrix helper lookup maps
    let key_map: HashMap<i64, String> = hm
        .prepare("SELECT keyId, key FROM ExtraDataKeys")
        .map_err(|e| format!("prepare ExtraDataKeys: {}", e))?
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| format!("query ExtraDataKeys: {}", e))?
        .flatten()
        .collect();
    let key_id_by_name: HashMap<&str, i64> =
        key_map.iter().map(|(&id, k)| (k.as_str(), id)).collect();

    let source_ids: Vec<i64> = hm
        .prepare("SELECT sourceId FROM DataSource")
        .map_err(|e| format!("prepare DataSource: {}", e))?
        .query_map([], |r| r.get::<_, i64>(0))
        .map_err(|e| format!("query DataSource: {}", e))?
        .flatten()
        .collect();
    let src_in_clause = if source_ids.is_empty() {
        "(-1)".to_string()
    } else {
        format!(
            "({})",
            source_ids
                .iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(",")
        )
    };

    // BODY from HealthMatrix 1001 & 1003
    let body = extract_body(&hm, &key_id_by_name, &src_in_clause, user.height);

    let meta = MetaPayload {
        schema_version: 1,
        user,
        device_sn,
        body,
        heartrate_manual,
    };

    // 2. Select target days from origin_db.DATE_DATA
    let sql_days = match window_days {
        Some(n) => format!(
            "SELECT DATE, SUMMARY, DATA_HR FROM DATE_DATA ORDER BY DATE DESC LIMIT {}",
            n
        ),
        None => "SELECT DATE, SUMMARY, DATA_HR FROM DATE_DATA ORDER BY DATE ASC".to_string(),
    };
    let mut raw_days: Vec<(String, Option<String>, Option<Vec<u8>>)> = orig
        .prepare(&sql_days)
        .map_err(|e| format!("prepare DATE_DATA: {}", e))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(|e| format!("query DATE_DATA: {}", e))?
        .flatten()
        .collect();
    raw_days.sort_by(|a, b| a.0.cmp(&b.0));

    // Preload RestHeartDb map if available
    let mut rest_hr_map: HashMap<String, i64> = HashMap::new();
    if let Some(ref rc) = rest_conn {
        if let Ok(mut st) = rc.prepare("SELECT date, heartRate FROM rest_heart_rate") {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            {
                for (d, hr) in rows.flatten() {
                    rest_hr_map.insert(d, hr);
                }
            }
        }
    }

    // Preload BinarySamples(7001) for selected dates
    let mut bin7001_map: HashMap<String, Vec<u8>> = HashMap::new();
    if let Some(&kid_fday) = key_id_by_name.get("formatDay") {
        let mut st = hm
            .prepare(&format!(
                "SELECT e.stringValue, b.payload
                 FROM Samples s
                 JOIN BinarySamples b ON s.dataId = b.dataId
                 JOIN ExtraDataValues e ON s.dataId = e.objectId AND e.keyId = ?1
                 WHERE s.dataSourceId IN {} AND s.sampleType = 7001",
                src_in_clause
            ))
            .map_err(|e| format!("prepare 7001: {}", e))?;
        let wanted: std::collections::HashSet<&str> =
            raw_days.iter().map(|(d, _, _)| d.as_str()).collect();
        if let Ok(rows) =
            st.query_map([kid_fday], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))
        {
            for (d, payload) in rows.flatten() {
                if wanted.contains(d.as_str()) {
                    bin7001_map.insert(d, payload);
                }
            }
        };
    }

    // 3. Extract each day
    let mut daily = Vec::with_capacity(raw_days.len());
    for (date, summ_opt, data_hr_opt) in &raw_days {
        let summ_val: Value = summ_opt
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);

        let tz_offset: i64 = summ_val
            .get("tz")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            })
            .unwrap_or(28800);

        let activity = parse_activity(&summ_val);
        let activity_stage = parse_activity_stages(&summ_val);
        let sleep = parse_sleep_from_summary(&summ_val);
        let sleep_digest = compute_sleep_digest(&sleep);

        // Minute-level steps (from HealthMatrix 7001 byte[2], TRUE uint8 0..255!)
        // and minute-level HR (from origin_db DATA_HR, fallback 7001 byte[3])
        let mut activity_minute: Vec<[u16; 2]> = Vec::new();
        let mut heartrate_auto: Vec<[u16; 2]> = Vec::new();

        if let Some(payload) = bin7001_map.get(date) {
            if payload.len() >= 1440 * 8 {
                for m in 0..1440usize {
                    let steps = payload[m * 8 + 2];
                    if steps > 0 {
                        activity_minute.push([m as u16, steps as u16]);
                    }
                }
            }
        }

        if let Some(blob) = data_hr_opt {
            for (m, &v) in blob.iter().enumerate().take(1440) {
                if v > 0 && v < 254 {
                    heartrate_auto.push([m as u16, v as u16]);
                }
            }
        } else if let Some(payload) = bin7001_map.get(date) {
            if payload.len() >= 1440 * 8 {
                for m in 0..1440usize {
                    let v = payload[m * 8 + 3];
                    if v > 0 && v < 254 {
                        heartrate_auto.push([m as u16, v as u16]);
                    }
                }
            }
        }

        let (day_start_sec, day_start_ms, day_end_ms) = day_bounds(date, tz_offset)?;

        let (extended, has_wake_charge, wake_charge_at, has_readiness) = extract_extended_day(
            &hm,
            phn_conn.as_ref(),
            &key_map,
            &src_in_clause,
            day_start_sec,
            day_start_ms,
            day_end_ms,
            rest_hr_map.get(date).copied(),
        )?;

        // Evaluate Sleep-Complete Gate (Option 1: wake + ~6 min via WakeCharge + Readiness)
        let tst = sleep.deep + sleep.light + sleep.rem;
        let has_main_sleep = sleep.stop > sleep.start && tst > 0 && sleep.score > 0;
        let max_min = heartrate_auto
            .last()
            .map(|x| x[0] as i64)
            .into_iter()
            .chain(activity_minute.last().map(|x| x[0] as i64))
            .max();
        let cutoff_epoch = max_min.map(|m| day_start_sec + m * 60).unwrap_or(0);

        let (sleep_finalized, sleep_finalized_reason) = if !has_main_sleep {
            (false, "no_sleep".to_string())
        } else if has_wake_charge && has_readiness {
            (true, "wake_charge_and_readiness".to_string())
        } else if cutoff_epoch >= sleep.stop + sleep_fallback_min * 60 {
            (true, "cutoff_fallback".to_string())
        } else {
            (false, "waiting_settle".to_string())
        };

        daily.push(DailyPayload {
            schema_version: 1,
            date: date.clone(),
            tz_offset,
            sleep_finalized,
            sleep_finalized_reason,
            sleep_digest,
            wake_charge_at,
            activity,
            activity_stage,
            activity_minute,
            heartrate_auto,
            sleep,
            extended,
        });
    }

    // 4. Extract workouts (TRACKRECORD + optional 1-sec files/sportsData/*.json)
    let min_date = raw_days.first().map(|(d, _, _)| d.as_str()).unwrap_or("");
    let (sports, max_track_id) = extract_sports(
        &orig,
        &paths.sports_dir,
        if window_days.is_none() {
            None
        } else {
            Some(min_date)
        },
        since_track_id,
    )?;

    Ok(ExtractedBundle {
        meta,
        daily,
        sports,
        max_track_id,
    })
}

fn normalize_birthday(s: &str) -> String {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() == 2 {
        if let (Ok(y), Ok(m)) = (parts[0].parse::<i32>(), parts[1].parse::<u32>()) {
            return format!("{:04}-{:02}", y, m);
        }
    }
    s.to_string()
}

fn day_bounds(date: &str, tz_offset: i64) -> Result<(i64, i64, i64), String> {
    let nd = NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map_err(|e| format!("bad date {}: {}", date, e))?;
    let utc_midnight = nd
        .and_time(NaiveTime::MIN)
        .and_utc()
        .timestamp();
    let day_start_sec = utc_midnight - tz_offset;
    let day_start_ms = day_start_sec * 1000;
    let day_end_ms = day_start_ms + 86_400_000;
    Ok((day_start_sec, day_start_ms, day_end_ms))
}

fn parse_activity(summ: &Value) -> ActivitySummary {
    let mut a = ActivitySummary::default();
    if let Some(stp) = summ.get("stp").and_then(|v| v.as_object()) {
        let gi = |k: &str| stp.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
        a.steps = gi("ttl");
        a.distance = gi("dis");
        a.run_distance = gi("runDist");
        a.calories = gi("cal");
    }
    a
}

fn parse_activity_stages(summ: &Value) -> Vec<ActivityStage> {
    let mut out = Vec::new();
    if let Some(arr) = summ
        .get("stp")
        .and_then(|v| v.get("stage"))
        .and_then(|v| v.as_array())
    {
        for st in arr {
            let gi = |k: &str| st.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
            out.push(ActivityStage {
                start_min: gi("start"),
                stop_min: gi("stop"),
                distance: gi("dis"),
                calories: gi("cal"),
                steps: gi("step"),
            });
        }
    }
    out
}

fn extract_body(
    hm: &Connection,
    key_id_by_name: &HashMap<&str, i64>,
    src_in: &str,
    fallback_height_cm: f64,
) -> Vec<BodyRecord> {
    let mut weights: BTreeMap<i64, (f64, f64)> = BTreeMap::new();
    let mut bmis: BTreeMap<i64, f64> = BTreeMap::new();
    let kid_h = key_id_by_name.get("height").copied();

    if let Ok(mut st) = hm.prepare(&format!(
        "SELECT s.dataId, s.sampleType, s.startDate, q.quantity
         FROM Samples s
         JOIN QuantitySamples q ON s.dataId = q.dataId
         WHERE s.dataSourceId IN {} AND s.sampleType IN (1001, 1003)
         ORDER BY s.startDate ASC",
        src_in
    )) {
        if let Ok(rows) = st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, f64>(3)?,
            ))
        }) {
            for (did, stype, sd, qty) in rows.flatten() {
                let ts = sd / 1000;
                if stype == 1001 {
                    let mut h_cm = fallback_height_cm;
                    if let Some(kh) = kid_h {
                        if let Ok(hm_val) = hm.query_row(
                            "SELECT numericalValue FROM ExtraDataValues WHERE objectId=?1 AND keyId=?2",
                            [did, kh],
                            |r| r.get::<_, f64>(0),
                        ) {
                            h_cm = if hm_val < 3.0 {
                                (hm_val * 100.0).round()
                            } else {
                                hm_val
                            };
                        }
                    }
                    weights.insert(ts, ((qty * 10.0).round() / 10.0, h_cm));
                } else if stype == 1003 {
                    bmis.insert(ts, qty);
                }
            }
        }
    }

    weights
        .into_iter()
        .map(|(ts, (w, h))| BodyRecord {
            time_epoch: ts,
            weight: w,
            height: h,
            bmi: bmis.get(&ts).copied(),
        })
        .collect()
}

fn load_extras(hm: &Connection, obj_id: i64, key_map: &HashMap<i64, String>) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let Ok(mut st) = hm.prepare(
        "SELECT keyId, stringValue, numericalValue FROM ExtraDataValues WHERE objectId = ?1",
    ) else {
        return out;
    };
    let Ok(rows) = st.query_map([obj_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<f64>>(2)?,
        ))
    }) else {
        return out;
    };
    for (kid, sv, nv) in rows.flatten() {
        if let Some(k) = key_map.get(&kid) {
            if let Some(s) = sv {
                out.insert(k.clone(), Value::String(s));
            } else if let Some(n) = nv {
                if let Some(num) = serde_json::Number::from_f64(n) {
                    out.insert(k.clone(), Value::Number(num));
                }
            }
        }
    }
    out
}

fn extract_extended_day(
    hm: &Connection,
    phn: Option<&Connection>,
    key_map: &HashMap<i64, String>,
    src_in: &str,
    day_start_sec: i64,
    day_start_ms: i64,
    day_end_ms: i64,
    rest_hr_opt: Option<i64>,
) -> Result<(ExtendedDaily, bool, i64, bool), String> {
    let mut ext = ExtendedDaily {
        rest_hr: rest_hr_opt,
        ..Default::default()
    };

    // Single fast indexed query over Samples + QuantitySamples for this day's non-binary types!
    // Types:
    //   4001 SpO2 auto, 4004 ODI,
    //   5001 ReadinessScore, 5004 SleepHrv, 5005 SkinTemp, 5006 SleepRhr, 5007 BreathingScore,
    //   6001 Stress,
    //   8000 PAI group, 8001 DailyPAI, 8002 TotalPAI,
    //   9001 TrainingLoad, 10001 VO2Max,
    //   11002 SleepRespRate, 12001 SleepHRV RMSSD,
    //   17001 BioCharge series, 17002 WakeCharge, 17005 BioChargeSummary
    let sql = format!(
        "SELECT s.dataId, s.sampleType, s.startDate, s.updateDate, q.quantity
         FROM Samples s
         LEFT JOIN QuantitySamples q ON s.dataId = q.dataId
         WHERE s.dataSourceId IN {}
           AND s.sampleType IN (4001,4004,5001,5004,5005,5006,5007,6001,8000,8001,8002,9001,10001,11002,12001,17001,17002,17005)
           AND s.startDate >= ?1 AND s.startDate < ?2
         ORDER BY s.startDate ASC, s.updateDate ASC",
        src_in
    );

    let mut has_wake_charge = false;
    let mut wake_charge_at: i64 = 0;
    let mut has_readiness = false;

    let mut readiness = ReadinessSummary::default();
    let mut readiness_any = false;
    let mut biocharge = BioChargeSummary::default();
    let mut biocharge_any = false;
    let mut pai = PaiSummary::default();
    let mut pai_any = false;

    let mut spo2_map: BTreeMap<i64, i64> = BTreeMap::new();
    let mut resp_map: BTreeMap<i64, i64> = BTreeMap::new();
    let mut hrv_map: BTreeMap<i64, i64> = BTreeMap::new();
    let mut stress_map: BTreeMap<i64, i64> = BTreeMap::new();
    let mut bc_series_ids: BTreeMap<i32, (i64, i32)> = BTreeMap::new();

    let mut st = hm
        .prepare(&sql)
        .map_err(|e| format!("prepare HM day query: {}", e))?;
    let rows = st
        .query_map([day_start_ms, day_end_ms], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<f64>>(4)?,
            ))
        })
        .map_err(|e| format!("query HM day: {}", e))?;

    for row in rows.flatten() {
        let (did, stype, sd, ud, qty) = row;
        let ts = sd / 1000;
        match stype {
            4001 => {
                if let Some(v) = qty {
                    if v > 0.0 && v <= 100.0 {
                        spo2_map.insert(ts, v.round() as i64);
                    }
                }
            }
            4004 => {
                let ex = load_extras(hm, did, key_map);
                ext.spo2_odi = Some(OdiSummary {
                    odi_num: ex.get("odiNum").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    score: ex.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    valid_time_sec: ex.get("validTime").and_then(|v| v.as_f64()).unwrap_or(0.0),
                });
            }
            5001 => {
                if let Some(v) = qty {
                    if v > 0.0 && v < 255.0 {
                        has_readiness = true;
                        readiness_any = true;
                        readiness.score = Some(v);
                    }
                }
            }
            5004 => {
                if let Some(v) = qty {
                    if v > 0.0 && v < 255.0 {
                        let ex = load_extras(hm, did, key_map);
                        readiness_any = true;
                        readiness.sleep_hrv = Some(v);
                        readiness.sleep_hrv_baseline = ex.get("baseline").and_then(|x| x.as_f64());
                        readiness.sleep_hrv_score = ex.get("score").and_then(|x| x.as_f64());
                    }
                }
            }
            5005 => {
                if let Some(v) = qty {
                    if v.abs() < 250.0 {
                        let ex = load_extras(hm, did, key_map);
                        readiness_any = true;
                        readiness.skin_temp_c100 = Some(v);
                        readiness.skin_temp_baseline_c100 =
                            ex.get("baseline").and_then(|x| x.as_f64());
                        readiness.skin_temp_score = ex.get("score").and_then(|x| x.as_f64());
                    }
                }
            }
            5006 => {
                if let Some(v) = qty {
                    if v > 0.0 && v < 255.0 {
                        let ex = load_extras(hm, did, key_map);
                        readiness_any = true;
                        readiness.sleep_rhr = Some(v);
                        readiness.sleep_rhr_baseline = ex.get("baseline").and_then(|x| x.as_f64());
                        readiness.sleep_rhr_score = ex.get("score").and_then(|x| x.as_f64());
                        if ext.rest_hr.is_none() {
                            ext.rest_hr = Some(v.round() as i64);
                        }
                    }
                }
            }
            5007 => {
                if let Some(v) = qty {
                    if v > 0.0 && v < 255.0 {
                        readiness_any = true;
                        readiness.breathing_score = Some(v);
                    }
                }
            }
            6001 => {
                if let Some(v) = qty {
                    if v > 0.0 && v <= 100.0 {
                        stress_map.insert(ts, v.round() as i64);
                    }
                }
            }
            8000 => {
                let ex = load_extras(hm, did, key_map);
                pai_any = true;
                pai.low_min = ex.get("lowZoneMinutes").and_then(|x| x.as_f64());
                pai.med_min = ex.get("mediumZoneMinutes").and_then(|x| x.as_f64());
                pai.high_min = ex.get("highZoneMinutes").and_then(|x| x.as_f64());
                pai.rest_hr = ex.get("restHr").and_then(|x| x.as_f64());
                pai.max_hr = ex.get("maxHr").and_then(|x| x.as_f64());
            }
            8001 => {
                if let Some(v) = qty {
                    pai_any = true;
                    pai.daily = Some(v);
                }
            }
            8002 => {
                if let Some(v) = qty {
                    pai_any = true;
                    pai.total = Some(v);
                }
            }
            9001 => {
                let ex = load_extras(hm, did, key_map);
                ext.training_load = Some(TrainingLoadSummary {
                    wtl_sum: ex.get("wtlSum").and_then(|x| x.as_f64()).unwrap_or(0.0),
                    optimal_min: ex
                        .get("sumOptimalMin")
                        .and_then(|x| x.as_f64())
                        .unwrap_or(0.0),
                    optimal_max: ex
                        .get("wtlSumOptimalMax")
                        .and_then(|x| x.as_f64())
                        .unwrap_or(0.0),
                    overreaching: ex
                        .get("sumOverreaching")
                        .and_then(|x| x.as_f64())
                        .unwrap_or(0.0),
                });
            }
            10001 => {
                if let Some(v) = qty {
                    if v > 0.0 {
                        ext.vo2max = Some((v * 100.0).round() / 100.0);
                    }
                }
            }
            11002 => {
                if let Some(v) = qty {
                    if v > 0.0 && v < 100.0 {
                        resp_map.insert(ts, v.round() as i64);
                    }
                }
            }
            12001 => {
                if let Some(v) = qty {
                    if v > 0.0 && v < 500.0 {
                        hrv_map.insert(ts, v.round() as i64);
                    }
                }
            }
            17001 => {
                if let Some(v) = qty {
                    let q = v.round() as i32;
                    if q >= 0 && q < 255 {
                        let min_of_day = ((ts - day_start_sec) / 60) as i32;
                        if (0..1440).contains(&min_of_day) {
                            bc_series_ids.insert(min_of_day, (did, q));
                        }
                    }
                }
            }
            17002 => {
                has_wake_charge = true;
                wake_charge_at = wake_charge_at.max(ud / 1000);
                let ex = load_extras(hm, did, key_map);
                biocharge_any = true;
                biocharge.wake_charge = ex
                    .get("wakeCharge")
                    .and_then(|x| x.as_f64())
                    .or_else(|| ex.get("bioChargeWake").and_then(|x| x.as_f64()));
                biocharge.physical_wake = ex.get("physicalWake").and_then(|x| x.as_f64());
                biocharge.mental_wake = ex.get("mentalWake").and_then(|x| x.as_f64());
                biocharge.daily_fitness = ex.get("dailyFitnessScore").and_then(|x| x.as_f64());
                biocharge.stress_fitness = ex.get("stressFitnessScore").and_then(|x| x.as_f64());
            }
            17005 => {
                let ex = load_extras(hm, did, key_map);
                biocharge_any = true;
                biocharge.max_charge = ex.get("maxCharge").and_then(|x| x.as_f64());
                biocharge.min_charge = ex.get("minCharge").and_then(|x| x.as_f64());
                biocharge.consumption = ex
                    .get("cumulativeConsumptionEnergy")
                    .and_then(|x| x.as_f64());
            }
            _ => {}
        }
    }

    // Subsample BioCharge series every 5 min (keep minute-level precision for changes, compact size)
    if !bc_series_ids.is_empty() {
        biocharge_any = true;
        let kid_phys = key_map
            .iter()
            .find(|(_, v)| v.as_str() == "physicalCharge")
            .map(|(&k, _)| k);
        let kid_ment = key_map
            .iter()
            .find(|(_, v)| v.as_str() == "mentalCharge")
            .map(|(&k, _)| k);
        let last_m = *bc_series_ids.keys().last().unwrap_or(&0);
        for (&m, &(did, q)) in &bc_series_ids {
            if m % 5 != 0 && m != last_m {
                continue;
            }
            let mut px = -1i32;
            let mut mx = -1i32;
            if let (Some(kp), Some(km)) = (kid_phys, kid_ment) {
                if let Ok(mut est) = hm.prepare_cached(
                    "SELECT keyId, numericalValue FROM ExtraDataValues WHERE objectId=?1 AND keyId IN (?2, ?3)",
                ) {
                    if let Ok(erows) = est.query_map([did, kp, km], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<f64>>(1)?))
                    }) {
                        for (k, v) in erows.flatten() {
                            if let Some(fv) = v {
                                if k == kp {
                                    px = (fv * 10.0).round() as i32;
                                } else if k == km {
                                    mx = (fv * 10.0).round() as i32;
                                }
                            }
                        }
                    }
                }
            }
            biocharge.series.push([m, q, px, mx]);
        }
    }

    // Sleep respiratory rate summary from Statistics 12000012
    if let Ok((rmin, rmax, ravg)) = hm.query_row(
        "SELECT min, max, average FROM Statistics WHERE sampleType = 12000012 AND startDate = ?1 ORDER BY updateDate DESC LIMIT 1",
        [day_start_ms],
        |r| {
            Ok((
                r.get::<_, Option<f64>>(0)?,
                r.get::<_, Option<f64>>(1)?,
                r.get::<_, Option<f64>>(2)?,
            ))
        },
    ) {
        ext.resp_min = rmin;
        ext.resp_max = rmax;
        ext.resp_avg = ravg;
    }

    // Optional phndata exertion (ATL/CTL/TSB)
    if let Some(pconn) = phn {
        if let Ok(ex) = pconn.query_row(
            "SELECT targetScore, totalScore, atlTotal, ctlTotal, tsbTTotal, recoveryFactor
             FROM exertion_daily_algo_result
             WHERE timestamp >= ?1 AND timestamp < ?2
             ORDER BY lastUpdateTime DESC LIMIT 1",
            [day_start_ms, day_end_ms],
            |r| {
                Ok(ExertionSummary {
                    target_score: r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                    total_score: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    atl_total: r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                    ctl_total: r.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
                    tsb_total: r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                    recovery_factor: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                })
            },
        ) {
            ext.exertion = Some(ex);
        }
    }

    ext.spo2_auto = spo2_map.into_iter().map(|(t, v)| [t, v]).collect();
    ext.sleep_resp_rate = resp_map.into_iter().map(|(t, v)| [t, v]).collect();
    ext.sleep_hrv_rmssd = hrv_map.into_iter().map(|(t, v)| [t, v]).collect();
    ext.stress = stress_map.into_iter().map(|(t, v)| [t, v]).collect();
    if readiness_any {
        ext.readiness = Some(readiness);
    }
    if biocharge_any {
        ext.biocharge = Some(biocharge);
    }
    if pai_any {
        ext.pai = Some(pai);
    }

    Ok((ext, has_wake_charge, wake_charge_at, has_readiness))
}

fn extract_sports(
    orig: &Connection,
    sports_dir: &Path,
    min_date: Option<&str>,
    since_track_id: Option<i64>,
) -> Result<(Vec<SportPayload>, i64), String> {
    let max_track_id: i64 = orig
        .query_row("SELECT COALESCE(MAX(TRACKID), 0) FROM TRACKRECORD", [], |r| {
            r.get(0)
        })
        .unwrap_or(0);

    // Build lookup of originDetail_<TRACKID>_*_data.json files if directory exists
    let mut detail_files: HashMap<i64, PathBuf> = HashMap::new();
    if let Ok(rd) = fs::read_dir(sports_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                if let Some(rest) = name.strip_prefix("originDetail_") {
                    if let Some(tid_s) = rest.split('_').next() {
                        if let Ok(tid) = tid_s.parse::<i64>() {
                            detail_files.insert(tid, p);
                        }
                    }
                }
            }
        }
    }

    let mut st = orig
        .prepare(
            "SELECT TRACKID, DATE, TYPE, ENDTIME, COSTTIME, DISTANCE, CAL, PACE, MAXRTP, MINRTP,
                    AVGHR, MAX_HR, MIN_HR, SFREQ, TOTAL_STEP, AVG_STRIDE_LENGTH, TE_VALUE,
                    ALTITUDE_ASCEND, ALTITUDE_DESCEND, LOCATIONDESC, ORIGINAL_JSON_DATA
             FROM TRACKRECORD
             ORDER BY TRACKID ASC",
        )
        .map_err(|e| format!("prepare TRACKRECORD: {}", e))?;

    let rows = st
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                r.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
                r.get::<_, Option<f64>>(6)?.unwrap_or(0.0),
                r.get::<_, Option<f64>>(7)?.unwrap_or(0.0),
                r.get::<_, Option<f64>>(8)?.unwrap_or(0.0),
                r.get::<_, Option<f64>>(9)?.unwrap_or(0.0),
                r.get::<_, Option<i64>>(10)?.unwrap_or(0),
                r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                r.get::<_, Option<i64>>(12)?.unwrap_or(0),
                r.get::<_, Option<i64>>(13)?.unwrap_or(0),
                r.get::<_, Option<i64>>(14)?.unwrap_or(0),
                r.get::<_, Option<i64>>(15)?.unwrap_or(0),
                r.get::<_, Option<i64>>(16)?.unwrap_or(0),
                r.get::<_, Option<f64>>(17)?.unwrap_or(0.0),
                r.get::<_, Option<f64>>(18)?.unwrap_or(0.0),
                r.get::<_, Option<String>>(19)?.unwrap_or_default(),
                r.get::<_, Option<String>>(20)?.unwrap_or_default(),
            ))
        })
        .map_err(|e| format!("query TRACKRECORD: {}", e))?;

    let mut out = Vec::new();
    for row in rows.flatten() {
        let (
            tid,
            date,
            stype,
            end_time,
            cost,
            dist,
            cal,
            pace,
            max_p,
            min_p,
            avg_hr,
            max_hr,
            min_hr,
            sfreq,
            tstep,
            stride,
            te,
            alt_up,
            alt_dn,
            loc_desc,
            orig_json,
        ) = row;

        let include = match (min_date, since_track_id) {
            (None, _) => true,
            (Some(md), Some(stid)) => date.as_str() >= md || tid > stid,
            (Some(md), None) => date.as_str() >= md,
        };
        if !include {
            continue;
        }

        let oj: Value = serde_json::from_str(&orig_json).unwrap_or(Value::Null);
        let te_anaerobic = oj.get("anaerobic_te").and_then(|v| v.as_i64()).unwrap_or(0);
        let heart_range = oj
            .get("heart_range")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let detail = detail_files
            .get(&tid)
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());

        out.push(SportPayload {
            schema_version: 1,
            track_id: tid,
            date,
            sport_type: stype,
            start_time: tid,
            end_time,
            sport_time_s: cost,
            distance_m: dist,
            calories_kcal: cal,
            avg_pace: pace,
            max_pace: max_p,
            min_pace: min_p,
            avg_hr,
            max_hr,
            min_hr,
            avg_cadence: sfreq,
            total_step: tstep,
            avg_stride_cm: stride,
            te_aerobic: te,
            te_anaerobic,
            altitude_ascend: alt_up,
            altitude_descend: alt_dn,
            location_desc: loc_desc,
            heart_range,
            detail,
        });
    }

    Ok((out, max_track_id))
}

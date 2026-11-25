use crate::config::{DailyStateEntry, SportStateEntry};
use base64::Engine;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Duration;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub user_id: String,
    pub device_sn: String,
    pub updated_at: i64,
    pub today: String,
    pub today_sleep_finalized: bool,
    pub today_sleep_reason: String,
    pub today_sleep_digest: String,
    pub today_sleep_end: i64,
    pub today_wake_charge_at: i64,
    pub meta_sha256: String,
    pub daily: BTreeMap<String, DailyStateEntry>,
    pub sports: BTreeMap<String, SportStateEntry>,
}

pub struct WebDavClient {
    base_url: String,
    prefix: String,
    auth_header: String,
    agent: ureq::Agent,
    created_dirs: HashSet<String>,
}

impl WebDavClient {
    pub fn new(base_url: &str, user: &str, pass: &str, prefix: &str, force_ipv4: bool) -> Self {
        let mut builder = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(Duration::from_secs(60))
            .timeout_write(Duration::from_secs(60))
            .user_agent("zepp-sync/1.0");

        if force_ipv4 {
            builder = builder.resolver(|addr: &str| {
                let all: Vec<SocketAddr> = addr.to_socket_addrs()?.collect();
                let v4: Vec<SocketAddr> = all.iter().copied().filter(|a| a.is_ipv4()).collect();
                if v4.is_empty() {
                    Ok(all)
                } else {
                    Ok(v4)
                }
            });
        }

        let cred = format!("{}:{}", user, pass);
        let auth_header = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(cred.as_bytes())
        );

        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            prefix: prefix.trim_matches('/').to_string(),
            auth_header,
            agent: builder.build(),
            created_dirs: HashSet::new(),
        }
    }

    fn url(&self, rel: &str) -> String {
        let rel = rel.trim_start_matches('/');
        if self.prefix.is_empty() {
            format!("{}/{}", self.base_url, rel)
        } else if rel.is_empty() {
            format!("{}/{}", self.base_url, self.prefix)
        } else {
            format!("{}/{}/{}", self.base_url, self.prefix, rel)
        }
    }

    pub fn ensure_dir(&mut self, rel_dir: &str) -> Result<(), String> {
        let full_rel = if self.prefix.is_empty() {
            rel_dir.trim_matches('/').to_string()
        } else if rel_dir.trim_matches('/').is_empty() {
            self.prefix.clone()
        } else {
            format!("{}/{}", self.prefix, rel_dir.trim_matches('/'))
        };

        let mut cur = String::new();
        for seg in full_rel.split('/').filter(|s| !s.is_empty()) {
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(seg);
            if self.created_dirs.contains(&cur) {
                continue;
            }
            let u = format!("{}/{}/", self.base_url, cur);
            let resp = self
                .agent
                .request("MKCOL", &u)
                .set("Authorization", &self.auth_header)
                .call();
            match resp {
                Ok(_) => {
                    self.created_dirs.insert(cur.clone());
                }
                Err(ureq::Error::Status(code, _)) if matches!(code, 200 | 201 | 204 | 301 | 405) => {
                    self.created_dirs.insert(cur.clone());
                }
                Err(ureq::Error::Status(code, r)) => {
                    let body = r.into_string().unwrap_or_default();
                    return Err(format!("MKCOL {} -> HTTP {} {}", u, code, &body[..body.len().min(160)]));
                }
                Err(e) => return Err(format!("MKCOL {} failed: {}", u, e)),
            }
        }
        Ok(())
    }

    pub fn put_bytes(&mut self, rel_path: &str, data: &[u8], content_type: &str) -> Result<(), String> {
        if let Some((parent, _)) = rel_path.rsplit_once('/') {
            self.ensure_dir(parent)?;
        } else {
            self.ensure_dir("")?;
        }
        let u = self.url(rel_path);
        let resp = self
            .agent
            .put(&u)
            .set("Authorization", &self.auth_header)
            .set("Content-Type", content_type)
            .send_bytes(data);
        match resp {
            Ok(r) if matches!(r.status(), 200 | 201 | 204) => Ok(()),
            Ok(r) => Err(format!("PUT {} -> HTTP {}", u, r.status())),
            Err(ureq::Error::Status(code, r)) => {
                let body = r.into_string().unwrap_or_default();
                Err(format!("PUT {} -> HTTP {} {}", u, code, &body[..body.len().min(160)]))
            }
            Err(e) => Err(format!("PUT {} failed: {}", u, e)),
        }
    }

    pub fn get_manifest(&self) -> Result<Option<Manifest>, String> {
        let u = self.url("manifest.json");
        match self
            .agent
            .get(&u)
            .set("Authorization", &self.auth_header)
            .call()
        {
            Ok(r) => {
                let txt = r
                    .into_string()
                    .map_err(|e| format!("read manifest: {}", e))?;
                let m: Manifest =
                    serde_json::from_str(&txt).map_err(|e| format!("parse manifest: {}", e))?;
                Ok(Some(m))
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(ureq::Error::Status(code, _)) => Err(format!("GET {} -> HTTP {}", u, code)),
            Err(e) => Err(format!("GET {} failed: {}", u, e)),
        }
    }

    pub fn delete_rel(&self, rel_path: &str) -> Result<u16, String> {
        let u = self.url(rel_path);
        match self
            .agent
            .request("DELETE", &u)
            .set("Authorization", &self.auth_header)
            .call()
        {
            Ok(r) => Ok(r.status()),
            Err(ureq::Error::Status(code, _)) => Ok(code),
            Err(e) => Err(format!("DELETE {} failed: {}", u, e)),
        }
    }

    pub fn get_bytes(&self, rel_path: &str) -> Result<Vec<u8>, String> {
        let u = self.url(rel_path);
        let resp = self
            .agent
            .get(&u)
            .set("Authorization", &self.auth_header)
            .call()
            .map_err(|e| format!("GET {} failed: {}", u, e))?;
        let mut buf = Vec::new();
        use std::io::Read;
        resp.into_reader()
            .read_to_end(&mut buf)
            .map_err(|e| format!("read {}: {}", u, e))?;
        Ok(buf)
    }

    /// Non-destructive WebDAV diagnostic (DNS IPv4/IPv6 + PROPFIND auth + manifest read + optional write/delete roundtrip).
    pub fn diagnose(&mut self, force_ipv4: bool, write_probe: bool) -> serde_json::Value {
        let t0 = std::time::Instant::now();
        // Parse host:port from base_url for DNS inspection
        let no_scheme = self
            .base_url
            .strip_prefix("https://")
            .or_else(|| self.base_url.strip_prefix("http://"))
            .unwrap_or(&self.base_url);
        let host_port_raw = no_scheme.split('/').next().unwrap_or(no_scheme);
        let host_port = if host_port_raw.contains(':') {
            host_port_raw.to_string()
        } else if self.base_url.starts_with("https://") {
            format!("{}:443", host_port_raw)
        } else {
            format!("{}:80", host_port_raw)
        };

        let mut ipv4s = Vec::new();
        let mut ipv6s = Vec::new();
        let mut dns_err = None;
        match host_port.to_socket_addrs() {
            Ok(iter) => {
                for a in iter {
                    match a {
                        SocketAddr::V4(v4) => {
                            let s = v4.ip().to_string();
                            if !ipv4s.contains(&s) {
                                ipv4s.push(s);
                            }
                        }
                        SocketAddr::V6(v6) => {
                            let s = v6.ip().to_string();
                            if !ipv6s.contains(&s) {
                                ipv6s.push(s);
                            }
                        }
                    }
                }
            }
            Err(e) => dns_err = Some(e.to_string()),
        }
        let dns_ms = t0.elapsed().as_millis() as u64;

        // PROPFIND root auth test
        let t1 = std::time::Instant::now();
        let root_url = format!("{}/", self.base_url);
        let (auth_ok, auth_status, auth_err) = match self
            .agent
            .request("PROPFIND", &root_url)
            .set("Authorization", &self.auth_header)
            .set("Depth", "0")
            .call()
        {
            Ok(r) => (matches!(r.status(), 200 | 207), r.status(), None),
            Err(ureq::Error::Status(code, r)) => (
                false,
                code,
                Some(r.into_string().unwrap_or_default().chars().take(160).collect::<String>()),
            ),
            Err(e) => (false, 0, Some(e.to_string())),
        };
        let auth_ms = t1.elapsed().as_millis() as u64;

        // Read remote manifest.json
        let t2 = std::time::Instant::now();
        let manifest_res = if auth_ok {
            match self.get_manifest() {
                Ok(Some(m)) => serde_json::json!({
                    "exists": true,
                    "updated_at": m.updated_at,
                    "today": m.today,
                    "today_sleep_finalized": m.today_sleep_finalized,
                    "today_sleep_reason": m.today_sleep_reason,
                    "daily_count": m.daily.len(),
                    "sports_count": m.sports.len(),
                }),
                Ok(None) => serde_json::json!({
                    "exists": false,
                    "note": "HTTP 404 (remote prefix not initialized yet; will be created on first sync)",
                }),
                Err(e) => serde_json::json!({ "exists": false, "error": e }),
            }
        } else {
            serde_json::json!({ "skipped": true })
        };
        let manifest_ms = t2.elapsed().as_millis() as u64;

        // Optional write/read/delete probe
        let write_res = if write_probe && auth_ok {
            let tw = std::time::Instant::now();
            let probe_name = ".probe_zepp_sync.tmp";
            let token = format!("zepp-sync-probe-{}", chrono::Local::now().timestamp_millis());
            match self.put_bytes(probe_name, token.as_bytes(), "text/plain") {
                Ok(()) => match self.get_bytes(probe_name) {
                    Ok(got) => {
                        let matched = got == token.as_bytes();
                        let del = self.delete_rel(probe_name);
                        serde_json::json!({
                            "ok": matched && del.is_ok(),
                            "roundtrip_match": matched,
                            "delete_status": del.ok(),
                            "elapsed_ms": tw.elapsed().as_millis() as u64,
                        })
                    }
                    Err(e) => {
                        let _ = self.delete_rel(probe_name);
                        serde_json::json!({ "ok": false, "step": "GET", "error": e })
                    }
                },
                Err(e) => serde_json::json!({ "ok": false, "step": "PUT", "error": e }),
            }
        } else {
            serde_json::json!(null)
        };

        serde_json::json!({
            "url": self.base_url,
            "prefix": self.prefix,
            "force_ipv4": force_ipv4,
            "dns": {
                "target": host_port,
                "ipv4": ipv4s,
                "ipv6": ipv6s,
                "error": dns_err,
                "elapsed_ms": dns_ms,
            },
            "auth": {
                "ok": auth_ok,
                "http_status": auth_status,
                "error": auth_err,
                "elapsed_ms": auth_ms,
            },
            "manifest": manifest_res,
            "manifest_ms": manifest_ms,
            "write_probe": write_res,
        })
    }
}

pub fn gzip_bytes(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut enc = GzEncoder::new(Vec::with_capacity(data.len() / 4), Compression::default());
    enc.write_all(data)
        .map_err(|e| format!("gzip write: {}", e))?;
    enc.finish().map_err(|e| format!("gzip finish: {}", e))
}

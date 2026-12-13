use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const RECENT_MAX: usize = 24;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecentRecord {
    path: String,
    #[serde(rename = "openedAt", default)]
    opened_at: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecentProject {
    pub path: String,
    pub name: String,
    pub mode: String,
    pub mtime: f64,
    pub preview: Option<String>,
}

fn recent_file(data_dir: &Path) -> PathBuf {
    data_dir.join("recent.json")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn normalize_abs(p: &str) -> String {
    let path = PathBuf::from(p);
    if path.is_absolute() {
        path.to_string_lossy().to_string()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path).to_string_lossy().to_string()
    } else {
        p.to_string()
    }
}

fn project_name(dcp_path: &str) -> String {
    let p = Path::new(dcp_path);
    let base = p
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(dcp_path);
    if base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".dcp") {
        base[..base.len() - 4].to_string()
    } else {
        base.to_string()
    }
}

fn read_recent_records(data_dir: &Path) -> Vec<RecentRecord> {
    let Ok(raw) = fs::read_to_string(recent_file(data_dir)) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let path = item.get("path")?.as_str()?.to_string();
            if path.is_empty() {
                return None;
            }
            let opened_at = item
                .get("openedAt")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            Some(RecentRecord { path, opened_at })
        })
        .collect()
}

pub fn list_recent(data_dir: &Path) -> Vec<RecentProject> {
    let records = read_recent_records(data_dir);
    let mut out = Vec::new();
    for rec in records {
        let path = Path::new(&rec.path);
        if !path.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(path) else {
            continue;
        };
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        let parsed = serde_json::from_str::<Value>(&raw).ok();
        let mode = parsed
            .as_ref()
            .and_then(|v| v.get("mode"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let preview = parsed
            .as_ref()
            .and_then(|v| v.get("preview"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        out.push(RecentProject {
            path: rec.path.clone(),
            name: project_name(&rec.path),
            mode,
            mtime,
            preview,
        });
    }
    out
}

pub fn remember_recent(data_dir: &Path, dcp_path: &str) -> Vec<RecentProject> {
    let abs = normalize_abs(dcp_path);
    let mut records: Vec<RecentRecord> = read_recent_records(data_dir)
        .into_iter()
        .filter(|r| !normalize_abs(&r.path).eq_ignore_ascii_case(&abs))
        .collect();
    records.insert(
        0,
        RecentRecord {
            path: abs,
            opened_at: now_ms(),
        },
    );
    records.truncate(RECENT_MAX);
    let target = recent_file(data_dir);
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(&records) {
        let _ = fs::write(&target, format!("{text}\n"));
    }
    list_recent(data_dir)
}

pub fn load_dcp_raw(dcp_path: &str) -> Value {
    match fs::read_to_string(dcp_path) {
        Ok(raw) => json!({ "ok": true, "raw": raw }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

pub fn save_dcp_raw(dcp_path: &str, raw: &str) -> Value {
    let path = Path::new(dcp_path);
    if let Some(parent) = path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return json!({ "ok": false, "error": e.to_string() });
        }
    }
    match fs::write(path, raw) {
        Ok(()) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

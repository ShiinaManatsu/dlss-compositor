use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::orchestrator::ExportRequest;
use crate::win_util::dir_bytes;

pub const PAUSE_ROOT_DIR: &str = ".dlss-pause";
const INDEX_FILE: &str = "paused_jobs.json";
const MANIFEST_FILE: &str = "pause.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PausedJob {
    pub id: String,
    pub name: String,
    pub pause_dir: String,
    pub dcp_path: Option<String>,
    pub paused_at: i64,
    pub request: ExportRequest,
    pub output_template: String,
    pub output_version: u32,
    pub frame_start: i64,
    pub frame_end: i64,
    /// Next Blender frame number that still needs to be written to output.
    pub next_frame: i64,
    pub completed_input_frames: i64,
    pub completed_output_frames: i64,
    pub total_input_frames: i64,
    pub total_output_frames: i64,
    /// Relative paths inside `pause_dir` for finalized video parts (`parts/part_001.mov`, ...).
    #[serde(default)]
    pub parts: Vec<String>,
    /// Relative paths inside `pause_dir` for finalized NR guide video parts.
    #[serde(default)]
    pub nr_buffer_parts: Vec<String>,
    #[serde(default)]
    pub cached_exr_count: usize,
    #[serde(default)]
    pub cache_bytes: u64,
    #[serde(default)]
    pub preview_jpeg_b64: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PausedIndexEntry {
    id: String,
    pause_dir: String,
}

fn index_path(data_dir: &Path) -> PathBuf {
    data_dir.join(INDEX_FILE)
}

fn read_index(data_dir: &Path) -> Vec<PausedIndexEntry> {
    let p = index_path(data_dir);
    let Ok(raw) = fs::read_to_string(&p) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn write_index(data_dir: &Path, entries: &[PausedIndexEntry]) {
    let _ = fs::create_dir_all(data_dir);
    if let Ok(raw) = serde_json::to_string_pretty(entries) {
        let _ = fs::write(index_path(data_dir), raw);
    }
}

pub fn load_manifest(pause_dir: &Path) -> Option<PausedJob> {
    let raw = fs::read_to_string(pause_dir.join(MANIFEST_FILE)).ok()?;
    let mut job: PausedJob = serde_json::from_str(&raw).ok()?;
    job.pause_dir = pause_dir.to_string_lossy().to_string();
    job.cache_bytes = dir_bytes(pause_dir);
    Some(job)
}

pub fn save_manifest(data_dir: &Path, job: &mut PausedJob) -> Result<(), String> {
    let dir = PathBuf::from(&job.pause_dir);
    fs::create_dir_all(&dir).map_err(|e| format!("无法创建暂停缓存目录：{e}"))?;
    job.cache_bytes = dir_bytes(&dir);
    let raw = serde_json::to_string_pretty(job).map_err(|e| e.to_string())?;
    fs::write(dir.join(MANIFEST_FILE), raw).map_err(|e| format!("写入暂停元数据失败：{e}"))?;

    let mut entries = read_index(data_dir);
    entries.retain(|e| e.id != job.id);
    entries.insert(
        0,
        PausedIndexEntry {
            id: job.id.clone(),
            pause_dir: job.pause_dir.clone(),
        },
    );
    write_index(data_dir, &entries);
    Ok(())
}

pub fn list_paused(data_dir: &Path) -> Vec<PausedJob> {
    let entries = read_index(data_dir);
    let mut alive_entries = Vec::new();
    let mut jobs = Vec::new();
    let mut dirty = false;

    for entry in entries {
        let dir = PathBuf::from(&entry.pause_dir);
        if let Some(job) = load_manifest(&dir) {
            alive_entries.push(entry);
            jobs.push(job);
        } else {
            dirty = true;
        }
    }
    if dirty {
        write_index(data_dir, &alive_entries);
    }
    jobs.sort_by(|a, b| b.paused_at.cmp(&a.paused_at));
    jobs
}

pub fn get_paused(data_dir: &Path, id: &str) -> Option<PausedJob> {
    list_paused(data_dir).into_iter().find(|j| j.id == id)
}

pub fn remove_paused(data_dir: &Path, id: &str, delete_files: bool) -> Result<(), String> {
    let mut entries = read_index(data_dir);
    let target = entries.iter().find(|e| e.id == id).cloned();
    entries.retain(|e| e.id != id);
    write_index(data_dir, &entries);

    if delete_files {
        if let Some(entry) = target {
            let dir = PathBuf::from(&entry.pause_dir);
            if dir.exists() {
                fs::remove_dir_all(&dir).map_err(|e| format!("清理暂停缓存失败：{e}"))?;
            }
            // Remove parent `.dlss-pause` folder if empty so exportDir stays clean.
            if let Some(parent) = dir.parent() {
                if parent.file_name().and_then(|n| n.to_str()) == Some(PAUSE_ROOT_DIR) {
                    let _ = fs::remove_dir(parent);
                }
            }
        }
    }
    Ok(())
}

pub fn make_pause_dir(export_dir: &Path, base_stem: &str, stamp: i64) -> (String, PathBuf) {
    let clean: String = base_stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let prefix = if clean.is_empty() { "job" } else { &clean };
    let id = format!("{prefix}-{stamp}");
    let dir = export_dir.join(PAUSE_ROOT_DIR).join(&id);
    (id, dir)
}

/// Copy only `dlssconfig.json` and `luts/*` from MemFS into `cache_root`.
/// Unconsumed EXR buffers in MemFS are intentionally discarded on pause so
/// pausing is instant and leaves zero multi-GB EXR caches on disk; resuming
/// re-renders a 12-frame warmup window cleanly before the next output frame.
pub fn backup_ram_buffers(ram_dir: &Path, cache_root: &Path) -> Result<usize, String> {
    if cache_root.exists() {
        let _ = fs::remove_dir_all(cache_root);
    }
    fs::create_dir_all(cache_root).map_err(|e| format!("创建缓存目录失败：{e}"))?;

    // 1. dlssconfig.json
    let cfg_src = ram_dir.join("dlssconfig.json");
    if cfg_src.is_file() {
        fs::copy(&cfg_src, cache_root.join("dlssconfig.json"))
            .map_err(|e| format!("备份 dlssconfig.json 失败：{e}"))?;
    }

    // 2. luts/
    let luts_src = ram_dir.join("luts");
    if luts_src.is_dir() {
        copy_dir_all(&luts_src, &cache_root.join("luts"))?;
    }

    Ok(0)
}

/// Restore `dlssconfig.json` and `luts/*` from `cache_root` into MemFS.
pub fn restore_ram_buffers(cache_root: &Path, ram_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(ram_dir).map_err(|e| format!("创建内存缓存目录失败：{e}"))?;

    let cfg_src = cache_root.join("dlssconfig.json");
    if cfg_src.is_file() {
        fs::copy(&cfg_src, ram_dir.join("dlssconfig.json"))
            .map_err(|e| format!("恢复 dlssconfig.json 失败：{e}"))?;
    }

    let luts_src = cache_root.join("luts");
    if luts_src.is_dir() {
        copy_dir_all(&luts_src, &ram_dir.join("luts"))?;
    }

    Ok(())
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("创建目录 {} 失败：{e}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("读取目录 {} 失败：{e}", src.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        let out = dst.join(entry.file_name());
        if let Ok(meta) = entry.metadata() {
            if meta.is_dir() {
                copy_dir_all(&p, &out)?;
            } else if meta.is_file() {
                fs::copy(&p, &out).map_err(|e| format!("拷贝 {} 失败：{e}", p.display()))?;
            }
        }
    }
    Ok(())
}

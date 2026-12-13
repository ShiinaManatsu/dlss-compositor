use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;

use crate::blender_log::BlenderLog;
use crate::pause_store::{self, PausedJob};
use crate::rolling_render::{
    estimate_rolling_frame_bytes, estimate_window_frame_bytes, phase_label, plan_ram_windows,
    plan_rolling_render, ram_window_budget, RollingRender,
};
use crate::rpc::StdioRpcClient;
use crate::win_util::{kill_process_tree, memory_status, run_elevated, CommandExtNoWindow};
use crate::winfsp::{
    default_cache_limit_gb, effective_cache_budget, find_memfs_exe, find_winfsp_bin,
    find_winfsp_msi, max_cache_limit_gb, WinFspMount, GIB,
};

const NR_RESERVED: &str = "请在 NR / FG 工具中导出";

const BLENDER_CANDIDATES: &[&str] = &[
    r"D:\Games\SteamLibrary\steamapps\common\Blender\blender.exe",
    r"C:\Program Files\Blender Foundation\Blender 5.3\blender.exe",
    r"C:\Program Files\Blender Foundation\Blender 5.2\blender.exe",
    r"C:\Program Files\Blender Foundation\Blender 5.1\blender.exe",
];

const CLI_CANDIDATES: &[&str] = &[
    r"build\x64-windows-msvc-release\Release\dlss-compositor-cli.exe",
    r"build\x64-windows-msvc-debug\Debug\dlss-compositor-cli.exe",
    r"build\Release\dlss-compositor-cli.exe",
];

fn rr_quality_percent(quality: &str) -> Option<u32> {
    match quality.to_ascii_uppercase().as_str() {
        "DLAA" => Some(100),
        "QUALITY" => Some(67),
        "BALANCED" => Some(58),
        "PERFORMANCE" => Some(51),
        _ => None,
    }
}

fn parse_fg(val: Option<&Value>) -> u32 {
    let Some(v) = val else { return 0 };
    if let Some(n) = v.as_u64() {
        return n as u32;
    }
    if let Some(s) = v.as_str() {
        let lower = s.trim().to_ascii_lowercase();
        let stripped = lower.trim_end_matches('x');
        if let Ok(n) = stripped.parse::<u32>() {
            return n;
        }
    }
    0
}

fn is_video_format(fmt: &str) -> bool {
    matches!(
        fmt.to_ascii_lowercase().as_str(),
        "prores_422hq" | "h265_hevc" | "h265" | "hevc"
    )
}

fn video_ext(fmt: &str) -> &'static str {
    match fmt.to_ascii_lowercase().as_str() {
        "h265_hevc" | "h265" | "hevc" => ".mp4",
        _ => ".mov",
    }
}

fn expected_output_frames(input_frames: i64, fg: u32) -> i64 {
    let n = input_frames.max(1);
    if fg >= 2 {
        let m = fg as i64;
        m * n - (m - 1)
    } else {
        n
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SceneOverrides {
    pub percentage: Option<i64>,
    pub frame_start: Option<i64>,
    pub frame_end: Option<i64>,
    pub samples: Option<i64>,
    pub use_adaptive_sampling: Option<bool>,
    pub adaptive_threshold: Option<f64>,
    pub adaptive_min_samples: Option<i64>,
    pub time_limit: Option<f64>,
    pub use_denoising: Option<bool>,
    pub denoiser: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    pub blend: String,
    pub mode: String,
    pub quality: String,
    pub frame_start: i64,
    pub frame_end: i64,
    pub output_width: Option<u64>,
    pub output_height: Option<u64>,
    pub output_format: String,
    pub export_dir: String,
    pub output_template: Option<String>,
    pub output_version: Option<u32>,
    pub dcp_path: Option<String>,
    pub window: Option<i64>,
    pub blender: Option<String>,
    pub cli: Option<String>,
    pub overrides: Option<SceneOverrides>,
    pub percentage: Option<i64>,
    pub samples: Option<i64>,
    pub native_res_buffers: Option<bool>,
    pub nr_buffer: Option<bool>,
    pub perf_persistent: Option<bool>,
    pub perf_hourly_recycle: Option<bool>,
    pub perf_camera_cull: Option<bool>,
    pub camera_cull_margin: Option<f64>,
    pub perf_distance_cull: Option<bool>,
    pub distance_cull_margin: Option<f64>,
    pub perf_tile_size: Option<i64>,
    pub parallel_segments: Option<i64>,
    pub fg: Option<Value>,
    pub effective_percentage: Option<i64>,
    pub ram_window_frames: Option<i64>,
    pub cache_limit_gb: Option<f64>,
    /// Legacy alias from older .dcp / clients.
    pub ramdisk_gb: Option<f64>,
}

/// Safe runtime/performance overrides applied on top of a paused job's saved request.
/// Immutable stream/DLSS parameters (resolution, codec, mode, quality, FG, frame range, etc.)
/// always remain locked to the paused snapshot.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeOverrides {
    /// `Some(0)` or `Some(1)` switches to single-process; `Some(2..=6)` sets parallel workers.
    pub parallel_segments: Option<i64>,
    pub cache_limit_gb: Option<f64>,
    pub perf_persistent: Option<bool>,
    pub perf_hourly_recycle: Option<bool>,
    pub perf_camera_cull: Option<bool>,
    pub camera_cull_margin: Option<f64>,
    pub perf_distance_cull: Option<bool>,
    pub distance_cull_margin: Option<f64>,
    pub perf_tile_size: Option<i64>,
    pub window: Option<i64>,
}

pub type EventSink = Arc<dyn Fn(Value) + Send + Sync>;

struct ActiveJobMeta {
    request: ExportRequest,
    output_template: String,
    output_version: u32,
    export_dir: PathBuf,
    orig_frame_start: i64,
    orig_frame_end: i64,
    warmup_count: i64,
    prior_completed_inputs: i64,
    prior_completed_outputs: i64,
    total_input_frames: i64,
    total_output_frames: i64,
    last_dlss_consumed: i64,
    last_output_written: i64,
    last_preview_b64: Option<String>,
    pause_id: Option<String>,
    pause_dir: Option<PathBuf>,
    video_parts: Vec<String>,
    nr_buffer_parts: Vec<String>,
    current_part_rel: Option<String>,
    current_nr_part_rel: Option<String>,
}

struct JobState {
    session: u64,
    running: bool,
    stopping: bool,
    pausing: bool,
    settled: bool,
    last_stop_finalized: bool,
    stop_deadline: Option<Instant>,
    producer_error: Option<String>,
    blender_pid: Option<u32>,
    cli: Option<StdioRpcClient>,
    cli_path: Option<String>,
    cli_log_active: bool,
    poll_task: Option<JoinHandle<()>>,
    native_task: Option<JoinHandle<()>>,
    rolling: Option<Arc<RollingRender>>,
    memfs: Option<WinFspMount>,
    cache_dir: Option<PathBuf>,
    nr_buffer_dir: Option<PathBuf>,
    cache_budget_bytes: u64,
    meta: Option<ActiveJobMeta>,
}

struct NrState {
    cli: Option<StdioRpcClient>,
    cli_path: Option<String>,
    cli_log_active: bool,
    export_active: bool,
    stop_requested: bool,
    poll_task: Option<JoinHandle<()>>,
}

pub struct PipelineOrchestrator {
    backend_dir: PathBuf,
    packaged: bool,
    log_dir: PathBuf,
    data_dir: PathBuf,
    cli_log: AtomicBool,
    emit: EventSink,
    job: Arc<Mutex<JobState>>,
    settle_notify: Arc<Notify>,
    nr: Arc<Mutex<NrState>>,
    shutdown_done: AtomicBool,
}

impl PipelineOrchestrator {
    pub fn new(
        backend_dir: PathBuf,
        packaged: bool,
        log_dir: PathBuf,
        data_dir: PathBuf,
        emit: EventSink,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend_dir,
            packaged,
            log_dir,
            data_dir,
            cli_log: AtomicBool::new(!packaged),
            emit,
            job: Arc::new(Mutex::new(JobState {
                session: 0,
                running: false,
                stopping: false,
                pausing: false,
                settled: false,
                last_stop_finalized: false,
                stop_deadline: None,
                producer_error: None,
                blender_pid: None,
                cli: None,
                cli_path: None,
                cli_log_active: false,
                poll_task: None,
                native_task: None,
                rolling: None,
                memfs: None,
                cache_dir: None,
                nr_buffer_dir: None,
                cache_budget_bytes: 3 * GIB,
                meta: None,
            })),
            settle_notify: Arc::new(Notify::new()),
            nr: Arc::new(Mutex::new(NrState {
                cli: None,
                cli_path: None,
                cli_log_active: false,
                export_active: false,
                stop_requested: false,
                poll_task: None,
            })),
            shutdown_done: AtomicBool::new(false),
        })
    }

    pub fn list_paused_jobs(&self) -> Vec<PausedJob> {
        pause_store::list_paused(&self.data_dir)
    }

    pub fn delete_paused_job(&self, id: &str) -> Value {
        match pause_store::remove_paused(&self.data_dir, id, true) {
            Ok(()) => json!({ "ok": true }),
            Err(e) => json!({ "ok": false, "error": e }),
        }
    }

    pub fn set_cli_log(&self, enabled: bool) {
        self.cli_log.store(enabled, Ordering::Release);
    }

    fn cli_log_enabled(&self) -> bool {
        self.cli_log.load(Ordering::Acquire)
    }

    fn emit_event(&self, event: Value) {
        (self.emit)(event);
    }

    fn find_blender(&self, explicit: Option<&str>) -> Option<String> {
        if let Some(p) = explicit {
            if !p.is_empty() && Path::new(p).is_file() {
                return Some(p.to_string());
            }
        }
        if let Ok(env) = std::env::var("BLENDER_EXE") {
            if !env.is_empty() && Path::new(&env).is_file() {
                return Some(env);
            }
        }
        for cand in BLENDER_CANDIDATES {
            if Path::new(cand).is_file() {
                return Some((*cand).to_string());
            }
        }
        None
    }

    fn find_cli(&self, explicit: Option<&str>) -> Option<String> {
        if let Some(p) = explicit {
            if !p.is_empty() && Path::new(p).is_file() {
                return Some(p.to_string());
            }
        }
        if let Ok(env) = std::env::var("DLSS_COMPOSITOR_CLI") {
            if !env.is_empty() && Path::new(&env).is_file() {
                return Some(env);
            }
        }
        if self.packaged {
            let bundled = self.backend_dir.join("cli").join("dlss-compositor-cli.exe");
            return bundled.is_file().then(|| bundled.to_string_lossy().to_string());
        }
        for rel in CLI_CANDIDATES {
            let full = self.backend_dir.join(rel);
            if full.is_file() {
                return Some(full.to_string_lossy().to_string());
            }
        }
        None
    }

    pub async fn probe(&self) -> Value {
        let blender = self.find_blender(None);
        let cli = self.find_cli(None);
        let winfsp_bin = find_winfsp_bin();
        let memfs = find_memfs_exe(&self.backend_dir);
        let msi = find_winfsp_msi(&self.backend_dir);
        let (total_phys, avail_phys) = memory_status().unwrap_or((32 * GIB, 16 * GIB));
        let default_gb = default_cache_limit_gb(total_phys);
        let max_gb = max_cache_limit_gb(total_phys);

        json!({
            "blender": match blender {
                Some(p) => json!({ "ok": true, "path": p }),
                None => json!({ "ok": false }),
            },
            "cli": match cli {
                Some(p) => json!({ "ok": true, "path": p }),
                None => json!({ "ok": false }),
            },
            "winfsp": {
                "ok": winfsp_bin.is_some() && memfs.is_some(),
                "driverOk": winfsp_bin.is_some(),
                "memfsOk": memfs.is_some(),
                "binDir": winfsp_bin.as_ref().map(|p| p.to_string_lossy().to_string()),
                "msiAvailable": msi.is_some(),
            },
            "memory": {
                "totalBytes": total_phys,
                "availBytes": avail_phys,
                "defaultCacheGb": default_gb,
                "maxCacheGb": max_gb,
            },
        })
    }

    pub fn install_winfsp(&self) -> Value {
        let Some(msi) = find_winfsp_msi(&self.backend_dir) else {
            return json!({ "ok": false, "error": "找不到内置的 winfsp.msi" });
        };
        let params = format!("/i \"{}\"", msi.to_string_lossy());
        if run_elevated("msiexec.exe", &params) {
            json!({ "ok": true })
        } else {
            json!({ "ok": false, "error": "无法启动 WinFsp 安装程序（可能被取消 UAC）" })
        }
    }

    pub async fn inspect(&self, blend: &str) -> Value {
        self.emit_event(json!({ "type": "inspect_start", "blend": blend }));
        let Some(blender) = self.find_blender(None) else {
            let error = "找不到 blender.exe";
            self.emit_event(json!({ "type": "inspect_error", "error": error }));
            return json!({ "ok": false, "error": error });
        };
        if blend.is_empty() || !Path::new(blend).is_file() {
            let error = "请选择 .blend 文件";
            self.emit_event(json!({ "type": "inspect_error", "error": error }));
            return json!({ "ok": false, "error": error });
        }

        let _ = fs::create_dir_all(&self.log_dir);
        let stamp = chrono::Utc::now().timestamp_millis();
        let json_out = self
            .log_dir
            .join(format!("inspect-{}-{stamp}.json", std::process::id()));
        let inspect_py = self.backend_dir.join("pipeline").join("inspect_blend.py");

        let args = vec![
            "-b".to_string(),
            blend.to_string(),
            "--python-exit-code".to_string(),
            "1".to_string(),
            "--python".to_string(),
            inspect_py.to_string_lossy().to_string(),
            "--".to_string(),
            "--json-out".to_string(),
            json_out.to_string_lossy().to_string(),
        ];

        let mut cmd = Command::new(&blender);
        cmd.args(&args)
            .current_dir(&self.backend_dir)
            .no_window()
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let output = match tokio::time::timeout(Duration::from_secs(240), cmd.output()).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                let error = e.to_string();
                self.emit_event(json!({ "type": "inspect_error", "error": error }));
                return json!({ "ok": false, "error": error });
            }
            Err(_) => {
                let error = "blender.exe timeout";
                self.emit_event(json!({ "type": "inspect_error", "error": error }));
                return json!({ "ok": false, "error": error });
            }
        };

        let mut scene: Option<Value> = None;
        if json_out.is_file() {
            match fs::read_to_string(&json_out) {
                Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                    Ok(v) => scene = Some(v),
                    Err(e) => {
                        let _ = fs::remove_file(&json_out);
                        let error = format!("inspect JSON 损坏: {e}");
                        self.emit_event(json!({ "type": "inspect_error", "error": error }));
                        return json!({ "ok": false, "error": error });
                    }
                },
                Err(e) => {
                    let _ = fs::remove_file(&json_out);
                    let error = format!("读取场景 JSON 失败: {e}");
                    self.emit_event(json!({ "type": "inspect_error", "error": error }));
                    return json!({ "ok": false, "error": error });
                }
            }
            let _ = fs::remove_file(&json_out);
        }

        let Some(scene_val) = scene else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let code = output.status.code().unwrap_or(1);
            let error = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout.chars().rev().take(800).collect::<String>().chars().rev().collect()
            } else {
                format!("读取场景失败 (exit {code})")
            };
            self.emit_event(json!({ "type": "inspect_error", "error": error }));
            return json!({ "ok": false, "error": error });
        };

        if scene_val.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            let error = scene_val
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("读取场景失败")
                .to_string();
            self.emit_event(json!({ "type": "inspect_error", "error": error }));
            return json!({ "ok": false, "error": error });
        }

        let mut done_ev = scene_val.clone();
        if let Some(map) = done_ev.as_object_mut() {
            map.insert("type".to_string(), json!("inspect_done"));
        }
        self.emit_event(done_ev);
        json!({ "ok": true, "scene": scene_val })
    }

    async fn ensure_cli(&self, cli_path: &str, export_dir: &Path) -> Result<StdioRpcClient, String> {
        let log_enabled = self.cli_log_enabled();
        {
            let g = self.job.lock().await;
            if let (Some(rpc), Some(prev)) = (&g.cli, &g.cli_path) {
                if rpc.is_alive() && prev == cli_path && g.cli_log_active == log_enabled {
                    return Ok(rpc.clone());
                }
            }
        }
        self.discard_cli().await;

        let cwd = Path::new(cli_path)
            .parent()
            .unwrap_or(&self.backend_dir)
            .to_path_buf();

        let _ = fs::create_dir_all(&self.log_dir);
        let mut cmd = Command::new(cli_path);
        cmd.arg("--rpc-stdio")
            .current_dir(&cwd)
            .env("DLSS_COMPOSITOR_LOG_DIR", &self.log_dir)
            .no_window()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());

        let stderr_path = export_dir.join("cli.stderr.log");
        if log_enabled {
            let file = File::create(&stderr_path).map_err(|e| e.to_string())?;
            cmd.stderr(std::process::Stdio::from(file));
            if std::env::var("DLSS_COMPOSITOR_LOG").is_err() {
                cmd.env("DLSS_COMPOSITOR_LOG", "info");
            }
        } else {
            cmd.stderr(std::process::Stdio::null());
        }

        let child = cmd.spawn().map_err(|e| format!("启动 CLI 失败: {e}"))?;
        let pid = child.id();
        let rpc = StdioRpcClient::new(child)?;

        if log_enabled {
            self.emit_event(json!({
                "type": "cli_pid",
                "pid": pid,
                "stderr": stderr_path.to_string_lossy(),
            }));
        } else {
            self.emit_event(json!({ "type": "cli_pid", "pid": pid }));
        }

        let mut g = self.job.lock().await;
        g.cli = Some(rpc.clone());
        g.cli_path = Some(cli_path.to_string());
        g.cli_log_active = log_enabled;
        Ok(rpc)
    }

    async fn discard_cli(&self) {
        let old = {
            let mut g = self.job.lock().await;
            g.cli_path = None;
            g.cli.take()
        };
        if let Some(rpc) = old {
            rpc.close_and_kill().await;
        }
    }

    fn build_inject_args(
        &self,
        req: &ExportRequest,
        output_dir: &Path,
        buffer_pass: &str,
        percentage: Option<i64>,
        frame_start: i64,
        frame_end: i64,
        skip_config: bool,
        dry_run: bool,
        config_dir: Option<&Path>,
    ) -> Vec<String> {
        let inject = self.backend_dir.join("pipeline").join("inject.py");
        let mut args = vec![
            "-b".to_string(),
            req.blend.clone(),
            "--python-exit-code".to_string(),
            "1".to_string(),
            "--python".to_string(),
            inject.to_string_lossy().to_string(),
            "--".to_string(),
            "--output-dir".to_string(),
            output_dir.to_string_lossy().to_string(),
            "--quality".to_string(),
            req.quality.clone(),
            "--mode".to_string(),
            req.mode.clone(),
        ];

        let mut ov = req.overrides.clone().unwrap_or_default();
        if ov.percentage.is_none() {
            ov.percentage = req.percentage;
        }
        if ov.samples.is_none() {
            ov.samples = req.samples;
        }
        if req.mode == "rr" {
            ov.use_denoising = None;
            ov.denoiser = None;
        }
        ov.frame_start = Some(frame_start);
        ov.frame_end = Some(frame_end);
        if let Some(p) = percentage {
            ov.percentage = Some(p);
        }
        if buffer_pass == "guides" {
            ov.percentage = Some(100);
            ov.samples = Some(1);
            ov.use_adaptive_sampling = Some(false);
            ov.use_denoising = Some(false);
        }

        if let Some(v) = ov.percentage {
            args.extend(["--percentage".into(), v.to_string()]);
        }
        if let Some(v) = ov.frame_start {
            args.extend(["--frame-start".into(), v.to_string()]);
        }
        if let Some(v) = ov.frame_end {
            args.extend(["--frame-end".into(), v.to_string()]);
        }
        if let Some(v) = ov.samples {
            args.extend(["--samples".into(), v.to_string()]);
        }
        if let Some(v) = ov.use_adaptive_sampling {
            args.extend(["--use-adaptive-sampling".into(), v.to_string()]);
        }
        if let Some(v) = ov.adaptive_threshold {
            args.extend(["--adaptive-threshold".into(), v.to_string()]);
        }
        if let Some(v) = ov.adaptive_min_samples {
            args.extend(["--adaptive-min-samples".into(), v.to_string()]);
        }
        if let Some(v) = ov.time_limit {
            args.extend(["--time-limit".into(), v.to_string()]);
        }
        if let Some(v) = ov.use_denoising {
            args.extend(["--use-denoising".into(), v.to_string()]);
        }
        if let Some(ref v) = ov.denoiser {
            if !v.is_empty() {
                args.extend(["--denoiser".into(), v.clone()]);
            }
        }

        if let Some(v) = req.perf_persistent {
            args.extend(["--perf-persistent".into(), v.to_string()]);
        }
        if let Some(v) = req.perf_camera_cull {
            args.extend(["--perf-camera-cull".into(), v.to_string()]);
        }
        if let Some(v) = req.camera_cull_margin {
            args.extend(["--camera-cull-margin".into(), v.to_string()]);
        }
        if let Some(v) = req.perf_distance_cull {
            args.extend(["--perf-distance-cull".into(), v.to_string()]);
        }
        if let Some(v) = req.distance_cull_margin {
            args.extend(["--distance-cull-margin".into(), v.to_string()]);
        }
        if let Some(v) = req.perf_tile_size {
            args.extend(["--tile-size".into(), v.to_string()]);
        }
        if req.mode == "rr" {
            args.extend([
                "--engine".into(),
                "CYCLES".into(),
                "--sampling-pattern".into(),
                "TABULATED_SOBOL".into(),
            ]);
        }
        if let Some(w) = req.output_width {
            if w > 0 {
                args.extend(["--output-width".into(), w.to_string()]);
            }
        }
        if let Some(h) = req.output_height {
            if h > 0 {
                args.extend(["--output-height".into(), h.to_string()]);
            }
        }
        if buffer_pass != "combined" {
            args.extend(["--pass".into(), buffer_pass.to_string()]);
        }
        if dry_run {
            args.push("--dry-run".into());
        }
        if skip_config {
            args.push("--skip-config".into());
        }
        if let Some(cd) = config_dir {
            args.extend(["--config-dir".into(), cd.to_string_lossy().to_string()]);
        }
        args.extend(["--config-frame-start".into(), frame_start.to_string()]);
        args.extend(["--config-frame-end".into(), frame_end.to_string()]);
        args
    }

    fn handle_blender_line(&self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("DLSS_EVENT:") {
            if let Ok(mut payload) = serde_json::from_str::<Value>(rest) {
                let ev_name = payload
                    .get("event")
                    .and_then(|v| v.as_str())
                    .unwrap_or("blender")
                    .to_string();
                if ev_name == "bake_progress" {
                    let pct = payload
                        .get("percent")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0)
                        .clamp(0.0, 1.0);
                    self.emit_event(json!({
                        "type": "engine_progress",
                        "percent": pct,
                        "phase": "prepare",
                    }));
                }
                if let Some(map) = payload.as_object_mut() {
                    map.insert("type".to_string(), json!(ev_name));
                }
                self.emit_event(payload);
                return;
            }
        }
        let truncated: String = trimmed.chars().take(300).collect();
        self.emit_event(json!({ "type": "blender_log", "line": truncated }));
    }

    async fn spawn_and_wait_blender(
        self: &Arc<Self>,
        blender: &str,
        args: Vec<String>,
        label: &str,
        emit_start_phase: Option<&str>,
    ) -> Result<i32, String> {
        self.abandon_blender().await;
        let mut cmd = Command::new(blender);
        cmd.args(&args)
            .current_dir(&self.backend_dir)
            .no_window()
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| format!("启动 Blender 失败: {e}"))?;
        let pid = child.id();
        {
            let mut g = self.job.lock().await;
            g.blender_pid = pid;
        }

        let blog = self
            .cli_log_enabled()
            .then(|| BlenderLog::new(self.log_dir.clone(), label, pid, &args));

        if let Some(phase) = emit_start_phase {
            self.emit_event(json!({
                "type": "blender_start",
                "message": if phase == "config" { "写 dlssconfig / LUT，不渲染" } else { "启动 Blender" },
                "cmd": args,
            }));
        } else {
            self.emit_event(json!({ "type": "blender_pid", "pid": pid, "cmd": args }));
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let out_handle = stdout.map(|s| {
            let this = Arc::clone(self);
            let blog_c = blog.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(s).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(ref b) = blog_c {
                        b.record_line("stdout", &line);
                    }
                    this.handle_blender_line(&line);
                }
            })
        });
        let err_handle = stderr.map(|s| {
            let this = Arc::clone(self);
            let blog_c = blog.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(s).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(ref b) = blog_c {
                        b.record_line("stderr", &line);
                    }
                    this.handle_blender_line(&line);
                }
            })
        });

        let status = child.wait().await.map_err(|e| e.to_string())?;
        if let Some(h) = out_handle {
            let _ = h.await;
        }
        if let Some(h) = err_handle {
            let _ = h.await;
        }
        let code = status.code().unwrap_or(1);
        if let Some(ref b) = blog {
            b.record_exit(status.code());
        }
        {
            let mut g = self.job.lock().await;
            if g.blender_pid == pid {
                g.blender_pid = None;
            }
        }
        if let Some(phase) = emit_start_phase {
            self.emit_event(json!({ "type": "blender_exit", "code": code, "phase": phase }));
        } else {
            self.emit_event(json!({ "type": "blender_exit", "code": code }));
        }
        Ok(code)
    }

    async fn abandon_blender(&self) {
        let pid = {
            let mut g = self.job.lock().await;
            g.blender_pid.take()
        };
        if let Some(p) = pid {
            kill_process_tree(p);
        }
    }

    pub async fn start(self: &Arc<Self>, req: ExportRequest) -> Value {
        self.launch_job_internal(req, None).await
    }

    pub async fn resume_paused(
        self: &Arc<Self>,
        pause_id: &str,
        overrides: Option<ResumeOverrides>,
    ) -> Value {
        let Some(paused) = pause_store::get_paused(&self.data_dir, pause_id) else {
            return json!({ "ok": false, "error": "找不到该暂停任务的缓存目录" });
        };
        if paused.next_frame > paused.frame_end {
            return json!({ "ok": false, "error": "该暂停任务已无剩余帧需要渲染" });
        }
        let mut req = paused.request.clone();
        req.output_template = Some(paused.output_template.clone());
        req.output_version = Some(paused.output_version);
        if req.dcp_path.is_none() {
            req.dcp_path = paused.dcp_path.clone();
        }
        if let Some(ov) = overrides {
            if let Some(p) = ov.parallel_segments {
                req.parallel_segments = if p >= 2 { Some(p.clamp(2, 6)) } else { None };
            }
            if let Some(gb) = ov.cache_limit_gb {
                if gb.is_finite() && gb > 0.0 {
                    req.cache_limit_gb = Some(gb);
                }
            }
            if let Some(v) = ov.perf_persistent {
                req.perf_persistent = Some(v);
            }
            if let Some(v) = ov.perf_hourly_recycle {
                req.perf_hourly_recycle = Some(v);
            }
            if let Some(v) = ov.perf_camera_cull {
                req.perf_camera_cull = Some(v);
                req.camera_cull_margin = if v { ov.camera_cull_margin } else { None };
            } else if ov.camera_cull_margin.is_some() {
                req.camera_cull_margin = ov.camera_cull_margin;
            }
            if let Some(v) = ov.perf_distance_cull {
                req.perf_distance_cull = Some(v);
                req.distance_cull_margin = if v { ov.distance_cull_margin } else { None };
            } else if ov.distance_cull_margin.is_some() {
                req.distance_cull_margin = ov.distance_cull_margin;
            }
            if let Some(tile) = ov.perf_tile_size {
                if tile > 0 {
                    req.perf_tile_size = Some(tile);
                }
            }
            if let Some(win) = ov.window {
                if win > 0 {
                    req.window = Some(win);
                }
            }
        }
        // Dual-pass SR (native-res buffers with render scale < 100%) cannot run multi-worker;
        // clamp parallel_segments so resuming with current Export page overrides never errors.
        let native = req.native_res_buffers.unwrap_or(false);
        let eff_pct = req
            .effective_percentage
            .or_else(|| req.overrides.as_ref().and_then(|o| o.percentage))
            .or(req.percentage)
            .unwrap_or(100);
        if native && req.mode == "sr" && eff_pct < 100 {
            req.parallel_segments = None;
        }
        self.launch_job_internal(req, Some(paused)).await
    }

    async fn launch_job_internal(
        self: &Arc<Self>,
        req: ExportRequest,
        resuming: Option<PausedJob>,
    ) -> Value {
        if self.job.lock().await.running {
            return json!({ "ok": false, "error": "已有导出任务" });
        }
        if req.mode != "sr" && req.mode != "rr" {
            let err = if req.mode == "nr" { NR_RESERVED } else { "未知模式" };
            return json!({ "ok": false, "error": err });
        }
        if req.frame_end < req.frame_start {
            return json!({ "ok": false, "error": "渲染帧范围无效" });
        }
        let fg = parse_fg(req.fg.as_ref());
        if req.blend.is_empty() || !Path::new(&req.blend).is_file() {
            return json!({ "ok": false, "error": "请选择 .blend 文件" });
        }
        let output_template = req.output_template.clone().unwrap_or_default().trim().to_string();
        if output_template.is_empty() {
            return json!({ "ok": false, "error": "文件名模板无法解析" });
        }
        let Some(blender) = self.find_blender(req.blender.as_deref()) else {
            return json!({ "ok": false, "error": "找不到 blender.exe" });
        };
        let Some(cli) = self.find_cli(req.cli.as_deref()) else {
            return json!({ "ok": false, "error": "找不到 dlss-compositor-cli.exe" });
        };

        let export_dir = PathBuf::from(&req.export_dir);
        if let Err(e) = fs::create_dir_all(&export_dir) {
            return json!({
                "ok": false,
                "error": format!("无法创建导出目录 {}：{e}", export_dir.display())
            });
        }

        let rpc = match self.ensure_cli(&cli, &export_dir).await {
            Ok(r) => r,
            Err(e) => return json!({ "ok": false, "error": e }),
        };

        // Mount an on-demand WinFsp dynamic RAM drive (zero UAC, auto-reclaimed on exit).
        self.unmount_memfs().await;
        let (total_phys, avail_phys) = memory_status().unwrap_or((32 * GIB, 16 * GIB));
        let default_gb = default_cache_limit_gb(total_phys);
        let max_gb = max_cache_limit_gb(total_phys);
        let user_limit_gb = req
            .cache_limit_gb
            .or(req.ramdisk_gb)
            .map(|v| v.round().clamp(1.0, max_gb as f64) as u32)
            .unwrap_or(default_gb);
        let (effective_budget, os_reserve) =
            effective_cache_budget(user_limit_gb, total_phys, avail_phys);
        if effective_budget < 256 * 1024 * 1024 {
            return json!({
                "ok": false,
                "error": format!(
                    "系统剩余可用内存过低（当前可用 {:.1} GB），请关闭其他程序后再导出",
                    avail_phys as f64 / (GIB as f64)
                )
            });
        }

        let mount = match WinFspMount::mount(&self.backend_dir).await {
            Ok(m) => m,
            Err(e) => return json!({ "ok": false, "error": e }),
        };
        let ram_dir = mount.root.join("dlss");
        if let Err(e) = fs::create_dir_all(&ram_dir) {
            mount.unmount().await;
            return json!({ "ok": false, "error": format!("无法初始化内存缓存盘：{e}") });
        }

        let orig_frame_start = req.frame_start;
        let orig_frame_end = req.frame_end;
        let total_input_frames = (orig_frame_end - orig_frame_start + 1).max(1);
        let total_output_frames = expected_output_frames(total_input_frames, fg);

        // Resume window calculation: 12-frame NGX warmup before `next_frame` so
        // SR/RR temporal history (incl. low-spp Cycles RR) and FG boundary
        // interpolations stabilize before writing to the new part.
        const RESUME_WARMUP: i64 = 12;
        let (run_output_begin, run_input_begin, prior_inputs, prior_outputs) =
            if let Some(ref p) = resuming {
                let out_begin = p.next_frame.clamp(orig_frame_start, orig_frame_end);
                let in_begin = if out_begin > orig_frame_start {
                    (out_begin - RESUME_WARMUP).max(orig_frame_start)
                } else {
                    orig_frame_start
                };
                (
                    out_begin,
                    in_begin,
                    p.completed_input_frames.max(0),
                    p.completed_output_frames.max(0),
                )
            } else {
                (orig_frame_start, orig_frame_start, 0, 0)
            };
        let warmup_count = (run_output_begin - run_input_begin).max(0);
        let output_frame_start_index = (prior_outputs + 1).max(1);

        let initial_percent = if total_output_frames > 0 && prior_outputs > 0 {
            (prior_outputs as f64 / total_output_frames as f64).clamp(0.0, 0.99)
        } else {
            0.0
        };

        self.abandon_blender().await;
        let session = {
            let mut g = self.job.lock().await;
            g.session += 1;
            g.running = true;
            g.stopping = false;
            g.pausing = false;
            g.settled = false;
            g.last_stop_finalized = false;
            g.stop_deadline = None;
            g.producer_error = None;
            g.memfs = Some(mount);
            g.cache_dir = Some(ram_dir.clone());
            g.cache_budget_bytes = effective_budget;
            g.nr_buffer_dir = None;
            g.meta = None;
            g.session
        };

        self.emit_event(json!({
            "type": "export_start",
            "mode": req.mode,
            "blend": req.blend,
            "ramDir": ram_dir.to_string_lossy(),
            "exportDir": export_dir.to_string_lossy(),
            "outputTemplate": output_template,
            "frameStart": orig_frame_start,
            "frameEnd": orig_frame_end,
            "resumed": resuming.is_some(),
            "warmupCount": warmup_count,
            "inputBegin": run_input_begin,
            "nextFrame": run_output_begin,
            "initialPercent": initial_percent,
            "fg": fg,
            "willUnmount": false,
        }));

        match rpc.request("getStatus", json!({}), 30_000).await {
            Ok(mut ngx) => {
                if let Some(map) = ngx.as_object_mut() {
                    map.insert("type".into(), json!("ngx_status"));
                    map.insert("cli".into(), json!(cli));
                }
                self.emit_event(ngx);
            }
            Err(e) => {
                let msg = format!("DLSS 引擎启动失败：{e}");
                self.abort_before_poll(session, &msg).await;
                return json!({ "ok": false, "error": msg });
            }
        }

        if !self.is_session_active(session).await {
            return json!({ "ok": false, "error": "导出已停止" });
        }

        let native = req.native_res_buffers.unwrap_or(false);
        let mut pct = req
            .effective_percentage
            .or_else(|| req.overrides.as_ref().and_then(|o| o.percentage))
            .or(req.percentage)
            .unwrap_or(100);
        if native && req.mode == "rr" {
            pct = 100;
        } else if req.mode == "rr" {
            match rr_quality_percent(&req.quality) {
                Some(p) => pct = p as i64,
                None => {
                    let msg = format!(
                        "RR 不支持 {}，请选择 DLAA、高质量、平衡或性能",
                        req.quality
                    );
                    self.abort_before_poll(session, &msg).await;
                    return json!({ "ok": false, "error": msg });
                }
            }
        }

        let dual = native && req.mode == "sr" && pct < 100;
        let worker_count = req.parallel_segments.unwrap_or(0).clamp(0, 6) as usize;
        if worker_count >= 2 && dual {
            let msg = "SR 滚动并行需要关闭原生分辨率缓冲";
            self.abort_before_poll(session, msg).await;
            return json!({ "ok": false, "error": msg });
        }

        let color_dir = ram_dir.join("color");
        let guides_dir = ram_dir.join("guides");
        if dual {
            let _ = fs::create_dir_all(&color_dir);
            let _ = fs::create_dir_all(&guides_dir);
        }

        let nr_buffer_dir = if req.nr_buffer.unwrap_or(false) {
            let base = strip_template_base(&output_template);
            let dir = export_dir.join(format!(
                "{}_dlssbuffer",
                if base.is_empty() { "dlssnrbuffer" } else { &base }
            ));
            let _ = fs::create_dir_all(&dir);
            self.job.lock().await.nr_buffer_dir = Some(dir.clone());
            Some(dir)
        } else {
            None
        };

        // Determine target rolling dir ahead of restore so cached EXRs go straight into it.
        // Use RollingRender for both multi-worker AND single-worker non-dual renders so
        // every long-running Blender process gets automatic per-worker memory recycling.
        let use_rolling = !dual;
        let effective_workers = worker_count.max(1);
        let mut rolling_dir_opt: Option<PathBuf> = None;
        if use_rolling {
            let rdir = ram_dir.join(format!(".roll-{}", chrono::Utc::now().timestamp_millis()));
            if let Err(e) = fs::create_dir_all(&rdir) {
                let msg = format!("创建滚动缓存目录失败：{e}");
                self.abort_before_poll(session, &msg).await;
                return json!({ "ok": false, "error": msg });
            }
            rolling_dir_opt = Some(rdir);
        }

        // Phase 1: Restore cached dlssconfig/LUTs on resume, or bake fresh via Blender.
        let restored_frames: HashSet<i64> = HashSet::new();
        let config_path = ram_dir.join("dlssconfig.json");
        let mut need_bake = true;

        if let Some(ref p) = resuming {
            let cache_root = PathBuf::from(&p.pause_dir).join("cache");
            if cache_root.join("dlssconfig.json").is_file() {
                self.emit_event(json!({
                    "type": "engine_progress",
                    "percent": 0.5,
                    "phase": "prepare",
                }));
                match pause_store::restore_ram_buffers(&cache_root, &ram_dir) {
                    Ok(()) => {
                        need_bake = !config_path.is_file();
                    }
                    Err(e) => {
                        self.abort_before_poll(session, &e).await;
                        return json!({ "ok": false, "error": e });
                    }
                }
            }
        }

        if need_bake {
            self.emit_event(json!({ "type": "engine_progress", "percent": 0, "phase": "prepare" }));
            let bake_args = self.build_inject_args(
                &req,
                &ram_dir,
                "combined",
                Some(pct),
                orig_frame_start,
                orig_frame_end,
                false,
                true,
                Some(&ram_dir),
            );
            match self
                .spawn_and_wait_blender(&blender, bake_args, "config", Some("config"))
                .await
            {
                Ok(0) => {}
                Ok(code) => {
                    let msg = format!("bake dlssconfig 失败（{code}）");
                    self.abort_before_poll(session, &msg).await;
                    return json!({ "ok": false, "error": msg });
                }
                Err(e) => {
                    self.abort_before_poll(session, &e).await;
                    return json!({ "ok": false, "error": e });
                }
            }

            if !self.is_session_active(session).await {
                return json!({ "ok": false, "error": "导出已停止" });
            }
        }

        if !config_path.is_file() {
            let msg = "inject 未写出 dlssconfig.json";
            self.abort_before_poll(session, msg).await;
            return json!({ "ok": false, "error": msg });
        }

        // Optional Rolling Render plan
        let mut input_dir = ram_dir.clone();
        let mut rolling_opt: Option<(Arc<RollingRender>, PathBuf, u64)> = None;
        if let Some(rolling_dir) = rolling_dir_opt.clone() {
            let cfg_text = fs::read_to_string(&config_path).unwrap_or_default();
            let cfg_val: Value = serde_json::from_str(&cfg_text).unwrap_or(Value::Null);
            let rw = cfg_val
                .pointer("/render_resolution/width")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let rh = cfg_val
                .pointer("/render_resolution/height")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if rw == 0 || rh == 0 {
                let msg = "无法读取 EXR 的实际渲染分辨率";
                self.abort_before_poll(session, msg).await;
                return json!({ "ok": false, "error": msg });
            }
            let max_frames = req.ram_window_frames.filter(|&v| v > 0);
            let bpf = estimate_rolling_frame_bytes(rw, rh, &req.mode);
            let (live_total, live_avail) = memory_status().unwrap_or((total_phys, avail_phys));
            let (live_budget, live_reserve) =
                effective_cache_budget(user_limit_gb, live_total, live_avail);
            let plan = match plan_rolling_render(
                (orig_frame_end - run_input_begin + 1).max(1),
                effective_workers,
                bpf,
                live_budget,
                live_reserve.max(os_reserve),
                live_total,
                max_frames,
            ) {
                Ok(p) => p,
                Err(e) => {
                    self.abort_before_poll(session, &e).await;
                    return json!({ "ok": false, "error": e });
                }
            };
            let free_floor = plan.headroom_bytes + plan.bytes_per_frame;
            let this_fail = Arc::clone(self);
            let fail_cb = Arc::new(move |msg: String| {
                let t = Arc::clone(&this_fail);
                tokio::spawn(async move {
                    t.fail_producer(session, msg).await;
                });
            });
            let this_emit = Arc::clone(self);
            let emit_cb = Arc::new(move |ev: Value| {
                this_emit.emit_event(ev);
            });
            let rr = RollingRender::new(
                blender.clone(),
                self.backend_dir.clone(),
                rolling_dir.clone(),
                self.cli_log_enabled().then(|| self.log_dir.clone()),
                run_input_begin,
                orig_frame_end,
                restored_frames.clone(),
                plan,
                req.perf_hourly_recycle.unwrap_or(true),
                emit_cb,
                fail_cb,
            );
            input_dir = rolling_dir.clone();
            self.job.lock().await.rolling = Some(Arc::clone(&rr));
            rolling_opt = Some((rr, rolling_dir, free_floor));
        }

        // Choose CLI output target: when resuming a video export, write the next part
        // inside `<pause_dir>/parts/part_00N.mov` so we can losslessly concat on completion.
        let video_fmt = is_video_format(&req.output_format);
        let mut cli_output_dir = export_dir.clone();
        let mut cli_output_template = output_template.clone();
        let mut cli_nr_buffer_dir = nr_buffer_dir.clone();
        let mut current_part_rel: Option<String> = None;
        let mut current_nr_part_rel: Option<String> = None;
        let pause_id_opt = resuming.as_ref().map(|p| p.id.clone());
        let pause_dir_opt = resuming.as_ref().map(|p| PathBuf::from(&p.pause_dir));
        let video_parts = resuming.as_ref().map(|p| p.parts.clone()).unwrap_or_default();
        let nr_buffer_parts = resuming
            .as_ref()
            .map(|p| p.nr_buffer_parts.clone())
            .unwrap_or_default();

        if let Some(ref pdir) = pause_dir_opt {
            if video_fmt {
                let parts_dir = pdir.join("parts");
                let _ = fs::create_dir_all(&parts_dir);
                let next_idx = video_parts.len() + 1;
                let part_name = format!("part_{next_idx:03}{}", video_ext(&req.output_format));
                cli_output_dir = parts_dir;
                cli_output_template = part_name.clone();
                current_part_rel = Some(format!("parts/{part_name}"));
            }
            if req.nr_buffer.unwrap_or(false) {
                let next_nr_idx = nr_buffer_parts.len() + 1;
                let nr_part_dir = pdir.join("parts").join(format!("nr_{next_nr_idx:03}"));
                let _ = fs::create_dir_all(&nr_part_dir);
                cli_nr_buffer_dir = Some(nr_part_dir);
                current_nr_part_rel = Some(format!("parts/nr_{next_nr_idx:03}/dlssnrbuffer.mkv"));
            }
        }

        {
            let mut g = self.job.lock().await;
            g.meta = Some(ActiveJobMeta {
                request: req.clone(),
                output_template: output_template.clone(),
                output_version: req.output_version.unwrap_or(1),
                export_dir: export_dir.clone(),
                orig_frame_start,
                orig_frame_end,
                warmup_count,
                prior_completed_inputs: prior_inputs,
                prior_completed_outputs: prior_outputs,
                total_input_frames,
                total_output_frames,
                last_dlss_consumed: 0,
                last_output_written: prior_outputs,
                last_preview_b64: resuming.as_ref().and_then(|p| p.preview_jpeg_b64.clone()),
                pause_id: pause_id_opt,
                pause_dir: pause_dir_opt,
                video_parts,
                nr_buffer_parts,
                current_part_rel,
                current_nr_part_rel,
            });
        }

        // Start CLI job via JSON-RPC
        let mut job_params = Map::new();
        job_params.insert("mode".into(), json!(req.mode));
        job_params.insert("input_dir".into(), json!(input_dir.to_string_lossy()));
        job_params.insert("output_dir".into(), json!(cli_output_dir.to_string_lossy()));
        job_params.insert("output_format".into(), json!(req.output_format));
        job_params.insert("output_template".into(), json!(cli_output_template));
        job_params.insert("frame_start".into(), json!(orig_frame_start));
        job_params.insert("frame_end".into(), json!(orig_frame_end));
        if resuming.is_some() {
            job_params.insert("input_frame_begin".into(), json!(run_input_begin));
            job_params.insert("input_frame_end".into(), json!(orig_frame_end));
            job_params.insert("output_frame_begin".into(), json!(run_output_begin));
            job_params.insert("output_frame_start_index".into(), json!(output_frame_start_index));
        }
        job_params.insert("window".into(), json!(req.window.unwrap_or(6)));
        job_params.insert("watch".into(), json!(true));
        job_params.insert("wait_for_appearance".into(), json!(true));
        job_params.insert("delete_consumed".into(), json!(true));
        job_params.insert("atomic_input_files".into(), json!(rolling_opt.is_some()));
        job_params.insert("native_res_buffers".into(), json!(native));
        job_params.insert("nr_buffer".into(), json!(req.nr_buffer.unwrap_or(false)));
        if let Some(ref d) = cli_nr_buffer_dir {
            job_params.insert("nr_buffer_dir".into(), json!(d.to_string_lossy()));
        }
        if dual {
            job_params.insert("color_dir".into(), json!(color_dir.to_string_lossy()));
            job_params.insert("guides_dir".into(), json!(guides_dir.to_string_lossy()));
        }
        job_params.insert("config".into(), json!(config_path.to_string_lossy()));
        job_params.insert("rr_preset".into(), json!("F"));
        job_params.insert("overwrite_mode".into(), json!("overwrite"));
        if fg >= 2 {
            job_params.insert("fg_multiplier".into(), json!(fg));
        }

        let job_res = match rpc.request("start_job", Value::Object(job_params.clone()), 180_000).await {
            Ok(v) => v,
            Err(e) if e.to_ascii_lowercase().contains("already running") && rpc.is_alive() => {
                let _ = rpc.request("stop", json!({}), 5000).await;
                match rpc.request("start_job", Value::Object(job_params), 180_000).await {
                    Ok(v) => v,
                    Err(e2) => {
                        self.abort_before_poll(session, &e2).await;
                        return json!({ "ok": false, "error": e2 });
                    }
                }
            }
            Err(e) => {
                self.abort_before_poll(session, &e).await;
                return json!({ "ok": false, "error": e });
            }
        };

        if !self.is_session_active(session).await {
            return json!({ "ok": false, "error": "导出已停止" });
        }

        let mut started_ev = job_res.clone();
        if let Some(map) = started_ev.as_object_mut() {
            map.insert("type".into(), json!("job_started"));
            map.insert("mode".into(), json!(req.mode));
            map.insert("native_res_buffers".into(), json!(native));
            map.insert("dual_pass".into(), json!(dual));
            map.insert("fg".into(), json!(fg));
            map.insert("resumed".into(), json!(resuming.is_some()));
            map.insert("warmupCount".into(), json!(warmup_count));
            map.insert("inputBegin".into(), json!(run_input_begin));
            map.insert("nextFrame".into(), json!(run_output_begin));
            map.insert("initialPercent".into(), json!(initial_percent));
        }
        self.emit_event(started_ev);

        // Start 400ms poll loop
        let this_poll = Arc::clone(self);
        let poll_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(400));
            loop {
                ticker.tick().await;
                if !this_poll.poll_once(session).await {
                    break;
                }
            }
        });
        self.job.lock().await.poll_task = Some(poll_handle);

        // Launch producer(s)
        let has_restored = !restored_frames.is_empty();
        if let Some((rr, rolling_dir, free_floor)) = rolling_opt {
            let this_args = Arc::clone(self);
            let req_c = req.clone();
            let ram_dir_c = ram_dir.clone();
            rr.start(move |staging| {
                let mut a = this_args.build_inject_args(
                    &req_c,
                    staging,
                    "combined",
                    Some(pct),
                    run_input_begin,
                    orig_frame_end,
                    true,
                    false,
                    Some(&ram_dir_c),
                );
                a.push("--worker-publish-dir".into());
                a.push(rolling_dir.to_string_lossy().to_string());
                a.push("--worker-free-floor".into());
                a.push(free_floor.to_string());
                a
            })
            .await;
        } else if native {
            let this_nat = Arc::clone(self);
            let total_bytes = self.job.lock().await.cache_budget_bytes;
            let mut nat_req = req.clone();
            nat_req.frame_start = run_input_begin;
            let handle = tokio::spawn(async move {
                this_nat
                    .run_native_blender_loop(
                        session,
                        blender,
                        nat_req,
                        ram_dir,
                        color_dir,
                        guides_dir,
                        dual,
                        pct,
                        total_bytes,
                    )
                    .await;
            });
            self.job.lock().await.native_task = Some(handle);
        } else {
            let mut render_args = self.build_inject_args(
                &req,
                &ram_dir,
                "combined",
                Some(pct),
                run_input_begin,
                orig_frame_end,
                true,
                false,
                Some(&ram_dir),
            );
            if has_restored {
                render_args.push("--skip-existing".into());
            }
            let this_b = Arc::clone(self);
            let handle = tokio::spawn(async move {
                if let Err(e) = this_b
                    .spawn_and_wait_blender(&blender, render_args, "render", None)
                    .await
                {
                    this_b.fail_producer(session, e).await;
                }
            });
            self.job.lock().await.native_task = Some(handle);
        }

        json!({ "ok": true })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_native_blender_loop(
        self: &Arc<Self>,
        session: u64,
        blender: String,
        req: ExportRequest,
        ram_dir: PathBuf,
        color_dir: PathBuf,
        guides_dir: PathBuf,
        dual: bool,
        pct: i64,
        total_bytes: u64,
    ) {
        let out_w = req.output_width.unwrap_or(1920);
        let out_h = req.output_height.unwrap_or(1080);
        let render_w = ((out_w * pct.max(1) as u64) / 100).max(1);
        let render_h = ((out_h * pct.max(1) as u64) / 100).max(1);
        let disk_bytes = if total_bytes > 0 {
            total_bytes
        } else {
            8 * 1024 * 1024 * 1024
        };
        let budget = ram_window_budget(disk_bytes);
        let per_frame = estimate_window_frame_bytes(render_w, render_h, out_w, out_h, dual);
        let windows = plan_ram_windows(
            req.frame_start,
            req.frame_end,
            per_frame,
            budget,
            req.ram_window_frames,
        );

        let segments: Vec<Value> = windows
            .iter()
            .enumerate()
            .map(|(i, &(s, e))| json!({ "index": i, "start": s, "end": e, "total": e - s + 1 }))
            .collect();
        self.emit_event(json!({
            "type": "ram_window_plan",
            "message": if dual {
                format!("原生缓冲：{} 个分段，每段 Beauty+Guides", windows.len())
            } else {
                format!("原生缓冲：一趟输出分辨率，{} 个分段", windows.len())
            },
            "windows": windows.len(),
            "segments": segments,
            "dual_pass": dual,
            "ram_total_bytes": disk_bytes,
            "ram_budget_bytes": budget,
            "estimated_exr_bytes": per_frame,
        }));

        for (win_index, (win_start, win_end)) in windows.into_iter().enumerate() {
            if !self.is_session_active(session).await {
                return;
            }
            if dual {
                self.emit_event(json!({
                    "type": "job_phase",
                    "window_index": win_index,
                    "message": phase_label("beauty", win_start, win_end),
                    "phase": "beauty",
                    "frame_start": win_start,
                    "frame_end": win_end,
                }));
                let b_args = self.build_inject_args(
                    &req,
                    &color_dir,
                    "beauty",
                    Some(pct),
                    win_start,
                    win_end,
                    true,
                    false,
                    Some(&ram_dir),
                );
                match self.spawn_and_wait_blender(&blender, b_args, "beauty", None).await {
                    Ok(0) => {}
                    Ok(code) => {
                        self.fail_producer(session, format!("Beauty 趟失败（{code}）")).await;
                        return;
                    }
                    Err(e) => {
                        self.fail_producer(session, e).await;
                        return;
                    }
                }
                if !self.is_session_active(session).await {
                    return;
                }
                self.emit_event(json!({
                    "type": "job_phase",
                    "message": phase_label("guides", win_start, win_end),
                    "phase": "guides",
                    "frame_start": win_start,
                    "frame_end": win_end,
                }));
                let g_args = self.build_inject_args(
                    &req,
                    &guides_dir,
                    "guides",
                    Some(100),
                    win_start,
                    win_end,
                    true,
                    false,
                    Some(&ram_dir),
                );
                match self.spawn_and_wait_blender(&blender, g_args, "guides", None).await {
                    Ok(0) => {}
                    Ok(code) => {
                        self.fail_producer(session, format!("Guides 趟失败（{code}）")).await;
                        return;
                    }
                    Err(e) => {
                        self.fail_producer(session, e).await;
                        return;
                    }
                }
            } else {
                self.emit_event(json!({
                    "type": "job_phase",
                    "message": phase_label("combined", win_start, win_end),
                    "phase": "combined",
                    "frame_start": win_start,
                    "frame_end": win_end,
                }));
                let c_args = self.build_inject_args(
                    &req,
                    &ram_dir,
                    "combined",
                    Some(pct),
                    win_start,
                    win_end,
                    true,
                    false,
                    Some(&ram_dir),
                );
                match self.spawn_and_wait_blender(&blender, c_args, "render", None).await {
                    Ok(0) => {}
                    Ok(code) => {
                        self.fail_producer(session, format!("Blender 失败（{code}）")).await;
                        return;
                    }
                    Err(e) => {
                        self.fail_producer(session, e).await;
                        return;
                    }
                }
            }
            self.emit_event(json!({
                "type": "window_done",
                "window_index": win_index,
                "start": win_start,
                "end": win_end,
            }));
            self.emit_event(json!({
                "type": "job_phase",
                "window_index": win_index,
                "message": phase_label("rebuild", win_start, win_end),
                "phase": "rebuild",
                "frame_start": win_start,
                "frame_end": win_end,
            }));
        }
    }

    async fn unmount_memfs(&self) {
        let mount = self.job.lock().await.memfs.take();
        if let Some(m) = mount {
            m.unmount().await;
        }
    }

    async fn is_session_active(&self, session: u64) -> bool {
        let g = self.job.lock().await;
        g.session == session && g.running && !g.stopping && !g.settled
    }

    async fn abort_before_poll(&self, session: u64, message: &str) {
        self.abandon_blender().await;
        self.close_rolling(true).await;
        self.unmount_memfs().await;
        let should_emit = {
            let mut g = self.job.lock().await;
            if g.session != session || g.stopping {
                false
            } else {
                g.running = false;
                true
            }
        };
        if should_emit {
            self.emit_event(json!({ "type": "error", "message": message }));
        }
        self.settle_notify.notify_waiters();
    }

    async fn fail_producer(&self, session: u64, message: String) {
        let should_stop = {
            let mut g = self.job.lock().await;
            if g.session != session || g.stopping || g.settled {
                false
            } else {
                g.producer_error = Some(message);
                true
            }
        };
        if should_stop {
            let _ = self.stop().await;
        }
    }

    async fn close_rolling(&self, abort: bool) {
        let rr = self.job.lock().await.rolling.take();
        if let Some(r) = rr {
            r.close(abort).await;
        }
    }

    async fn wait_until_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.settle_notify.notified();
            if !self.job.lock().await.running {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return !self.job.lock().await.running;
            }
            let _ = tokio::time::timeout(remaining.min(Duration::from_millis(500)), notified).await;
        }
    }

    pub async fn pause(&self) -> Value {
        let (had_work, already_stopping, polling, session, rpc, rr) = {
            let mut g = self.job.lock().await;
            let had = g.running || g.poll_task.is_some();
            if !had {
                return json!({ "ok": false, "error": "当前没有正在运行的导出任务" });
            }
            if g.poll_task.is_none() {
                return json!({ "ok": false, "error": "正在准备场景数据，开始渲染后即可暂停" });
            }
            if g.stopping || (g.settled && had) {
                (had, true, true, g.session, None, None)
            } else {
                g.pausing = true;
                g.stopping = true;
                g.stop_deadline = Some(Instant::now() + Duration::from_secs(60));
                (had, false, true, g.session, g.cli.clone(), g.rolling.clone())
            }
        };

        if already_stopping {
            let _ = self.wait_until_idle(Duration::from_secs(65)).await;
            return json!({ "ok": true });
        }

        // Stop Blender producers first (without deleting unconsumed EXRs yet) and
        // request CLI to finish flushing the current frame & close the video trailer.
        self.abandon_blender().await;
        let stop_producers_fut = async {
            if let Some(r) = rr {
                r.stop_producers(true).await;
            }
        };
        let stop_rpc_fut = async {
            if let Some(r) = rpc {
                if r.is_alive() {
                    let _ = r.request("stop", json!({}), 5000).await;
                }
            }
        };
        tokio::join!(stop_producers_fut, stop_rpc_fut);

        if had_work && polling && !self.wait_until_idle(Duration::from_secs(65)).await {
            self.discard_cli().await;
            self.settle_export(
                session,
                "paused",
                json!({}),
                Some("暂停收尾超时，已保存当前缓存".into()),
                false,
            )
            .await;
        }
        json!({ "ok": true })
    }

    pub async fn stop(&self) -> Value {
        let (had_work, already_stopping, polling, session, rpc, rr) = {
            let mut g = self.job.lock().await;
            let had = g.running || g.poll_task.is_some();
            if g.stopping || (g.settled && had) {
                (had, true, g.poll_task.is_some(), g.session, None, None)
            } else {
                let has_poll = g.poll_task.is_some();
                if had {
                    g.stopping = true;
                    g.stop_deadline = Some(Instant::now() + Duration::from_secs(60));
                    if !has_poll {
                        g.session += 1;
                    }
                }
                (had, false, has_poll, g.session, g.cli.clone(), g.rolling.clone())
            }
        };

        if already_stopping {
            let _ = self.wait_until_idle(Duration::from_secs(65)).await;
            let g = self.job.lock().await;
            return json!({
                "ok": true,
                "unmounted": !g.running,
                "finalized": g.last_stop_finalized,
            });
        }

        self.abandon_blender().await;

        let stop_producers_fut = async {
            if let Some(r) = rr {
                r.stop_producers(true).await;
            }
        };
        let stop_rpc_fut = async {
            let mut warning: Option<String> = None;
            if had_work {
                if let Some(r) = rpc {
                    if r.is_alive() {
                        if let Err(e) = r.request("stop", json!({}), 5000).await {
                            warning = Some(e);
                        }
                    } else {
                        warning = Some("RPC 连接已关闭".to_string());
                    }
                }
            }
            warning
        };
        let (_, warning) = tokio::join!(stop_producers_fut, stop_rpc_fut);

        if had_work {
            if !polling {
                self.settle_export(session, "stopped", json!({}), warning, false)
                    .await;
            } else if !self.wait_until_idle(Duration::from_secs(65)).await {
                self.discard_cli().await;
                self.settle_export(
                    session,
                    "stopped",
                    json!({}),
                    Some("CLI 收尾超时，已强制清理".into()),
                    false,
                )
                .await;
            }
        }
        let g = self.job.lock().await;
        json!({
            "ok": true,
            "unmounted": !g.running,
            "finalized": g.last_stop_finalized,
        })
    }

    /// Returns true to keep polling, false when done.
    async fn poll_once(&self, session: u64) -> bool {
        let (rpc, stopping, pausing, deadline, rolling) = {
            let g = self.job.lock().await;
            if g.session != session || g.settled {
                return false;
            }
            (
                g.cli.clone(),
                g.stopping,
                g.pausing,
                g.stop_deadline,
                g.rolling.clone(),
            )
        };
        let stop_outcome = if pausing { "paused" } else { "stopped" };

        let Some(rpc) = rpc else {
            self.settle_export(
                session,
                if stopping { stop_outcome } else { "error" },
                json!({ "error": "CLI 已退出" }),
                None,
                true,
            )
            .await;
            return false;
        };

        if !rpc.is_alive() {
            self.settle_export(
                session,
                if stopping { stop_outcome } else { "error" },
                json!({ "error": "CLI 已退出" }),
                None,
                true,
            )
            .await;
            return false;
        }

        if stopping {
            if let Some(dl) = deadline {
                if Instant::now() > dl {
                    self.discard_cli().await;
                    self.settle_export(
                        session,
                        stop_outcome,
                        json!({}),
                        Some("CLI 收尾超时".into()),
                        true,
                    )
                    .await;
                    return false;
                }
            }
        }

        let progress = match rpc.request("progress", json!({}), 5000).await {
            Ok(v) => v,
            Err(e) => {
                if stopping {
                    if !rpc.is_alive() {
                        self.settle_export(session, stop_outcome, json!({}), None, true)
                            .await;
                        return false;
                    }
                    return true;
                }
                self.emit_event(json!({ "type": "rpc_warn", "message": e }));
                return true;
            }
        };

        let (dlss_consumed_now, out_written_now, overall_pct) = {
            let mut g = self.job.lock().await;
            if g.session != session {
                return false;
            }
            let dlss_now = progress
                .get("dlss_current_frame")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let out_now = progress
                .get("current_frame")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let raw_pct = progress.get("percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let mut pct = (raw_pct / 100.0).clamp(0.0, 1.0);
            if let Some(ref mut meta) = g.meta {
                meta.last_dlss_consumed = meta.last_dlss_consumed.max(dlss_now);
                if dlss_now > meta.warmup_count {
                    meta.last_output_written = meta.last_output_written.max(out_now);
                }
                if meta.prior_completed_outputs > 0 && meta.total_output_frames > 0 {
                    let effective_out = meta.last_output_written.max(meta.prior_completed_outputs);
                    pct = (effective_out as f64 / meta.total_output_frames as f64).clamp(0.0, 1.0);
                }
            }
            (dlss_now, out_now, pct)
        };
        let _ = out_written_now;

        let finalize = progress.get("phase").and_then(|v| v.as_i64()) == Some(1)
            || progress.get("phase").and_then(|v| v.as_str()) == Some("finalize");

        self.emit_event(json!({
            "type": "engine_progress",
            "percent": overall_pct,
            "phase": if finalize { "finalize" } else { "render" },
        }));

        let state_num = progress.get("state").and_then(|v| v.as_i64());
        let state_str = progress.get("state").and_then(|v| v.as_str());
        let failed = state_num == Some(3) || state_str == Some("error");
        let finished = state_num == Some(2) || state_str == Some("done");
        let job_running = progress
            .get("job_running")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let cancelled = stopping && !job_running;

        if failed || finished || cancelled {
            let outcome = if stopping || cancelled {
                stop_outcome
            } else if failed {
                "error"
            } else {
                "done"
            };
            self.settle_export(session, outcome, progress, None, true)
                .await;
            return false;
        }

        if !stopping {
            if let Some(rr) = rolling {
                rr.on_consumed(dlss_consumed_now).await;
            }
            match rpc.request("preview_frame", json!({}), 5000).await {
                Ok(preview) => {
                    if self.job.lock().await.session != session {
                        return false;
                    }
                    if preview.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                        if let Some(b64) = preview
                            .get("jpeg_b64")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                        {
                            {
                                let mut g = self.job.lock().await;
                                if let Some(ref mut meta) = g.meta {
                                    // Keep last preview frame for paused job thumbnail (cap ~180KB).
                                    if b64.len() <= 240_000 {
                                        meta.last_preview_b64 = Some(b64.to_string());
                                    }
                                }
                            }
                            self.emit_event(json!({
                                "type": "preview_frame",
                                "jpeg_b64": b64,
                                "width": preview.get("width"),
                                "height": preview.get("height"),
                            }));
                        }
                    }
                }
                Err(e) => {
                    self.emit_event(json!({ "type": "rpc_warn", "message": e }));
                }
            }
        }

        true
    }

    async fn settle_export(
        &self,
        session: u64,
        outcome: &str,
        progress: Value,
        warning: Option<String>,
        from_poll: bool,
    ) {
        let (ram_dir, nr_buf_dir, prod_err, meta_opt) = {
            let mut g = self.job.lock().await;
            if g.session != session || g.settled {
                return;
            }
            g.settled = true;
            // Never abort poll_task from inside itself, otherwise Tokio cancels
            // settle_export at its very next .await and leaves g.running stuck true.
            if let Some(h) = g.poll_task.take() {
                if !from_poll {
                    h.abort();
                }
            }
            if outcome != "done" {
                if let Some(h) = g.native_task.take() {
                    h.abort();
                }
            } else {
                g.native_task.take();
            }
            (
                g.cache_dir.clone(),
                g.nr_buffer_dir.clone(),
                g.producer_error.take(),
                g.meta.take(),
            )
        };

        if outcome != "done" {
            self.abandon_blender().await;
        }

        // For pause: stop Blender workers FIRST while keeping unconsumed EXRs in MemFS,
        // copy all buffers + current video part into `<exportDir>/.dlss-pause/<id>/`,
        // and only THEN close rolling dirs & unmount MemFS.
        let mut paused_result: Result<Option<PausedJob>, String> = Ok(None);
        if outcome == "paused" {
            if let Some(rr) = self.job.lock().await.rolling.clone() {
                rr.stop_producers(true).await;
            }
            if let (Some(rd), Some(meta)) = (&ram_dir, meta_opt.as_ref()) {
                paused_result = self.save_pause_snapshot(rd, nr_buf_dir.as_deref(), meta, &progress);
            }
        }

        // Check whether any real output frames (or prior paused parts) exist so stopping
        // mid-render finalizes directly as a completed export rather than staying resumable.
        let run_real_inputs = meta_opt
            .as_ref()
            .map(|meta| {
                let dlss_now = progress
                    .get("dlss_current_frame")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
                    .max(meta.last_dlss_consumed);
                (dlss_now - meta.warmup_count).max(0)
            })
            .unwrap_or(0);
        let has_real_output = outcome == "done"
            || run_real_inputs > 0
            || meta_opt
                .as_ref()
                .map(|meta| !meta.video_parts.is_empty() || !meta.nr_buffer_parts.is_empty())
                .unwrap_or(false);
        let include_current_part = outcome == "done" || run_real_inputs > 0;

        // For resumed completion OR early stop: archive all completed parts directly into
        // exportDir (`{stem}_001.mov`, `{stem}_002.mov`, ... and matching `_dlssbuffer`
        // folders) and remove `.dlss-pause/<id>/` so the job leaves the paused queue.
        let mut finalize_error: Option<String> = None;
        if outcome == "done" || outcome == "stopped" {
            if let Some(ref meta) = meta_opt {
                if let Some(ref pdir) = meta.pause_dir {
                    self.emit_event(json!({
                        "type": "engine_progress",
                        "percent": 0.99,
                        "phase": "finalize",
                    }));
                    if let Err(e) = self.finalize_resumed_outputs(
                        pdir,
                        ram_dir.as_deref(),
                        nr_buf_dir.as_deref(),
                        meta,
                        include_current_part,
                    ) {
                        finalize_error = Some(e);
                    } else if let Some(ref pid) = meta.pause_id {
                        let _ = pause_store::remove_paused(&self.data_dir, pid, true);
                    }
                }
            }
        }

        self.close_rolling(outcome != "done").await;

        // Copy dlssconfig.json next to NR guide buffer (for non-resumed jobs) before unmounting MemFS.
        // If stopped before producing any NR guide video, remove the empty _dlssbuffer folder.
        if outcome != "paused" {
            if let Some(ref nd) = nr_buf_dir {
                let has_mkv = nd.join("dlssnrbuffer.mkv").is_file();
                if has_mkv {
                    if let Some(ref rd) = ram_dir {
                        let src = rd.join("dlssconfig.json");
                        if src.is_file() {
                            let _ = fs::copy(&src, nd.join("dlssconfig.json"));
                        }
                    }
                } else if outcome == "stopped" && !has_real_output {
                    let _ = fs::remove_dir(nd);
                }
            }
        }

        // Unmount WinFsp MemFS so 100% of cache RAM returns to the OS immediately.
        self.unmount_memfs().await;

        let stop_finalized = outcome == "stopped" && has_real_output && finalize_error.is_none();
        {
            let mut g = self.job.lock().await;
            g.running = false;
            g.stopping = false;
            g.pausing = false;
            g.last_stop_finalized = stop_finalized;
        }

        if let Some(err_msg) = finalize_error {
            self.emit_event(json!({
                "type": "export_error",
                "message": err_msg,
            }));
        } else if outcome == "paused" {
            match paused_result {
                Ok(Some(job)) => {
                    self.emit_event(json!({
                        "type": "export_paused",
                        "job": job,
                        "warning": warning,
                    }));
                }
                Ok(None) => {
                    self.emit_event(json!({
                        "type": "stopped",
                        "warning": warning,
                    }));
                }
                Err(e) => {
                    self.emit_event(json!({
                        "type": "export_error",
                        "message": format!("暂停缓存保存失败：{e}"),
                    }));
                }
            }
        } else if prod_err.is_some() || outcome == "error" {
            let detail = prod_err.unwrap_or_else(|| {
                progress
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("DLSS 引擎失败")
                    .to_string()
            });
            let suffix = if self.cli_log_enabled() {
                "（详见导出目录 cli.stderr.log）"
            } else {
                ""
            };
            let mut ev = progress;
            if let Some(map) = ev.as_object_mut() {
                map.insert("type".into(), json!("export_error"));
                map.insert("message".into(), json!(format!("{detail}{suffix}")));
            }
            self.emit_event(ev);
        } else if outcome == "stopped" && !has_real_output {
            self.emit_event(json!({
                "type": "stopped",
                "warning": warning,
            }));
        } else {
            let mut ev = progress;
            if let Some(map) = ev.as_object_mut() {
                map.insert("type".into(), json!("export_done"));
                if outcome == "stopped" {
                    map.insert("stoppedEarly".into(), json!(true));
                    if let Some(w) = warning {
                        map.insert("warning".into(), json!(w));
                    }
                }
            }
            self.emit_event(ev);
        }

        self.settle_notify.notify_waiters();
    }

    fn save_pause_snapshot(
        &self,
        ram_dir: &Path,
        nr_buf_dir: Option<&Path>,
        meta: &ActiveJobMeta,
        progress: &Value,
    ) -> Result<Option<PausedJob>, String> {
        let dlss_now = progress
            .get("dlss_current_frame")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .max(meta.last_dlss_consumed);
        let run_real_inputs = (dlss_now - meta.warmup_count).max(0);
        let completed_inputs =
            (meta.prior_completed_inputs + run_real_inputs).min(meta.total_input_frames);
        let next_frame = (meta.orig_frame_start + completed_inputs).min(meta.orig_frame_end + 1);
        let out_now = progress
            .get("current_frame")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .max(meta.last_output_written);
        let completed_outputs = if run_real_inputs > 0 {
            out_now.max(meta.prior_completed_outputs)
        } else {
            meta.prior_completed_outputs
        };

        let now_ms = chrono::Utc::now().timestamp_millis();
        let (pause_id, pause_dir) = match (&meta.pause_id, &meta.pause_dir) {
            (Some(id), Some(dir)) => (id.clone(), dir.clone()),
            _ => {
                let stem = strip_template_base(&meta.output_template);
                pause_store::make_pause_dir(&meta.export_dir, &stem, now_ms)
            }
        };
        fs::create_dir_all(&pause_dir).map_err(|e| format!("无法创建暂停目录：{e}"))?;

        // 1. Copy tiny config/LUT metadata only; drop in-flight EXR buffers in MemFS.
        let cached_exr_count =
            pause_store::backup_ram_buffers(ram_dir, &pause_dir.join("cache"))?;

        // 2. Preserve finalized video part (if video format)
        let mut parts = meta.video_parts.clone();
        if is_video_format(&meta.request.output_format) {
            let parts_dir = pause_dir.join("parts");
            fs::create_dir_all(&parts_dir).map_err(|e| format!("无法创建分段目录：{e}"))?;
            if let Some(ref rel) = meta.current_part_rel {
                let part_path = pause_dir.join(rel);
                if run_real_inputs > 0 && part_path.is_file() && fs::metadata(&part_path).map(|m| m.len() > 0).unwrap_or(false) {
                    parts.push(rel.clone());
                } else if part_path.is_file() {
                    let _ = fs::remove_file(&part_path);
                }
            } else {
                // First pause of a fresh export: move partial video from export_dir into parts/part_001.mov
                let src = meta.export_dir.join(&meta.output_template);
                if run_real_inputs > 0 && src.is_file() && fs::metadata(&src).map(|m| m.len() > 0).unwrap_or(false) {
                    let part_name = format!("part_{:03}{}", parts.len() + 1, video_ext(&meta.request.output_format));
                    let dst = parts_dir.join(&part_name);
                    move_or_copy_file(&src, &dst)?;
                    parts.push(format!("parts/{part_name}"));
                } else if src.is_file() {
                    let _ = fs::remove_file(&src);
                }
            }
        }

        // 3. Preserve optional NR guide video part
        let mut nr_parts = meta.nr_buffer_parts.clone();
        if meta.request.nr_buffer.unwrap_or(false) {
            let parts_dir = pause_dir.join("parts");
            fs::create_dir_all(&parts_dir).map_err(|e| format!("无法创建引导分段目录：{e}"))?;
            if let Some(ref rel) = meta.current_nr_part_rel {
                let nr_path = pause_dir.join(rel);
                if run_real_inputs > 0 && nr_path.is_file() && fs::metadata(&nr_path).map(|m| m.len() > 0).unwrap_or(false) {
                    nr_parts.push(rel.clone());
                } else if nr_path.is_file() {
                    let _ = fs::remove_file(&nr_path);
                }
            } else if let Some(nd) = nr_buf_dir {
                let src = nd.join("dlssnrbuffer.mkv");
                if run_real_inputs > 0 && src.is_file() && fs::metadata(&src).map(|m| m.len() > 0).unwrap_or(false) {
                    let nr_dir = parts_dir.join(format!("nr_{:03}", nr_parts.len() + 1));
                    let _ = fs::create_dir_all(&nr_dir);
                    let dst = nr_dir.join("dlssnrbuffer.mkv");
                    move_or_copy_file(&src, &dst)?;
                    nr_parts.push(format!("parts/nr_{:03}/dlssnrbuffer.mkv", nr_parts.len() + 1));
                } else if src.is_file() {
                    let _ = fs::remove_file(&src);
                }
            }
        }

        let name = Path::new(&meta.request.blend)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("job")
            .to_string();

        let mut job = PausedJob {
            id: pause_id,
            name,
            pause_dir: pause_dir.to_string_lossy().to_string(),
            dcp_path: meta.request.dcp_path.clone(),
            paused_at: now_ms,
            request: meta.request.clone(),
            output_template: meta.output_template.clone(),
            output_version: meta.output_version,
            frame_start: meta.orig_frame_start,
            frame_end: meta.orig_frame_end,
            next_frame,
            completed_input_frames: completed_inputs,
            completed_output_frames: completed_outputs,
            total_input_frames: meta.total_input_frames,
            total_output_frames: meta.total_output_frames,
            parts,
            nr_buffer_parts: nr_parts,
            cached_exr_count,
            cache_bytes: 0,
            preview_jpeg_b64: meta.last_preview_b64.clone(),
        };
        pause_store::save_manifest(&self.data_dir, &mut job)?;
        Ok(Some(job))
    }

    fn finalize_resumed_outputs(
        &self,
        pause_dir: &Path,
        ram_dir: Option<&Path>,
        nr_buf_dir: Option<&Path>,
        meta: &ActiveJobMeta,
        include_current_part: bool,
    ) -> Result<(), String> {
        let mut video_part_count = 0usize;
        if is_video_format(&meta.request.output_format) {
            let mut all_parts: Vec<PathBuf> = meta
                .video_parts
                .iter()
                .map(|rel| pause_dir.join(rel))
                .filter(|p| p.is_file() && fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
                .collect();
            if let Some(ref rel) = meta.current_part_rel {
                let p = pause_dir.join(rel);
                if include_current_part
                    && p.is_file()
                    && fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false)
                {
                    all_parts.push(p);
                } else if p.is_file() {
                    let _ = fs::remove_file(&p);
                }
            }
            video_part_count = all_parts.len();
            if all_parts.len() == 1 {
                let final_out = meta.export_dir.join(&meta.output_template);
                move_or_copy_file(&all_parts[0], &final_out)?;
            } else if all_parts.len() >= 2 {
                let (stem, ext) = split_file_stem_ext(&meta.output_template);
                for (i, part) in all_parts.iter().enumerate() {
                    let dst_name = format!("{stem}_{:03}{ext}", i + 1);
                    let dst = meta.export_dir.join(&dst_name);
                    move_or_copy_file(part, &dst)?;
                }
            }
        }

        if meta.request.nr_buffer.unwrap_or(false) {
            let mut all_nr: Vec<PathBuf> = meta
                .nr_buffer_parts
                .iter()
                .map(|rel| pause_dir.join(rel))
                .filter(|p| p.is_file() && fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
                .collect();
            if let Some(ref rel) = meta.current_nr_part_rel {
                let p = pause_dir.join(rel);
                if include_current_part
                    && p.is_file()
                    && fs::metadata(&p).map(|m| m.len() > 0).unwrap_or(false)
                {
                    all_nr.push(p);
                } else if p.is_file() {
                    let _ = fs::remove_file(&p);
                }
            }
            let cfg_src = ram_dir
                .map(|rd| rd.join("dlssconfig.json"))
                .filter(|p| p.is_file())
                .or_else(|| {
                    let cached = pause_dir.join("cache").join("dlssconfig.json");
                    cached.is_file().then_some(cached)
                });
            let multipart_nr = if is_video_format(&meta.request.output_format) {
                video_part_count >= 2
            } else {
                all_nr.len() >= 2
            };
            if !multipart_nr && all_nr.len() == 1 {
                if let Some(nd) = nr_buf_dir {
                    let _ = fs::create_dir_all(nd);
                    move_or_copy_file(&all_nr[0], &nd.join("dlssnrbuffer.mkv"))?;
                    if let Some(ref cfg) = cfg_src {
                        let _ = fs::copy(cfg, nd.join("dlssconfig.json"));
                    }
                }
            } else if !all_nr.is_empty() {
                let (stem, _) = split_file_stem_ext(&meta.output_template);
                let base = if stem.is_empty() { "dlssnrbuffer" } else { stem };
                for (i, part) in all_nr.iter().enumerate() {
                    let part_dir = meta.export_dir.join(format!("{base}_{:03}_dlssbuffer", i + 1));
                    fs::create_dir_all(&part_dir)
                        .map_err(|e| format!("创建 NR 引导目录失败：{e}"))?;
                    move_or_copy_file(part, &part_dir.join("dlssnrbuffer.mkv"))?;
                    if let Some(ref cfg) = cfg_src {
                        let _ = fs::copy(cfg, part_dir.join("dlssconfig.json"));
                    }
                }
                // Remove unused top-level `<base>_dlssbuffer` if empty.
                if let Some(nd) = nr_buf_dir {
                    let _ = fs::remove_dir(nd);
                }
            }
        }

        Ok(())
    }

    // ── NR / FG tool (dedicated CLI process) ────────────────────────────────

    async fn ensure_nr_cli(&self, cli_path: &str) -> Result<StdioRpcClient, String> {
        let log_enabled = self.cli_log_enabled();
        {
            let g = self.nr.lock().await;
            if let (Some(rpc), Some(prev)) = (&g.cli, &g.cli_path) {
                if rpc.is_alive() && prev == cli_path && g.cli_log_active == log_enabled {
                    return Ok(rpc.clone());
                }
            }
        }
        self.discard_nr_cli().await;

        let cwd = Path::new(cli_path)
            .parent()
            .unwrap_or(&self.backend_dir)
            .to_path_buf();

        let _ = fs::create_dir_all(&self.log_dir);
        let mut cmd = Command::new(cli_path);
        cmd.arg("--rpc-stdio")
            .current_dir(&cwd)
            .env("DLSS_COMPOSITOR_LOG_DIR", &self.log_dir)
            .no_window()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());

        let stderr_path = self.log_dir.join("cli.stderr.log");
        if log_enabled {
            let file = File::create(&stderr_path).map_err(|e| e.to_string())?;
            cmd.stderr(std::process::Stdio::from(file));
            if std::env::var("DLSS_COMPOSITOR_LOG").is_err() {
                cmd.env("DLSS_COMPOSITOR_LOG", "info");
            }
        } else {
            cmd.stderr(std::process::Stdio::null());
        }

        let child = cmd.spawn().map_err(|e| format!("启动 NR CLI 失败: {e}"))?;
        let pid = child.id();
        let rpc = StdioRpcClient::new(child)?;

        if log_enabled {
            self.emit_event(json!({
                "type": "nr_cli_pid",
                "pid": pid,
                "stderr": stderr_path.to_string_lossy(),
            }));
        } else {
            self.emit_event(json!({ "type": "nr_cli_pid", "pid": pid }));
        }

        let mut g = self.nr.lock().await;
        g.cli = Some(rpc.clone());
        g.cli_path = Some(cli_path.to_string());
        g.cli_log_active = log_enabled;
        Ok(rpc)
    }

    async fn discard_nr_cli(&self) {
        let old = {
            let mut g = self.nr.lock().await;
            g.cli_path = None;
            if let Some(h) = g.poll_task.take() {
                h.abort();
            }
            g.cli.take()
        };
        if let Some(rpc) = old {
            rpc.close_and_kill().await;
        }
    }

    pub async fn nr_open(&self, params: Value) -> Value {
        if self.nr.lock().await.export_active {
            return json!({ "ok": false, "error": "NR / FG 正在导出" });
        }
        let Some(cli) = self.find_cli(None) else {
            return json!({ "ok": false, "error": "找不到 dlss-compositor-cli.exe" });
        };
        let rpc = match self.ensure_nr_cli(&cli).await {
            Ok(r) => r,
            Err(e) => return json!({ "ok": false, "error": e }),
        };
        match rpc.request("nrtool_open", params, 120_000).await {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e }),
        }
    }

    pub async fn nr_preview(&self, frame: i64, mut settings: Value) -> Value {
        let rpc = {
            let g = self.nr.lock().await;
            if g.export_active {
                return json!({ "ok": false, "error": "NR / FG 正在导出" });
            }
            g.cli.clone()
        };
        let Some(rpc) = rpc.filter(|r| r.is_alive()) else {
            return json!({ "ok": false, "error": "请先打开色彩源" });
        };
        if let Some(map) = settings.as_object_mut() {
            map.insert("frame".into(), json!(frame));
        } else {
            settings = json!({ "frame": frame });
        }
        match rpc.request("nrtool_preview", settings, 120_000).await {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e }),
        }
    }

    pub async fn nr_export(self: &Arc<Self>, params: Value) -> Value {
        let rpc = {
            let mut g = self.nr.lock().await;
            if g.export_active {
                return json!({ "ok": false, "error": "NR / FG 正在导出" });
            }
            let Some(r) = g.cli.clone().filter(|r| r.is_alive()) else {
                return json!({ "ok": false, "error": "请先打开色彩源" });
            };
            g.export_active = true;
            g.stop_requested = false;
            r
        };

        match rpc.request("nrtool_export", params, 30_000).await {
            Ok(res) => {
                let this = Arc::clone(self);
                let handle = tokio::spawn(async move {
                    let mut ticker = tokio::time::interval(Duration::from_millis(400));
                    let mut failures: u32 = 0;
                    loop {
                        ticker.tick().await;
                        let rpc_opt = {
                            let g = this.nr.lock().await;
                            if !g.export_active {
                                break;
                            }
                            g.cli.clone()
                        };
                        let Some(r) = rpc_opt.filter(|r| r.is_alive()) else {
                            this.fail_nr_connection().await;
                            break;
                        };
                        match r.request("progress", json!({}), 5000).await {
                            Ok(mut prog) => {
                                failures = 0;
                                let state_n = prog.get("state").and_then(|v| v.as_i64());
                                let state_s = prog
                                    .get("state")
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string());
                                if let Some(m) = prog.as_object_mut() {
                                    m.insert("type".into(), json!("nrtool_progress"));
                                }
                                this.emit_event(prog);
                                if state_n == Some(2) || state_s.as_deref() == Some("done") {
                                    this.finish_nr_export(json!({ "type": "nrtool_export_done" }))
                                        .await;
                                    break;
                                } else if state_n == Some(3) || state_s.as_deref() == Some("error") {
                                    let stopped = this.nr.lock().await.stop_requested;
                                    let ev = if stopped {
                                        json!({ "type": "nrtool_export_stopped" })
                                    } else if this.cli_log_enabled() {
                                        json!({ "type": "nrtool_export_error", "message": "NR 导出失败（详见 cli.stderr.log）" })
                                    } else {
                                        json!({ "type": "nrtool_export_error", "message": "NR 导出失败" })
                                    };
                                    this.finish_nr_export(ev).await;
                                    break;
                                }
                            }
                            Err(e) => {
                                this.emit_event(json!({ "type": "rpc_warn", "message": e }));
                                failures += 1;
                                if !r.is_alive() || failures >= 3 {
                                    this.fail_nr_connection().await;
                                    break;
                                }
                            }
                        }
                    }
                });
                self.nr.lock().await.poll_task = Some(handle);
                res
            }
            Err(e) => {
                if !rpc.is_alive() || e == "RPC timeout" {
                    self.discard_nr_cli().await;
                }
                self.nr.lock().await.export_active = false;
                json!({ "ok": false, "error": e })
            }
        }
    }

    async fn fail_nr_connection(&self) {
        self.discard_nr_cli().await;
        self.finish_nr_export(json!({
            "type": "nrtool_export_error",
            "message": "NR 引擎连接中断，请重新选择色彩源",
        }))
        .await;
    }

    async fn finish_nr_export(&self, event: Value) {
        {
            let mut g = self.nr.lock().await;
            g.export_active = false;
            g.stop_requested = false;
            g.poll_task.take();
        }
        self.emit_event(event);
    }

    pub async fn nr_close(&self) -> Value {
        let rpc = {
            let g = self.nr.lock().await;
            if g.export_active {
                return json!({ "ok": false, "error": "NR / FG 正在导出" });
            }
            g.cli.clone()
        };
        let Some(rpc) = rpc.filter(|r| r.is_alive()) else {
            return json!({ "ok": true });
        };
        match rpc.request("nrtool_close", json!({}), 30_000).await {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e }),
        }
    }

    pub async fn nr_stop(&self) -> Value {
        let rpc = {
            let mut g = self.nr.lock().await;
            if !g.export_active {
                return json!({ "ok": true });
            }
            g.stop_requested = true;
            g.cli.clone()
        };
        let Some(rpc) = rpc.filter(|r| r.is_alive()) else {
            return json!({ "ok": true });
        };
        match rpc.request("stop", json!({}), 5000).await {
            Ok(v) => v,
            Err(e) => json!({ "ok": false, "error": e }),
        }
    }

    pub async fn shutdown(&self) {
        if self.shutdown_done.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.stop().await;
        self.discard_nr_cli().await;
        self.discard_cli().await;
        self.close_rolling(true).await;
        self.unmount_memfs().await;
    }
}

fn split_file_stem_ext(filename: &str) -> (&str, &str) {
    match filename.rfind('.') {
        Some(idx) if idx > 0 => (&filename[..idx], &filename[idx..]),
        _ => (filename, ""),
    }
}

fn move_or_copy_file(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    if dst.is_file() {
        let _ = fs::remove_file(dst);
    }
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    fs::copy(src, dst).map_err(|e| format!("拷贝文件 {} 失败：{e}", src.display()))?;
    let _ = fs::remove_file(src);
    Ok(())
}

fn strip_template_base(template: &str) -> String {
    let mut s = template.to_string();
    // Remove {frame...} tokens
    while let Some(start) = s.to_ascii_lowercase().find("{frame") {
        if let Some(end_rel) = s[start..].find('}') {
            s.replace_range(start..=start + end_rel, "");
        } else {
            break;
        }
    }
    let lower = s.to_ascii_lowercase();
    for ext in [".mov", ".mp4", ".m4v", ".mkv", ".avi", ".png", ".exr"] {
        if lower.ends_with(ext) {
            s.truncate(s.len() - ext.len());
            break;
        }
    }
    s.trim_end_matches(|c: char| c == '.' || c == '_' || c.is_whitespace())
        .trim()
        .to_string()
}

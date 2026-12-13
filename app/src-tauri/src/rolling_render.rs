use std::collections::HashSet;
use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::Mutex;

use crate::blender_log::BlenderLog;
use crate::win_util::{
    dir_bytes, kill_process_tree, memory_status, process_private_bytes, CommandExtNoWindow,
};
use crate::winfsp::GIB;

pub const DEFAULT_RAM_FILL_PERCENT: u64 = 90;
pub const DEFAULT_RAM_RESERVE_BYTES: u64 = 256 * 1024 * 1024;
/// Delay between initial window dispatches for successive Blender workers so
/// their CPU (depsgraph/EXR) and GPU (OptiX) phases interleave instead of contending.
const INITIAL_WORKER_STAGGER: Duration = Duration::from_secs(5);
/// Periodic worker recycle interval (1 hour) to counteract Blender/Cycles
/// long-session frame-time creep even when RAM stays below the memory ceiling.
const HOURLY_RECYCLE_INTERVAL: Duration = Duration::from_secs(3600);
/// Cap default window size so worker memory checks & recycles happen frequently
/// even when the user configures a large MemFS budget.
const MAX_DEFAULT_WINDOW_FRAMES: i64 = 24;
/// Fallback window limit before recycling a worker if process memory cannot be queried.
const MAX_WINDOWS_BEFORE_RECYCLE: u32 = 12;
const RECYCLE_GROWTH_DELTA_BYTES: u64 = 2 * GIB;
const LOW_AVAIL_GROWTH_DELTA_BYTES: u64 = GIB;
const EST_ZIP_RATIO: f64 = 0.85;
const EXR_HALF_BYTES: u64 = 2;
const BEAUTY_CHANNELS: u64 = 4;
const GUIDES_CHANNELS: u64 = 5;
const SR_CHANNELS: u64 = 9;

#[derive(Debug, Clone)]
pub struct RollingPlan {
    pub workers: usize,
    pub frames_per_window: i64,
    pub slots: i64,
    pub budget_bytes: u64,
    pub headroom_bytes: u64,
    pub os_reserve_bytes: u64,
    pub bytes_per_frame: u64,
    pub recycle_limit_bytes: u64,
    pub low_avail_floor_bytes: u64,
}

/// Computes the per-Blender-worker private commit ceiling calibrated for 32 GB+ systems:
/// - 32 GB (3 GB cache): 1w=14 GB, 2w=9 GB, 3w=6 GB
/// - 64 GB (6 GB cache): 1w=14 GB, 2w=14 GB, 3w=13 GB
/// - 96 GB (10 GB cache): 1w=14 GB, 2w=14 GB, 3w=14 GB
pub fn worker_recycle_limit_bytes(total_phys: u64, cache_budget: u64, workers: usize) -> u64 {
    let total = if total_phys == 0 { 32 * GIB } else { total_phys };
    let w = workers.max(1) as u64;
    let os_reserve = (total / 4).max(8 * GIB);
    let cli_reserve = 3 * GIB;
    let pool = total
        .saturating_sub(os_reserve)
        .saturating_sub(cache_budget)
        .saturating_sub(cli_reserve);
    (pool / w).clamp(5 * GIB, 14 * GIB)
}

pub fn low_avail_recycle_floor_bytes(total_phys: u64) -> u64 {
    let total = if total_phys == 0 { 32 * GIB } else { total_phys };
    (total / 6).max(5 * GIB)
}

pub fn estimate_rolling_frame_bytes(width: u64, height: u64, mode: &str) -> u64 {
    let channels: u64 = if mode == "rr" { 27 } else { SR_CHANNELS };
    let parts: u64 = if mode == "rr" { 10 } else { 3 };
    let raw = width * height * channels * 4 + parts * (65536 + height * 16);
    raw.div_ceil(65536) * 65536
}

/// Plans rolling render windows strictly within `effective_budget_bytes` (already bounded
/// by both the user's RAM cache limit and live available physical memory).
pub fn plan_rolling_render(
    frame_count: i64,
    requested_workers: usize,
    bytes_per_frame: u64,
    effective_budget_bytes: u64,
    os_reserve_bytes: u64,
    total_phys_bytes: u64,
    max_window_frames: Option<i64>,
) -> Result<RollingPlan, String> {
    if frame_count < 1 {
        return Err("渲染帧范围无效".to_string());
    }
    let headroom_bytes = DEFAULT_RAM_RESERVE_BYTES.min(effective_budget_bytes / 4);
    let usable = effective_budget_bytes.saturating_sub(headroom_bytes);
    let slots = (usable / bytes_per_frame.max(1)) as i64;
    if slots < 1 {
        return Err(format!(
            "可用内存缓存不足（当前预算 {:.1} GB，单帧需 {:.0} MB），请在「高级」中调大内存缓存上限或关闭其他占用内存的程序",
            effective_budget_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            bytes_per_frame as f64 / (1024.0 * 1024.0)
        ));
    }
    let workers = requested_workers
        .min(frame_count as usize)
        .min(slots as usize)
        .max(1);
    let mut frames_per_window = (slots / workers as i64)
        .min(frame_count / workers as i64)
        .min(MAX_DEFAULT_WINDOW_FRAMES)
        .max(1);
    if let Some(cap) = max_window_frames {
        frames_per_window = frames_per_window.min(cap.max(1));
    }
    let recycle_limit_bytes =
        worker_recycle_limit_bytes(total_phys_bytes, effective_budget_bytes, workers);
    let low_avail_floor_bytes = low_avail_recycle_floor_bytes(total_phys_bytes);
    Ok(RollingPlan {
        workers,
        frames_per_window,
        slots,
        budget_bytes: effective_budget_bytes,
        headroom_bytes,
        os_reserve_bytes,
        bytes_per_frame,
        recycle_limit_bytes,
        low_avail_floor_bytes,
    })
}

pub fn ram_window_budget(total_bytes: u64) -> u64 {
    if total_bytes == 0 {
        return 0;
    }
    let by_fill = total_bytes * DEFAULT_RAM_FILL_PERCENT / 100;
    if total_bytes <= DEFAULT_RAM_RESERVE_BYTES {
        by_fill.max(1)
    } else {
        by_fill.min(total_bytes - DEFAULT_RAM_RESERVE_BYTES).max(1)
    }
}

pub fn estimate_window_frame_bytes(
    render_w: u64,
    render_h: u64,
    output_w: u64,
    output_h: u64,
    dual_pass: bool,
) -> u64 {
    let est = |w: u64, h: u64, ch: u64| -> u64 {
        ((w.max(1) * h.max(1) * EXR_HALF_BYTES * ch) as f64 * EST_ZIP_RATIO)
            .floor()
            .max(1.0) as u64
    };
    if dual_pass {
        est(render_w, render_h, BEAUTY_CHANNELS) + est(output_w, output_h, GUIDES_CHANNELS)
    } else {
        est(render_w, render_h, SR_CHANNELS)
    }
}

pub fn plan_ram_windows(
    frame_start: i64,
    frame_end: i64,
    bytes_per_frame: u64,
    budget_bytes: u64,
    max_frames: Option<i64>,
) -> Vec<(i64, i64)> {
    if frame_end < frame_start {
        return Vec::new();
    }
    let mut fit = (budget_bytes.max(1) / bytes_per_frame.max(1)).max(1) as i64;
    if let Some(cap) = max_frames {
        if cap > 0 {
            fit = fit.min(cap).max(1);
        }
    }
    let mut windows = Vec::new();
    let mut cur = frame_start;
    while cur <= frame_end {
        let stop = frame_end.min(cur + fit - 1);
        windows.push((cur, stop));
        cur = stop + 1;
    }
    windows
}

pub fn phase_label(phase: &str, start: i64, end: i64) -> String {
    let range = if start == end {
        format!("第 {start} 帧")
    } else {
        format!("第 {start}–{end} 帧")
    };
    match phase {
        "beauty" => format!("Beauty · {range}"),
        "guides" => format!("Guides · {range}"),
        "rebuild" => format!("DLSS 重建 · {range}"),
        _ => format!("渲染 · {range}"),
    }
}

#[derive(Debug, Clone)]
struct Window {
    index: usize,
    start: i64,
    end: i64,
    published: i64,
}

struct WorkerState {
    id: usize,
    generation: u64,
    staging: PathBuf,
    pid: Option<u32>,
    stdin: Option<ChildStdin>,
    ready: bool,
    has_dispatched: bool,
    recycling: bool,
    windows_done: u32,
    started_at: Instant,
    baseline_bytes: Option<u64>,
    window: Option<Window>,
    exited: bool,
}

struct RollingState {
    workers: Vec<WorkerState>,
    staging_dirs: Vec<PathBuf>,
    build_args: Option<Arc<dyn Fn(&PathBuf) -> Vec<String> + Send + Sync>>,
    next: i64,
    next_window_index: usize,
    consumed: i64,
    rendered: i64,
    stopped: bool,
    low_space_since: Option<Instant>,
    next_initial_dispatch_at: Option<Instant>,
    stagger_timer_armed: bool,
}

pub type EmitFn = Arc<dyn Fn(Value) + Send + Sync>;
pub type FailFn = Arc<dyn Fn(String) + Send + Sync>;

pub struct RollingRender {
    blender: String,
    cwd: PathBuf,
    input_dir: PathBuf,
    log_dir: Option<PathBuf>,
    start: i64,
    end: i64,
    cached_frames: HashSet<i64>,
    plan: RollingPlan,
    hourly_recycle: bool,
    emit: EmitFn,
    fail: FailFn,
    state: Arc<Mutex<RollingState>>,
    wait_handles: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl RollingRender {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        blender: String,
        cwd: PathBuf,
        input_dir: PathBuf,
        log_dir: Option<PathBuf>,
        start: i64,
        end: i64,
        cached_frames: HashSet<i64>,
        plan: RollingPlan,
        hourly_recycle: bool,
        emit: EmitFn,
        fail: FailFn,
    ) -> Arc<Self> {
        Arc::new(Self {
            blender,
            cwd,
            input_dir,
            log_dir,
            start,
            end,
            cached_frames,
            plan,
            hourly_recycle,
            emit,
            fail,
            state: Arc::new(Mutex::new(RollingState {
                workers: Vec::new(),
                staging_dirs: Vec::new(),
                build_args: None,
                next: start,
                next_window_index: 0,
                consumed: 0,
                rendered: 0,
                stopped: false,
                low_space_since: None,
                next_initial_dispatch_at: None,
                stagger_timer_armed: false,
            })),
            wait_handles: Arc::new(Mutex::new(Vec::new())),
        })
    }

    pub async fn start<F>(self: &Arc<Self>, build_args: F)
    where
        F: Fn(&PathBuf) -> Vec<String> + Send + Sync + 'static,
    {
        let build_args_arc: Arc<dyn Fn(&PathBuf) -> Vec<String> + Send + Sync> =
            Arc::new(build_args);
        {
            self.state.lock().await.build_args = Some(Arc::clone(&build_args_arc));
        }

        let mut segments = Vec::new();
        let mut cur = self.start;
        let mut idx = 0usize;
        while cur <= self.end {
            while cur <= self.end && self.cached_frames.contains(&cur) {
                cur += 1;
            }
            if cur > self.end {
                break;
            }
            let max_stop = self.end.min(cur + self.plan.frames_per_window - 1);
            let mut stop = cur;
            while stop < max_stop && !self.cached_frames.contains(&(stop + 1)) {
                stop += 1;
            }
            segments.push(json!({
                "index": idx,
                "start": cur,
                "end": stop,
                "total": stop - cur + 1,
            }));
            idx += 1;
            cur = stop + 1;
        }
        let windows = segments.len();

        let mode_label = if self.plan.workers >= 2 {
            "分段并行"
        } else {
            "分段渲染"
        };
        (self.emit)(json!({
            "type": "ram_window_plan",
            "windows": windows,
            "segments": segments,
            "workers": self.plan.workers,
            "frames_per_window": self.plan.frames_per_window,
            "buffer_slots": self.plan.slots,
            "estimated_exr_bytes": self.plan.bytes_per_frame,
            "ram_budget_bytes": self.plan.budget_bytes,
            "reserve_bytes": self.plan.headroom_bytes,
            "worker_recycle_limit_bytes": self.plan.recycle_limit_bytes,
            "message": format!("{mode_label}：{} 进程 · {} 段 · 每段最多 {} 帧", self.plan.workers, windows, self.plan.frames_per_window),
        }));

        let count = self.plan.workers.min(windows);
        for id in 0..count {
            if self.state.lock().await.stopped {
                break;
            }
            let staging = self.input_dir.join(format!("producer-{}", id + 1));
            if let Err(e) = fs::create_dir_all(&staging) {
                self.trigger_fail(format!("Blender 进程 {}：{e}", id + 1)).await;
                break;
            }
            {
                let mut st = self.state.lock().await;
                st.staging_dirs.push(staging.clone());
                st.workers.push(WorkerState {
                    id,
                    generation: 0,
                    staging,
                    pid: None,
                    stdin: None,
                    ready: false,
                    has_dispatched: false,
                    recycling: false,
                    windows_done: 0,
                    started_at: Instant::now(),
                    baseline_bytes: None,
                    window: None,
                    exited: false,
                });
            }
            if !self.spawn_worker_slot(id).await {
                break;
            }
        }
    }

    fn spawn_worker_slot(
        self: &Arc<Self>,
        id: usize,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
        let (staging, build_args, generation) = {
            let mut st = self.state.lock().await;
            if st.stopped {
                return false;
            }
            let Some(ba) = st.build_args.clone() else {
                return false;
            };
            let Some(w) = st.workers.iter_mut().find(|w| w.id == id) else {
                return false;
            };
            w.generation += 1;
            w.ready = false;
            w.recycling = false;
            w.exited = false;
            w.windows_done = 0;
            w.started_at = Instant::now();
            w.baseline_bytes = None;
            w.window = None;
            w.pid = None;
            w.stdin = None;
            (w.staging.clone(), ba, w.generation)
        };

        if let Err(e) = fs::create_dir_all(&staging) {
            self.trigger_fail(format!("Blender 进程 {}：{e}", id + 1)).await;
            return false;
        }
        let cmd_args = (build_args)(&staging);
        let mut cmd = Command::new(&self.blender);
        cmd.args(&cmd_args)
            .current_dir(&self.cwd)
            .no_window()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.trigger_fail(format!("Blender 进程 {}：{e}", id + 1)).await;
                return false;
            }
        };

        let pid = child.id();
        let blog = self.log_dir.as_ref().map(|dir| {
            BlenderLog::new(
                dir.clone(),
                &format!("worker-{}-g{generation}", id + 1),
                pid,
                &cmd_args,
            )
        });
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        {
            let mut st = self.state.lock().await;
            if st.stopped {
                if let Some(p) = pid {
                    kill_process_tree(p);
                }
                let _ = child.start_kill();
                return false;
            }
            if let Some(w) = st.workers.iter_mut().find(|w| w.id == id && w.generation == generation)
            {
                w.pid = pid;
                w.stdin = stdin;
            }
        }

        (self.emit)(json!({
            "type": "blender_pid",
            "worker": id + 1,
            "generation": generation,
            "pid": pid,
            "cmd": cmd_args,
        }));

        if let Some(out) = stdout {
            let this = Arc::clone(self);
            let blog_c = blog.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(ref b) = blog_c {
                        b.record_line("stdout", &line);
                    }
                    this.on_line(id, generation, line).await;
                }
            });
        }
        if let Some(err) = stderr {
            let this = Arc::clone(self);
            let blog_c = blog.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(ref b) = blog_c {
                        b.record_line("stderr", &line);
                    }
                    this.on_line(id, generation, line).await;
                }
            });
        }

        let this = Arc::clone(self);
        let blog_c = blog.clone();
        let handle = tokio::spawn(async move {
            let status = child.wait().await.ok();
            let code = status.and_then(|s| s.code());
            if let Some(ref b) = blog_c {
                b.record_exit(code);
            }
            let should_fail = {
                let mut st = this.state.lock().await;
                let mut expected_exit = st.stopped;
                if let Some(w) = st.workers.iter_mut().find(|w| w.id == id) {
                    if w.generation != generation || w.recycling {
                        expected_exit = true;
                    } else {
                        w.exited = true;
                        w.stdin.take();
                    }
                }
                !expected_exit
            };
            if should_fail {
                let code_str = code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "未知".to_string());
                this.trigger_fail(format!("Blender 进程 {} 意外退出（{code_str}）", id + 1))
                    .await;
            }
        });
        self.wait_handles.lock().await.push(handle);
        true
        })
    }

    async fn recycle_worker_slot(
        self: &Arc<Self>,
        id: usize,
        old_pid: Option<u32>,
        mem_bytes: u64,
        reason: &'static str,
    ) {
        (self.emit)(json!({
            "type": "worker_recycled",
            "worker": id + 1,
            "reason": reason,
            "mem_bytes": mem_bytes,
            "limit_bytes": self.plan.recycle_limit_bytes,
        }));

        // Give the old Blender process a short grace window to exit on stdin EOF,
        // then force-kill if it lingers so OS reclaims its RAM promptly.
        if let Some(pid) = old_pid {
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                if process_private_bytes(pid).is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            if process_private_bytes(pid).is_some() {
                kill_process_tree(pid);
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }

        if self.state.lock().await.stopped {
            return;
        }
        let _ = self.spawn_worker_slot(id).await;
    }

    pub async fn on_consumed(self: &Arc<Self>, count: i64) {
        {
            let mut st = self.state.lock().await;
            st.consumed = st.consumed.max(count);
        }
        self.dispatch().await;
    }

    /// Available bytes left for new EXR frames, bounded by BOTH configured RAM cache
    /// budget (minus files currently in MemFS) AND real free system physical memory.
    fn effective_free_ram(&self) -> u64 {
        let used = dir_bytes(&self.input_dir);
        let free_by_budget = self.plan.budget_bytes.saturating_sub(used);
        let free_by_os = memory_status()
            .map(|(_, avail)| avail.saturating_sub(self.plan.os_reserve_bytes))
            .unwrap_or(u64::MAX);
        free_by_budget.min(free_by_os)
    }

    async fn dispatch(self: &Arc<Self>) {
        if let Some(delay) = self.dispatch_once().await {
            let this = Arc::clone(self);
            tokio::spawn(async move {
                let mut wait = delay;
                loop {
                    tokio::time::sleep(wait).await;
                    {
                        let mut st = this.state.lock().await;
                        st.stagger_timer_armed = false;
                        if st.stopped {
                            return;
                        }
                    }
                    match this.dispatch_once().await {
                        Some(next_wait) => wait = next_wait,
                        None => return,
                    }
                }
            });
        }
    }

    async fn dispatch_once(&self) -> Option<Duration> {
        let mut to_send: Vec<(usize, String)> = Vec::new();
        let mut fail_msg: Option<String> = None;
        let mut schedule_stagger: Option<Duration> = None;

        {
            let mut st = self.state.lock().await;
            if st.stopped {
                return None;
            }
            let pending_frames = |workers: &[WorkerState]| -> i64 {
                workers
                    .iter()
                    .map(|w| {
                        w.window
                            .as_ref()
                            .map(|win| (win.end - win.start + 1 - win.published).max(0))
                            .unwrap_or(0)
                    })
                    .sum()
            };

            let len = st.workers.len();
            for idx in 0..len {
                while st.next <= self.end && self.cached_frames.contains(&st.next) {
                    st.next += 1;
                }
                if st.next > self.end
                    || !st.workers[idx].ready
                    || st.workers[idx].recycling
                    || st.workers[idx].window.is_some()
                {
                    continue;
                }
                if !st.workers[idx].has_dispatched {
                    if let Some(when) = st.next_initial_dispatch_at {
                        let now = Instant::now();
                        if now < when {
                            if !st.stagger_timer_armed {
                                st.stagger_timer_armed = true;
                                schedule_stagger = Some(when - now);
                            }
                            continue;
                        }
                    }
                }
                let max_stop = self.end.min(st.next + self.plan.frames_per_window - 1);
                let mut stop = st.next;
                while stop < max_stop && !self.cached_frames.contains(&(stop + 1)) {
                    stop += 1;
                }
                let count = stop - st.next + 1;
                let reserved = (st.next - self.start - st.consumed).max(0);
                if reserved + count > self.plan.slots {
                    break;
                }

                let pending = pending_frames(&st.workers);
                let free = self.effective_free_ram();
                let floor = self.plan.headroom_bytes
                    + ((pending + count).max(0) as u64) * self.plan.bytes_per_frame;
                if free < floor {
                    if st.low_space_since.is_none() {
                        st.low_space_since = Some(Instant::now());
                        (self.emit)(json!({ "type": "buffer_full", "free": free, "floor": floor }));
                    }
                    let timed_out = st
                        .low_space_since
                        .map(|t| t.elapsed() > Duration::from_secs(30))
                        .unwrap_or(false);
                    if reserved <= 0 || timed_out {
                        fail_msg = Some("可用内存不足，无法继续分配新的渲染分段".to_string());
                    }
                    break;
                }
                if st.low_space_since.take().is_some() {
                    (self.emit)(json!({ "type": "buffer_recovered", "free": free }));
                }

                let win_index = st.next_window_index;
                st.next_window_index += 1;
                let win = Window {
                    index: win_index,
                    start: st.next,
                    end: stop,
                    published: 0,
                };
                let worker_id = st.workers[idx].id;
                let first_dispatch = !st.workers[idx].has_dispatched;
                st.workers[idx].has_dispatched = true;
                st.workers[idx].window = Some(win.clone());
                st.next = stop + 1;
                if first_dispatch {
                    st.next_initial_dispatch_at = Some(Instant::now() + INITIAL_WORKER_STAGGER);
                }

                let phase_msg = if self.plan.workers >= 2 {
                    phase_label("combined", win.start, win.end)
                } else {
                    String::new()
                };
                (self.emit)(json!({
                    "type": "job_phase",
                    "phase": "combined",
                    "window_index": win.index,
                    "message": phase_msg,
                    "frame_start": win.start,
                    "frame_end": win.end,
                    "worker": worker_id + 1,
                    "reserved_frames": reserved + count,
                }));

                let line = format!("{}\n", json!({ "start": win.start, "end": win.end }));
                to_send.push((idx, line));
            }

            for (idx, line) in to_send {
                if let Some(ref mut stdin) = st.workers[idx].stdin {
                    if let Err(e) = stdin.write_all(line.as_bytes()).await {
                        fail_msg = Some(format!("Blender 进程 {} 输入：{e}", st.workers[idx].id + 1));
                        break;
                    }
                    let _ = stdin.flush().await;
                }
            }
        }

        if let Some(msg) = fail_msg {
            self.trigger_fail(msg).await;
            return None;
        }
        schedule_stagger
    }

    async fn on_line(self: &Arc<Self>, worker_id: usize, generation: u64, line: String) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.state.lock().await.stopped {
            return;
        }
        if !trimmed.starts_with("DLSS_EVENT:") {
            let truncated: String = trimmed.chars().take(300).collect();
            (self.emit)(json!({
                "type": "blender_log",
                "worker": worker_id + 1,
                "line": truncated,
            }));
            return;
        }

        let raw = &trimmed["DLSS_EVENT:".len()..];
        let payload: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => {
                self.trigger_fail(format!("Blender 进程 {}：{e}", worker_id + 1))
                    .await;
                return;
            }
        };

        let event = payload.get("event").and_then(|v| v.as_str()).unwrap_or("");
        let mut should_dispatch = false;
        let mut fail_msg: Option<String> = None;
        let mut recycle_req: Option<(Option<u32>, u64, &'static str)> = None;

        {
            let mut st = self.state.lock().await;
            if st.stopped {
                return;
            }
            let current_gen = st
                .workers
                .iter()
                .find(|w| w.id == worker_id)
                .map(|w| w.generation);
            if current_gen != Some(generation) {
                return;
            }

            match event {
                "worker_ready" => {
                    if let Some(w) = st.workers.iter_mut().find(|w| w.id == worker_id) {
                        w.ready = true;
                        should_dispatch = true;
                    }
                }
                "worker_frame" => {
                    let frame = payload.get("frame").and_then(|v| v.as_i64()).unwrap_or(-1);
                    let mut win_info: Option<(usize, i64, i64)> = None;
                    if let Some(w) = st.workers.iter_mut().find(|w| w.id == worker_id) {
                        if let Some(ref mut win) = w.window {
                            if frame == win.start + win.published && frame <= win.end {
                                win.published += 1;
                                win_info = Some((win.index, win.published, win.end - win.start + 1));
                            }
                        }
                    }
                    if let Some((win_index, win_pub, win_total)) = win_info {
                        let rendered = st.rendered;
                        st.rendered += 1;
                        (self.emit)(json!({
                            "type": "frame_done",
                            "frame": self.start + rendered,
                            "total": self.end - self.start + 1,
                            "source_frame": frame,
                            "worker": worker_id + 1,
                            "window_index": win_index,
                            "window_published": win_pub,
                            "window_total": win_total,
                        }));
                    } else {
                        fail_msg = Some(format!(
                            "Blender 进程 {}：收到窗口之外的帧 {frame}",
                            worker_id + 1
                        ));
                    }
                }
                "worker_done" => {
                    let s = payload.get("start").and_then(|v| v.as_i64()).unwrap_or(-1);
                    let e = payload.get("end").and_then(|v| v.as_i64()).unwrap_or(-1);
                    let mut done_index: Option<usize> = None;
                    let mut need_recycle = false;
                    let mut recycle_reason: &'static str = "memory";
                    let mut old_pid: Option<u32> = None;
                    let mut mem_now: u64 = 0;

                    let has_more_work = {
                        let mut probe = st.next;
                        while probe <= self.end && self.cached_frames.contains(&probe) {
                            probe += 1;
                        }
                        probe <= self.end
                    };

                    if let Some(w) = st.workers.iter_mut().find(|w| w.id == worker_id) {
                        if let Some(ref win) = w.window {
                            if s == win.start
                                && e == win.end
                                && win.published == win.end - win.start + 1
                            {
                                done_index = Some(win.index);
                                w.window = None;
                                w.windows_done += 1;

                                if has_more_work {
                                    let mut mem_triggered = false;
                                    if let Some(pid) = w.pid {
                                        if let Some(mem) = process_private_bytes(pid) {
                                            mem_now = mem;
                                            let base = *w.baseline_bytes.get_or_insert(mem);
                                            let over_limit = mem >= self.plan.recycle_limit_bytes
                                                && mem >= base.saturating_add(RECYCLE_GROWTH_DELTA_BYTES);
                                            let low_avail = memory_status()
                                                .map(|(_, avail)| {
                                                    avail < self.plan.low_avail_floor_bytes
                                                        && mem >= base.saturating_add(LOW_AVAIL_GROWTH_DELTA_BYTES)
                                                })
                                                .unwrap_or(false);
                                            if over_limit || low_avail {
                                                mem_triggered = true;
                                            }
                                        } else if w.windows_done >= MAX_WINDOWS_BEFORE_RECYCLE {
                                            mem_triggered = true;
                                        }
                                    }
                                    let hourly_due = self.hourly_recycle
                                        && w.started_at.elapsed() >= HOURLY_RECYCLE_INTERVAL;
                                    if mem_triggered || hourly_due {
                                        need_recycle = true;
                                        recycle_reason = if mem_triggered { "memory" } else { "hourly" };
                                        w.recycling = true;
                                        w.ready = false;
                                        old_pid = w.pid.take();
                                        w.stdin.take();
                                    }
                                }
                            }
                        }
                    }
                    if let Some(win_index) = done_index {
                        (self.emit)(json!({
                            "type": "window_done",
                            "window_index": win_index,
                            "start": s,
                            "end": e,
                            "worker": worker_id + 1,
                        }));
                        if need_recycle {
                            recycle_req = Some((old_pid, mem_now, recycle_reason));
                        } else {
                            should_dispatch = true;
                        }
                    } else {
                        fail_msg = Some(format!(
                            "Blender 进程 {}：渲染窗口结束但 EXR 帧数不符",
                            worker_id + 1
                        ));
                    }
                }
                "error" => {
                    let m = payload
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("渲染失败");
                    fail_msg = Some(format!("Blender 进程 {}：{m}", worker_id + 1));
                }
                "buffer_full" | "buffer_recovered" => {
                    let mut obj = payload.clone();
                    if let Some(map) = obj.as_object_mut() {
                        map.insert("type".to_string(), json!(event));
                        map.insert("worker".to_string(), json!(worker_id + 1));
                    }
                    (self.emit)(obj);
                }
                _ => {}
            }
        }

        if let Some(msg) = fail_msg {
            self.trigger_fail(msg).await;
        } else if let Some((old_pid, mem_now, reason)) = recycle_req {
            let this = Arc::clone(self);
            tokio::spawn(async move {
                this.recycle_worker_slot(worker_id, old_pid, mem_now, reason).await;
            });
        } else if should_dispatch {
            self.dispatch().await;
        }
    }

    async fn trigger_fail(&self, msg: String) {
        let already = {
            let st = self.state.lock().await;
            st.stopped
        };
        if !already {
            (self.fail)(msg);
        }
    }

    pub async fn stop_producers(&self, abort: bool) {
        let pids: Vec<u32> = {
            let mut st = self.state.lock().await;
            st.stopped = true;
            let mut list = Vec::new();
            for w in &mut st.workers {
                w.stdin.take();
                if abort && !w.exited {
                    if let Some(pid) = w.pid {
                        list.push(pid);
                    }
                }
            }
            list
        };

        for pid in pids {
            kill_process_tree(pid);
        }

        let handles: Vec<_> = {
            let mut g = self.wait_handles.lock().await;
            std::mem::take(&mut *g)
        };
        let wait_all = async {
            for h in handles {
                let _ = h.await;
            }
        };
        if tokio::time::timeout(Duration::from_secs(5), wait_all)
            .await
            .is_err()
        {
            let st = self.state.lock().await;
            for w in &st.workers {
                if !w.exited {
                    if let Some(pid) = w.pid {
                        kill_process_tree(pid);
                    }
                }
            }
        }
    }

    pub async fn close(&self, abort: bool) {
        self.stop_producers(abort).await;
        let dirs: Vec<PathBuf> = {
            let st = self.state.lock().await;
            let mut d = st.staging_dirs.clone();
            d.push(self.input_dir.clone());
            d
        };
        for dir in dirs {
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        if is_numeric_exr(name) {
                            let _ = fs::remove_file(entry.path());
                        }
                    }
                }
            }
            let _ = fs::remove_dir(&dir);
        }
    }
}

fn is_numeric_exr(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".exr") else {
        return false;
    };
    let digits = stem.strip_prefix('-').unwrap_or(stem);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

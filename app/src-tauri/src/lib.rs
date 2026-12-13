mod blender_log;
mod orchestrator;
mod pause_store;
mod project;
mod rolling_render;
mod rpc;
mod win_util;
mod winfsp;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use base64::Engine;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WindowEvent};
use tauri_plugin_dialog::DialogExt;

use crate::orchestrator::{ExportRequest, PipelineOrchestrator, ResumeOverrides};
use crate::pause_store::PausedJob;
use crate::project::{list_recent, load_dcp_raw, remember_recent, save_dcp_raw, RecentProject};
use crate::win_util::{open_path_shell, strip_verbatim_prefix};

struct AppState {
    orchestrator: Arc<PipelineOrchestrator>,
    data_dir: PathBuf,
    initial_dcp: Option<String>,
    packaged: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DirEntry {
    name: String,
    is_dir: bool,
    size: u64,
    mtime: f64,
}

fn resolve_backend_and_logs(app: &AppHandle) -> (PathBuf, bool, PathBuf) {
    let resource_backend = app
        .path()
        .resource_dir()
        .ok()
        .map(|d| strip_verbatim_prefix(d).join("backend"))
        .filter(|d| d.join("cli").join("dlss-compositor-cli.exe").is_file());

    if let Some(backend) = resource_backend {
        let logs = strip_verbatim_prefix(
            app.path()
                .app_data_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("dlss-compositor")),
        )
        .join("logs");
        return (backend, true, logs);
    }

    // Dev fallback: walk upward from current dir / executable to find repo root.
    let mut candidates = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.clone());
        if let Some(p) = cwd.parent() {
            candidates.push(p.to_path_buf());
        }
        if let Some(p) = cwd.parent().and_then(|p| p.parent()) {
            candidates.push(p.to_path_buf());
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        for _ in 0..6 {
            if let Some(dir) = cur {
                candidates.push(dir.to_path_buf());
                cur = dir.parent();
            }
        }
    }
    let repo_root = candidates
        .into_iter()
        .find(|d| d.join("pipeline").join("inject.py").is_file())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let logs = repo_root.join("build").join("stage4-out");
    (repo_root, false, logs)
}

fn find_dcp_arg(args: &[String]) -> Option<String> {
    for arg in args.iter().skip(1) {
        if let Some(v) = arg.strip_prefix("--dcp=") {
            if Path::new(v).is_file() {
                return Some(v.to_string());
            }
        } else if arg.to_ascii_lowercase().ends_with(".dcp") && Path::new(arg).is_file() {
            return Some(arg.clone());
        }
    }
    None
}

// ── Tauri Commands ──────────────────────────────────────────────────────────

#[tauri::command]
async fn pipeline_probe(state: State<'_, AppState>) -> Result<Value, String> {
    Ok(state.orchestrator.probe().await)
}

#[tauri::command]
async fn pipeline_inspect(state: State<'_, AppState>, blend: String) -> Result<Value, String> {
    Ok(state.orchestrator.inspect(&blend).await)
}

#[tauri::command]
async fn pipeline_start(state: State<'_, AppState>, req: ExportRequest) -> Result<Value, String> {
    Ok(state.orchestrator.start(req).await)
}

#[tauri::command]
async fn pipeline_stop(state: State<'_, AppState>) -> Result<Value, String> {
    Ok(state.orchestrator.stop().await)
}

#[tauri::command]
async fn pipeline_pause(state: State<'_, AppState>) -> Result<Value, String> {
    Ok(state.orchestrator.pause().await)
}

#[tauri::command]
async fn pipeline_resume_paused(
    state: State<'_, AppState>,
    id: String,
    overrides: Option<ResumeOverrides>,
) -> Result<Value, String> {
    Ok(state.orchestrator.resume_paused(&id, overrides).await)
}

#[tauri::command]
fn paused_list(state: State<'_, AppState>) -> Vec<PausedJob> {
    state.orchestrator.list_paused_jobs()
}

#[tauri::command]
fn paused_delete(state: State<'_, AppState>, id: String) -> Value {
    state.orchestrator.delete_paused_job(&id)
}

#[tauri::command]
async fn nrtool_open(state: State<'_, AppState>, params: Value) -> Result<Value, String> {
    Ok(state.orchestrator.nr_open(params).await)
}

#[tauri::command]
async fn nrtool_preview(
    state: State<'_, AppState>,
    frame: i64,
    settings: Value,
) -> Result<Value, String> {
    Ok(state.orchestrator.nr_preview(frame, settings).await)
}

#[tauri::command]
async fn nrtool_export(state: State<'_, AppState>, params: Value) -> Result<Value, String> {
    Ok(state.orchestrator.nr_export(params).await)
}

#[tauri::command]
async fn nrtool_close(state: State<'_, AppState>) -> Result<Value, String> {
    Ok(state.orchestrator.nr_close().await)
}

#[tauri::command]
async fn nrtool_stop(state: State<'_, AppState>) -> Result<Value, String> {
    Ok(state.orchestrator.nr_stop().await)
}

#[tauri::command]
fn project_load_raw(file_path: String) -> Value {
    load_dcp_raw(&file_path)
}

#[tauri::command]
fn project_save_raw(file_path: String, raw: String) -> Value {
    save_dcp_raw(&file_path, &raw)
}

#[tauri::command]
fn project_recent(state: State<'_, AppState>) -> Vec<RecentProject> {
    list_recent(&state.data_dir)
}

#[tauri::command]
fn project_remember(state: State<'_, AppState>, file_path: String) -> Vec<RecentProject> {
    remember_recent(&state.data_dir, &file_path)
}

#[tauri::command]
fn fs_exists(file_path: String) -> bool {
    !file_path.is_empty() && Path::new(&file_path).exists()
}

#[tauri::command]
fn shell_open_path(file_path: String) -> bool {
    if file_path.is_empty() || !Path::new(&file_path).exists() {
        return false;
    }
    open_path_shell(&file_path)
}

#[tauri::command]
fn fs_list_dir(dir_path: String) -> Option<Vec<DirEntry>> {
    if dir_path.is_empty() {
        return None;
    }
    let entries = fs::read_dir(&dir_path).ok()?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let meta = entry.metadata().ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = if is_dir {
            0
        } else {
            meta.as_ref().map(|m| m.len()).unwrap_or(0)
        };
        let mtime = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        out.push(DirEntry {
            name,
            is_dir,
            size,
            mtime,
        });
    }
    Some(out)
}

#[tauri::command]
fn app_install_winfsp(state: State<'_, AppState>) -> Value {
    state.orchestrator.install_winfsp()
}

#[tauri::command]
fn app_launch_flags(app: AppHandle, state: State<'_, AppState>) -> Value {
    json!({
        "blend": Value::Null,
        "dcp": state.initial_dcp,
        "home": state.initial_dcp.is_none(),
        "autoExport": false,
        "page": Value::Null,
        "rail": Value::Null,
        "packaged": state.packaged,
        "version": app.package_info().version.to_string(),
    })
}

#[tauri::command]
fn app_set_cli_log(state: State<'_, AppState>, enabled: bool) {
    state.orchestrator.set_cli_log(enabled);
}

#[tauri::command]
fn preview_data_url(file_path: String) -> Option<String> {
    if file_path.is_empty() {
        return None;
    }
    let bytes = fs::read(&file_path).ok()?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:image/png;base64,{encoded}"))
}

#[tauri::command]
async fn dialog_pick_file(
    app: AppHandle,
    title: String,
    filter_name: Option<String>,
    extensions: Option<Vec<String>>,
) -> Option<String> {
    let mut builder = app.dialog().file().set_title(&title);
    if let (Some(name), Some(exts)) = (filter_name, extensions) {
        let refs: Vec<&str> = exts.iter().map(|s| s.as_str()).collect();
        builder = builder.add_filter(name, &refs);
    }
    builder
        .blocking_pick_file()
        .and_then(|p| p.into_path().ok())
        .map(|p| p.to_string_lossy().to_string())
}

#[tauri::command]
async fn dialog_pick_dir(app: AppHandle, title: String) -> Option<String> {
    app.dialog()
        .file()
        .set_title(&title)
        .blocking_pick_folder()
        .and_then(|p| p.into_path().ok())
        .map(|p| p.to_string_lossy().to_string())
}

#[tauri::command]
async fn dialog_save_file(
    app: AppHandle,
    title: String,
    default_path: Option<String>,
    filter_name: Option<String>,
    extensions: Option<Vec<String>>,
    ensure_ext: Option<String>,
) -> Option<String> {
    let mut builder = app.dialog().file().set_title(&title);
    if let Some(ref dp) = default_path {
        if !dp.is_empty() {
            let p = Path::new(dp);
            if let Some(parent) = p.parent() {
                if parent.is_dir() {
                    builder = builder.set_directory(parent);
                }
            }
            if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                builder = builder.set_file_name(name);
            }
        }
    }
    if let (Some(name), Some(exts)) = (filter_name, extensions) {
        let refs: Vec<&str> = exts.iter().map(|s| s.as_str()).collect();
        builder = builder.add_filter(name, &refs);
    }
    let mut picked = builder
        .blocking_save_file()
        .and_then(|p| p.into_path().ok())
        .map(|p| p.to_string_lossy().to_string())?;
    if let Some(ext) = ensure_ext {
        if !picked.to_ascii_lowercase().ends_with(&ext.to_ascii_lowercase()) {
            picked.push_str(&ext);
        }
    }
    Some(picked)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let args: Vec<String> = std::env::args().collect();
    let initial_dcp = find_dcp_arg(&args);

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.unminimize();
                let _ = win.set_focus();
                if let Some(dcp) = find_dcp_arg(&argv) {
                    let _ = app.emit("pipeline:event", json!({ "type": "open_dcp", "path": dcp }));
                }
            }
        }))
        .setup(move |app| {
            let handle = app.handle().clone();
            let (backend_dir, packaged, log_dir) = resolve_backend_and_logs(&handle);
            let data_dir = strip_verbatim_prefix(
                handle
                    .path()
                    .app_data_dir()
                    .unwrap_or_else(|_| std::env::temp_dir().join("dlss-compositor")),
            );

            let emit_handle = handle.clone();
            let orchestrator = PipelineOrchestrator::new(
                backend_dir,
                packaged,
                log_dir,
                data_dir.clone(),
                Arc::new(move |ev| {
                    let _ = emit_handle.emit("pipeline:event", ev);
                }),
            );

            app.manage(AppState {
                orchestrator,
                data_dir,
                initial_dcp,
                packaged,
            });

            if let Some(win) = app.get_webview_window("main") {
                let win_c = win.clone();
                let handle_c = handle.clone();
                win.on_window_event(move |ev| {
                    if let WindowEvent::Resized(_) = ev {
                        if let Ok(max) = win_c.is_maximized() {
                            let _ = handle_c.emit("window:maximized", max);
                        }
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            pipeline_probe,
            pipeline_inspect,
            pipeline_start,
            pipeline_stop,
            pipeline_pause,
            pipeline_resume_paused,
            paused_list,
            paused_delete,
            nrtool_open,
            nrtool_preview,
            nrtool_export,
            nrtool_close,
            nrtool_stop,
            project_load_raw,
            project_save_raw,
            project_recent,
            project_remember,
            fs_exists,
            shell_open_path,
            fs_list_dir,
            app_install_winfsp,
            app_launch_flags,
            app_set_cli_log,
            preview_data_url,
            dialog_pick_file,
            dialog_pick_dir,
            dialog_save_file,
        ])
        .build(tauri::generate_context!())
        .expect("error while building DLSS Compositor");

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            if let Some(state) = app_handle.try_state::<AppState>() {
                let orch = Arc::clone(&state.orchestrator);
                tauri::async_runtime::block_on(async move {
                    orch.shutdown().await;
                });
            }
        }
    });
}

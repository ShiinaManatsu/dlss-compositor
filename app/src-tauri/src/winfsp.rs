use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};

use crate::win_util::{kill_process_tree, logical_drives_mask, CommandExtNoWindow};

const PREFERRED_LETTERS: &[u8] = b"RSTUVWXYZPQ";
const WINFSP_BIN_CANDIDATES: &[&str] = &[
    r"C:\Program Files (x86)\WinFsp\bin",
    r"C:\Program Files\WinFsp\bin",
];

pub const GIB: u64 = 1024 * 1024 * 1024;

/// Default RAM cache budget: 10% of total physical RAM (e.g. 32 GB -> 3 GB), min 1 GB.
pub fn default_cache_limit_gb(total_phys_bytes: u64) -> u32 {
    if total_phys_bytes == 0 {
        return 3;
    }
    let gb = (total_phys_bytes as f64) / (GIB as f64);
    (gb * 0.10).round().clamp(1.0, 64.0) as u32
}

/// Upper bound user can pick in UI: up to 50% of total physical RAM (capped at 64 GB).
pub fn max_cache_limit_gb(total_phys_bytes: u64) -> u32 {
    if total_phys_bytes == 0 {
        return 16;
    }
    let gb = (total_phys_bytes as f64) / (GIB as f64);
    (gb * 0.50).floor().clamp(2.0, 64.0) as u32
}

/// OS safety margin we always keep free in physical RAM so rendering never triggers OOM.
pub fn os_safety_reserve(total_phys_bytes: u64) -> u64 {
    (total_phys_bytes / 16).max(GIB)
}

/// Effective RAM cache budget bounded by BOTH user limit AND currently available physical RAM.
pub fn effective_cache_budget(
    user_limit_gb: u32,
    total_phys_bytes: u64,
    avail_phys_bytes: u64,
) -> (u64, u64) {
    let reserve = os_safety_reserve(total_phys_bytes);
    let user_bytes = (user_limit_gb.max(1) as u64).saturating_mul(GIB);
    let safe_avail = avail_phys_bytes.saturating_sub(reserve);
    (user_bytes.min(safe_avail), reserve)
}

pub fn find_winfsp_bin() -> Option<PathBuf> {
    for dir in WINFSP_BIN_CANDIDATES {
        let p = Path::new(dir);
        if p.join("winfsp-x64.dll").is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

fn find_dlss_memfs_exe(backend_dir: &Path) -> Option<PathBuf> {
    let candidates = [
        backend_dir.join("cli").join("dlss-memfs.exe"),
        backend_dir
            .join("build")
            .join("x64-windows-msvc-release")
            .join("Release")
            .join("dlss-memfs.exe"),
        backend_dir
            .join("build")
            .join("x64-windows-msvc-debug")
            .join("Debug")
            .join("dlss-memfs.exe"),
        backend_dir.join("redist").join("dlss-memfs.exe"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

pub fn find_memfs_exe(backend_dir: &Path) -> Option<PathBuf> {
    if let Some(fast) = find_dlss_memfs_exe(backend_dir) {
        return Some(fast);
    }
    let bundled = backend_dir.join("redist").join("memfs-x64.exe");
    if bundled.is_file() {
        return Some(bundled);
    }
    let dev_res = backend_dir.join("resources").join("memfs-x64.exe");
    if dev_res.is_file() {
        return Some(dev_res);
    }
    if let Some(bin) = find_winfsp_bin() {
        let installed = bin.join("memfs-x64.exe");
        if installed.is_file() {
            return Some(installed);
        }
    }
    None
}

pub fn find_winfsp_msi(backend_dir: &Path) -> Option<PathBuf> {
    let bundled = backend_dir.join("redist").join("winfsp.msi");
    if bundled.is_file() {
        return Some(bundled);
    }
    let dev_res = backend_dir.join("resources").join("winfsp.msi");
    if dev_res.is_file() {
        return Some(dev_res);
    }
    None
}

fn pick_free_letter() -> Result<char, String> {
    let mask = logical_drives_mask();
    for &b in PREFERRED_LETTERS {
        let idx = (b - b'A') as u32;
        if (mask & (1u32 << idx)) == 0 {
            return Ok(b as char);
        }
    }
    Err("没有可用盘符挂载 WinFsp 内存缓存盘".to_string())
}

pub struct WinFspMount {
    pub root: PathBuf,
    child: Child,
    pid: Option<u32>,
}

impl WinFspMount {
    /// Mount a dynamic, zero-UAC WinFsp in-memory filesystem on a free drive letter.
    /// Automatically disappears and returns 100% of RAM when dropped/killed.
    pub async fn mount(backend_dir: &Path) -> Result<Self, String> {
        let winfsp_bin = find_winfsp_bin()
            .ok_or_else(|| "未检测到 WinFsp 运行时，请在「设置」中安装或重新运行安装程序".to_string())?;
        let (memfs_exe, is_dlss_memfs) = if let Some(fast) = find_dlss_memfs_exe(backend_dir) {
            (fast, true)
        } else {
            let fallback = find_memfs_exe(backend_dir)
                .ok_or_else(|| "缺少 dlss-memfs.exe 组件，请重新安装 DLSS Compositor".to_string())?;
            (fallback, false)
        };
        let letter = pick_free_letter()?;
        let mount_arg = format!("{letter}:");
        let root = PathBuf::from(format!("{letter}:\\"));

        let cur_path = std::env::var("PATH").unwrap_or_default();
        let combined_path = format!("{};{cur_path}", winfsp_bin.to_string_lossy());

        let mut cmd = Command::new(&memfs_exe);
        if is_dlss_memfs {
            let pid_str = std::process::id().to_string();
            cmd.args(["-m", &mount_arg, "--parent-pid", &pid_str]);
        } else {
            cmd.args([
                "-i",
                "-n",
                "4096",
                "-s",
                "1073741824",
                "-F",
                "NTFS",
                "-m",
                &mount_arg,
            ]);
        }
        cmd.env("PATH", combined_path)
            .no_window()
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动 WinFsp 内存缓存盘失败：{e}"))?;
        let pid = child.id();

        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if root.exists() {
                return Ok(Self { root, child, pid });
            }
            if let Ok(Some(status)) = child.try_wait() {
                let code = status.code().unwrap_or(1);
                return Err(format!("WinFsp 内存盘挂载失败（exit {code}）"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        if let Some(p) = pid {
            kill_process_tree(p);
        }
        let _ = child.start_kill();
        Err(format!("等待 WinFsp 内存盘 {letter}: 就绪超时"))
    }

    pub async fn unmount(mut self) {
        if let Some(p) = self.pid.take() {
            kill_process_tree(p);
        }
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await;
    }
}

impl Drop for WinFspMount {
    fn drop(&mut self) {
        if let Some(p) = self.pid.take() {
            kill_process_tree(p);
        }
        let _ = self.child.start_kill();
    }
}

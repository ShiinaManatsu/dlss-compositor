use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::Utc;

#[derive(Clone)]
pub struct BlenderLog {
    dir: PathBuf,
    process_label: String,
    log_file: PathBuf,
    started: SystemTime,
    crash_files: Arc<Mutex<HashSet<PathBuf>>>,
}

impl BlenderLog {
    pub fn new(dir: PathBuf, label: &str, pid: Option<u32>, args: &[String]) -> Self {
        let started = SystemTime::now();
        let id_str = pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| Utc::now().timestamp_millis().to_string());
        let process_label = format!("{label}-{id_str}");
        let log_file = dir.join(format!("blender-{process_label}.log"));

        let mut crash_files = HashSet::new();
        if let Some(pos) = args.iter().position(|a| a == "-b") {
            if let Some(blend) = args.get(pos + 1) {
                if let Some(stem) = Path::new(blend).file_stem().and_then(|s| s.to_str()) {
                    crash_files.insert(std::env::temp_dir().join(format!("{stem}.crash.txt")));
                }
            }
        }

        let handle = Self {
            dir,
            process_label,
            log_file,
            started,
            crash_files: Arc::new(Mutex::new(crash_files)),
        };
        let header = format!(
            "{} Blender {}\n{}\n",
            Utc::now().to_rfc3339(),
            handle.process_label,
            serde_json::json!({ "args": args })
        );
        handle.append(&header);
        handle
    }

    pub fn record_line(&self, stream_name: &str, line: &str) {
        self.append(&format!("[{stream_name}] {line}\n"));
        // Detect Blender's "Writing: C:\...\scene.crash.txt"
        if let Some(idx) = line.to_ascii_lowercase().find("writing:") {
            let candidate = line[idx + "writing:".len()..]
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            if candidate.to_ascii_lowercase().ends_with(".crash.txt") {
                let p = PathBuf::from(candidate);
                if p.is_absolute() {
                    if let Ok(mut guard) = self.crash_files.lock() {
                        guard.insert(p);
                    }
                }
            }
        }
    }

    pub fn record_exit(&self, code: Option<i32>) {
        self.append(&format!(
            "\n{} Exit code={:?}\n",
            Utc::now().to_rfc3339(),
            code
        ));
        let files: Vec<PathBuf> = self
            .crash_files
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default();
        let min_time = self
            .started
            .checked_sub(Duration::from_secs(2))
            .unwrap_or(self.started);
        for src in files {
            let Ok(meta) = fs::metadata(&src) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if let Ok(mtime) = meta.modified() {
                if mtime < min_time {
                    continue;
                }
            }
            if let Some(fname) = src.file_name().and_then(|s| s.to_str()) {
                let target = self
                    .dir
                    .join(format!("blender-{}-{fname}", self.process_label));
                if fs::copy(&src, &target).is_ok() {
                    self.append(&format!("Crash report {}\n", target.display()));
                }
            }
        }
    }

    fn append(&self, text: &str) {
        let _ = fs::create_dir_all(&self.dir);
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_file)
        {
            let _ = f.write_all(text.as_bytes());
        }
    }
}

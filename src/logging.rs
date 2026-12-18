//! File Logging & Panic Hook for Windowless Tray Execution
//! Writes structured lines and panic details to `%APPDATA%\aftertone\aftertone.log`.

use std::fs::{create_dir_all, metadata, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024; // 2 MiB

static LOG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Resolves `%APPDATA%\aftertone\aftertone.log` (or a temp fallback on non-Windows).
pub fn log_file_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let trimmed = appdata.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed)
                    .join("aftertone")
                    .join("aftertone.log");
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("aftertone.log");
        }
    }
    std::env::temp_dir().join("aftertone.log")
}

/// Appends a single timestamped line to `aftertone.log` (best-effort, never panics).
pub fn log_line(level: &str, message: &str) {
    let lock = LOG_LOCK.get_or_init(|| Mutex::new(()));
    let Ok(_guard) = lock.lock() else {
        return;
    };

    let path = log_file_path();
    if let Some(parent) = path.parent() {
        let _ = create_dir_all(parent);
    }

    let truncate = metadata(&path)
        .map(|m| m.len() > MAX_LOG_BYTES)
        .unwrap_or(false);

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(!truncate)
        .truncate(truncate)
        .open(&path);

    if let Ok(mut f) = file {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let pid = std::process::id();
        let _ = writeln!(f, "[{} pid={} {}] {}", secs, pid, level, message);
        let _ = f.flush();
    }
}

/// Installs the global panic hook so panics in a windowless tray app are recorded in `aftertone.log`.
pub fn init() {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());

        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };

        log_line("PANIC", &format!("{} at {}", payload, location));
        prev_hook(info);
    }));
}

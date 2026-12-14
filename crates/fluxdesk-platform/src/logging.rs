use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::Local;

struct DailyFileState {
    log_dir: PathBuf,
    current_date: String,
    file: Option<File>,
}

impl DailyFileState {
    fn ensure_file(&mut self) -> Option<&mut File> {
        let today = Local::now().format("%Y-%m-%d").to_string();
        if self.current_date != today || self.file.is_none() {
            let _ = std::fs::create_dir_all(&self.log_dir);
            let path = self.log_dir.join(format!("fluxdesk-{today}.log"));
            self.file = OpenOptions::new().create(true).append(true).open(path).ok();
            self.current_date = today;
        }
        self.file.as_mut()
    }
}

/// Thread-safe daily-rotated log sink (`<exe_dir>/logs/fluxdesk-YYYY-MM-DD.log`) compatible
/// with `tracing_subscriber::fmt().with_writer(...)` that also mirrors output to stderr.
#[derive(Clone)]
pub struct DailyFileLogMakeWriter {
    state: Arc<Mutex<DailyFileState>>,
    also_stderr: bool,
}

pub struct DailyFileLogWriter {
    state: Arc<Mutex<DailyFileState>>,
    also_stderr: bool,
}

impl DailyFileLogMakeWriter {
    /// Resolve the executable directory's `logs/` subfolder cleanly. Falls back to
    /// `FluxDeskPaths::discover()?.logs_dir` only if `<exe_dir>/logs` cannot be created
    /// (for instance inside read-only `Program Files`).
    pub fn beside_executable(also_stderr: bool) -> (Self, PathBuf) {
        let log_dir = resolve_app_log_dir();
        let make = Self::in_dir(log_dir.clone(), also_stderr);
        (make, log_dir)
    }

    pub fn in_dir(log_dir: PathBuf, also_stderr: bool) -> Self {
        let mut st = DailyFileState {
            log_dir,
            current_date: String::new(),
            file: None,
        };
        let _ = st.ensure_file();
        Self {
            state: Arc::new(Mutex::new(st)),
            also_stderr,
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for DailyFileLogMakeWriter {
    type Writer = DailyFileLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        DailyFileLogWriter {
            state: Arc::clone(&self.state),
            also_stderr: self.also_stderr,
        }
    }
}

impl Write for DailyFileLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.also_stderr {
            let _ = io::stderr().write_all(buf);
        }
        if let Ok(mut guard) = self.state.lock() {
            if let Some(f) = guard.ensure_file() {
                let _ = f.write_all(buf);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.also_stderr {
            let _ = io::stderr().flush();
        }
        if let Ok(mut guard) = self.state.lock() {
            if let Some(f) = guard.file.as_mut() {
                let _ = f.flush();
            }
        }
        Ok(())
    }
}

fn resolve_app_log_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let candidate = exe_dir.join("logs");
            if is_writable_dir(&candidate) {
                return candidate;
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let candidate = cwd.join("logs");
        if is_writable_dir(&candidate) {
            return candidate;
        }
    }
    crate::FluxDeskPaths::discover()
        .map(|p| p.logs_dir)
        .unwrap_or_else(|_| std::env::temp_dir().join("fluxdesk-logs"))
}

fn is_writable_dir(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".fluxdesk-write-check");
    if OpenOptions::new().create(true).write(true).open(&probe).is_ok() {
        let _ = std::fs::remove_file(&probe);
        return true;
    }
    false
}

/// Initialize global `tracing_subscriber` writing `INFO`+ logs (overridable via `RUST_LOG`)
/// to daily log files in `<exe_dir>/logs/fluxdesk-YYYY-MM-DD.log`.
pub fn init_daily_file_logging(also_stderr: bool) -> PathBuf {
    let (writer, log_dir) = DailyFileLogMakeWriter::beside_executable(also_stderr);
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .with_ansi(false)
        .with_writer(writer)
        .try_init();
    tracing::info!("FluxDesk logging initialized in {}", log_dir.display());
    log_dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_log_writer_creates_date_stamped_log_file() {
        let dir = std::env::temp_dir().join(format!("fluxdesk-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mk = DailyFileLogMakeWriter::in_dir(dir.clone(), false);
        {
            use tracing_subscriber::fmt::MakeWriter;
            let mut w = mk.make_writer();
            w.write_all(b"test line\n").unwrap();
            w.flush().unwrap();
        }
        let today = Local::now().format("%Y-%m-%d").to_string();
        let expected = dir.join(format!("fluxdesk-{today}.log"));
        let contents = std::fs::read_to_string(&expected).expect("daily log exists");
        assert!(contents.contains("test line"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

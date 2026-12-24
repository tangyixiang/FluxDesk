use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::Local;
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// Structured log target constants for module-level filtering (`RUST_LOG=fluxdesk::display=debug`)
/// and human-readable `[TAG]` classification in daily log files.
pub const LOG_DISPLAY: &str = "fluxdesk::display";
pub const LOG_NETWORK: &str = "fluxdesk::network";
pub const LOG_INPUT: &str = "fluxdesk::input";
pub const LOG_AUDIO: &str = "fluxdesk::audio";
pub const LOG_SESSION: &str = "fluxdesk::session";
pub const LOG_TRANSFER: &str = "fluxdesk::transfer";
pub const LOG_SYSTEM: &str = "fluxdesk::system";

static ACTIVE_LOG_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Map a `tracing` event target to its standardized functional category tag.
pub fn log_category_tag(target: &str) -> &'static str {
    if target == LOG_DISPLAY || target.starts_with("fluxdesk::display") {
        return "DISPLAY";
    }
    if target == LOG_NETWORK || target.starts_with("fluxdesk::network") {
        return "NETWORK";
    }
    if target == LOG_INPUT || target.starts_with("fluxdesk::input") {
        return "INPUT";
    }
    if target == LOG_AUDIO || target.starts_with("fluxdesk::audio") {
        return "AUDIO";
    }
    if target == LOG_SESSION || target.starts_with("fluxdesk::session") {
        return "SESSION";
    }
    if target == LOG_TRANSFER || target.starts_with("fluxdesk::transfer") {
        return "TRANSFER";
    }
    if target == LOG_SYSTEM || target.starts_with("fluxdesk::system") {
        return "SYSTEM";
    }

    if target.starts_with("fluxdesk_capture")
        || target.starts_with("fluxdesk_codec")
        || target.contains("::video_renderer")
        || target.contains("::display")
        || target.contains("::privacy")
    {
        "DISPLAY"
    } else if target.starts_with("fluxdesk_input")
        || target.contains("::input_macos")
        || target.contains("::input_win32")
    {
        "INPUT"
    } else if target.starts_with("fluxdesk_audio") {
        "AUDIO"
    } else if target.starts_with("fluxdesk_media")
        || target.contains("::discovery")
        || target.contains("::mux")
        || target.contains("::transport")
        || target.contains("::easytier")
        || target.contains("::network")
    {
        "NETWORK"
    } else if target.contains("::transfer") || target.contains("::clipboard") {
        "TRANSFER"
    } else if target.contains("::session") || target.contains("::negotiation") {
        "SESSION"
    } else {
        "SYSTEM"
    }
}

/// Formatter writing `YYYY-MM-DD HH:MM:SS.mmm LEVEL [CATEGORY] <message>` lines.
pub struct CategorizedLogFormatter;

impl<S, N> FormatEvent<S, N> for CategorizedLogFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let tag = log_category_tag(meta.target());
        write!(writer, "{ts} {:<5} [{tag}] ", meta.level())?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// Return the currently active log directory (initialized by `init_daily_file_logging`).
pub fn current_log_dir() -> PathBuf {
    ACTIVE_LOG_DIR
        .get()
        .cloned()
        .unwrap_or_else(resolve_app_log_dir)
}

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

/// Initialize global `tracing_subscriber` writing `INFO`+ categorized logs (overridable via `RUST_LOG`)
/// to daily log files in `<exe_dir>/logs/fluxdesk-YYYY-MM-DD.log`.
pub fn init_daily_file_logging(also_stderr: bool) -> PathBuf {
    let (writer, log_dir) = DailyFileLogMakeWriter::beside_executable(also_stderr);
    let _ = ACTIVE_LOG_DIR.set(log_dir.clone());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .with_ansi(false)
        .event_format(CategorizedLogFormatter)
        .with_writer(writer)
        .try_init();
    tracing::info!(
        target: LOG_SYSTEM,
        "FluxDesk logging initialized in {}",
        log_dir.display()
    );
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

    #[test]
    fn log_category_tag_maps_explicit_and_crate_targets() {
        assert_eq!(log_category_tag(LOG_DISPLAY), "DISPLAY");
        assert_eq!(log_category_tag(LOG_NETWORK), "NETWORK");
        assert_eq!(log_category_tag(LOG_INPUT), "INPUT");
        assert_eq!(log_category_tag(LOG_AUDIO), "AUDIO");
        assert_eq!(log_category_tag(LOG_SESSION), "SESSION");
        assert_eq!(log_category_tag(LOG_TRANSFER), "TRANSFER");
        assert_eq!(log_category_tag(LOG_SYSTEM), "SYSTEM");

        assert_eq!(log_category_tag("fluxdesk_codec::windows::ffmpeg_encoder"), "DISPLAY");
        assert_eq!(log_category_tag("fluxdesk_capture::windows_dxgi"), "DISPLAY");
        assert_eq!(log_category_tag("fluxdesk_input::hid_map"), "INPUT");
        assert_eq!(log_category_tag("fluxdesk_audio::opus_codec"), "AUDIO");
        assert_eq!(log_category_tag("fluxdesk_media::abr"), "NETWORK");
        assert_eq!(log_category_tag("fluxdesk_core::mux::media_udp"), "NETWORK");
        assert_eq!(log_category_tag("fluxdesk_core::control::clipboard"), "TRANSFER");
        assert_eq!(log_category_tag("fluxdesk_core::negotiation"), "SESSION");
        assert_eq!(log_category_tag("fluxdesk_service::windows_service"), "SYSTEM");
    }
}

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::{Duration, Local, NaiveDate};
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

/// Number of days daily log files are retained on disk before automatic cleanup.
pub const LOG_RETENTION_DAYS: i64 = 7;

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
        let path = self.log_dir.join(format!("fluxdesk-{today}.log"));
        let needs_reopen = self.current_date != today || self.file.is_none() || !path.exists();
        if needs_reopen {
            // Drop any stale handle first so deleted/unlinked files can be recreated cleanly.
            self.file = None;
            let _ = std::fs::create_dir_all(&self.log_dir);
            prune_expired_logs(&self.log_dir, LOG_RETENTION_DAYS);
            self.file = OpenOptions::new().create(true).append(true).open(&path).ok();
            self.current_date = today;
        }
        self.file.as_mut()
    }
}

/// Extract an embedded `YYYY-MM-DD` date from daily or synced mobile log filenames
/// (e.g. `fluxdesk-2026-12-28.log` or `fluxdesk-mobile-xiaomi-2026-12-28.log`).
fn extract_log_filename_date(file_name: &str) -> Option<NaiveDate> {
    if !file_name.ends_with(".log") {
        return None;
    }
    let stem = file_name.strip_suffix(".log")?;
    let bytes = stem.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    // Scan from the right so names with timestamps like `...-2026-12-28-170500` match cleanly.
    for start in (0..=bytes.len() - 10).rev() {
        let slice = &stem[start..start + 10];
        if slice.as_bytes()[4] == b'-' && slice.as_bytes()[7] == b'-' {
            if let Ok(date) = NaiveDate::parse_from_str(slice, "%Y-%m-%d") {
                return Some(date);
            }
        }
    }
    None
}

/// Remove rotated desktop and synced mobile `.log` files older than `retain_days` days.
pub fn prune_expired_logs(log_dir: &Path, retain_days: i64) {
    let keep_days = retain_days.max(1);
    let cutoff = Local::now().date_naive() - Duration::days(keep_days - 1);
    let Ok(entries) = std::fs::read_dir(log_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.starts_with("fluxdesk-") && name.ends_with(".log")) {
            continue;
        }
        if let Some(file_date) = extract_log_filename_date(name) {
            if file_date < cutoff {
                let _ = std::fs::remove_file(&path);
            }
        }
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
    /// Resolve the single canonical log directory:
    /// - Windows installed mode: `%ProgramData%\FluxDesk\data\logs`
    /// - Windows portable (green) mode: `<exe_dir>\logs`
    /// - Other platforms: `<exe_dir>/logs` if writable, otherwise `FluxDeskPaths::discover()?.logs_dir`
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
    #[cfg(target_os = "windows")]
    {
        if crate::FluxDeskPaths::is_installed_windows_app() {
            return crate::FluxDeskPaths::shared_service_root()
                .join("data")
                .join("logs");
        }
        // Portable (green) build: always write logs next to the executable.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                return exe_dir.join("logs");
            }
        }
        return PathBuf::from("logs");
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                let candidate = exe_dir.join("logs");
                if is_writable_dir(&candidate) {
                    return candidate;
                }
            }
        }
        crate::FluxDeskPaths::discover()
            .map(|p| p.logs_dir)
            .unwrap_or_else(|_| PathBuf::from("logs"))
    }
}

#[cfg(not(target_os = "windows"))]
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
    fn daily_log_writer_recreates_file_after_external_deletion() {
        let dir = std::env::temp_dir().join(format!(
            "fluxdesk-log-recreate-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mk = DailyFileLogMakeWriter::in_dir(dir.clone(), false);
        let today = Local::now().format("%Y-%m-%d").to_string();
        let expected = dir.join(format!("fluxdesk-{today}.log"));

        {
            use tracing_subscriber::fmt::MakeWriter;
            let mut w = mk.make_writer();
            w.write_all(b"first line\n").unwrap();
            w.flush().unwrap();
        }
        assert!(expected.exists());

        std::fs::remove_file(&expected).expect("remove daily log");
        assert!(!expected.exists());

        {
            use tracing_subscriber::fmt::MakeWriter;
            let mut w = mk.make_writer();
            w.write_all(b"recreated line\n").unwrap();
            w.flush().unwrap();
        }
        let contents = std::fs::read_to_string(&expected).expect("recreated daily log exists");
        assert!(contents.contains("recreated line"));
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

    #[test]
    fn prune_expired_logs_retains_seven_days_and_deletes_older_files() {
        let dir = std::env::temp_dir().join(format!(
            "fluxdesk-log-prune-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let today = Local::now().date_naive();
        let d_today = today.format("%Y-%m-%d");
        let d_day6 = (today - Duration::days(6)).format("%Y-%m-%d");
        let d_day7 = (today - Duration::days(7)).format("%Y-%m-%d");
        let d_day10 = (today - Duration::days(10)).format("%Y-%m-%d");

        let keep_today = dir.join(format!("fluxdesk-{d_today}.log"));
        let keep_day6 = dir.join(format!("fluxdesk-{d_day6}.log"));
        let keep_mobile = dir.join(format!("fluxdesk-mobile-xiaomi-{d_day6}-120000.log"));
        let drop_day7 = dir.join(format!("fluxdesk-{d_day7}.log"));
        let drop_mobile = dir.join(format!("fluxdesk-mobile-xiaomi-{d_day10}-120000.log"));
        let keep_other = dir.join("notes.txt");

        for p in [
            &keep_today,
            &keep_day6,
            &keep_mobile,
            &drop_day7,
            &drop_mobile,
            &keep_other,
        ] {
            std::fs::write(p, "x").unwrap();
        }

        prune_expired_logs(&dir, LOG_RETENTION_DAYS);

        assert!(keep_today.exists());
        assert!(keep_day6.exists());
        assert!(keep_mobile.exists());
        assert!(!drop_day7.exists());
        assert!(!drop_mobile.exists());
        assert!(keep_other.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

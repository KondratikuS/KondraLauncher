//! One tracing setup for every binary.
//!
//! Filter with `VICTORY_LOG` (falls back to `RUST_LOG`), e.g.
//! `VICTORY_LOG=victory_loader=trace,info`. Debug and trace output exist
//! only in builds with the `diagnostics` feature; a plain release build
//! logs info and above whatever the filter asks for.
//!
//! `VICTORY_LOG_FILE=<path>` writes the log to that file instead of stderr:
//! under Proton the title's stderr reaches no terminal.
//!
//! `VICTORY_LOG_DIR=<folder>` (when `VICTORY_LOG_FILE` is not set): a file of
//! its own for each run there, `session-<yyyyMMdd-HHmmss>.log` in UTC, keeping
//! the newest [`SESSIONS_KEPT`]. The launchers used to do this with PowerShell
//! from their batch files, which made antivirus heuristics take the release
//! archive for a script dropper.

use std::path::{Path, PathBuf};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

pub fn init(default_level: &str) {
    let filter = std::env::var("VICTORY_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(default_level));
    let path = std::env::var_os("VICTORY_LOG_FILE").map(PathBuf::from).or_else(|| {
        let dir = PathBuf::from(std::env::var_os("VICTORY_LOG_DIR")?);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Some(session_log(&dir, now))
    });
    let file = path.and_then(|path| match std::fs::File::create(&path) {
        Ok(f) => {
            eprintln!("Log: {}", path.display());
            Some(f)
        }
        Err(e) => {
            eprintln!("VIctory: log file {}: {e}; logging to stderr", path.display());
            None
        }
    });
    let layer = tracing_subscriber::fmt::layer().with_target(true);
    let registry = tracing_subscriber::registry().with(CAP).with(filter);
    let _ = match file {
        Some(f) => registry.with(layer.with_ansi(false).with_writer(std::sync::Mutex::new(f))).try_init(),
        None => registry.with(layer.with_writer(std::io::stderr)).try_init(),
    };
}

/// How many `session-*.log` files [`session_log`] leaves in its folder,
/// counting the new one.
pub const SESSIONS_KEPT: usize = 20;

/// The log file for a run that starts `unix_secs` after 1970 in `dir`,
/// which is made if needed; older `session-*.log` files past the newest
/// [`SESSIONS_KEPT`] are removed (best effort: a file in use stays).
fn session_log(dir: &Path, unix_secs: u64) -> PathBuf {
    let _ = std::fs::create_dir_all(dir);
    let mut old: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("session-") && n.ends_with(".log"))
        })
        .collect();
    // The names sort as their times do.
    old.sort();
    for gone in old.iter().rev().skip(SESSIONS_KEPT - 1) {
        let _ = std::fs::remove_file(gone);
    }
    dir.join(format!("session-{}.log", stamp(unix_secs)))
}

/// `yyyyMMdd-HHmmss` in UTC for `unix_secs` after 1970.
fn stamp(unix_secs: u64) -> String {
    let (days, rest) = (unix_secs / 86_400, unix_secs % 86_400);
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3_600,
        rest / 60 % 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::{SESSIONS_KEPT, session_log, stamp};

    #[test]
    fn stamps_are_utc_dates() {
        assert_eq!(stamp(0), "19700101-000000");
        assert_eq!(stamp(951_782_400), "20000229-000000");
        assert_eq!(stamp(1_795_917_025), "20261129-015025");
    }

    #[test]
    fn a_session_log_keeps_the_newest_ones() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..25 {
            std::fs::write(dir.path().join(format!("session-2026010{}-0000{n:02}.log", n % 2)), b"").unwrap();
        }
        std::fs::write(dir.path().join("other.log"), b"").unwrap();
        let new = session_log(dir.path(), 1_795_917_025);
        assert_eq!(new.file_name().unwrap(), "session-20261129-015025.log");
        let left = std::fs::read_dir(dir.path()).unwrap().count();
        // The newest 19 old ones and other.log; the new one is not made yet.
        assert_eq!(left, SESSIONS_KEPT - 1 + 1);
        let fresh = tempfile::tempdir().unwrap();
        let made = fresh.path().join("logs");
        assert!(session_log(&made, 0).starts_with(&made) && made.is_dir());
    }
}

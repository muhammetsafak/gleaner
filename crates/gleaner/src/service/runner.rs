//! Entry point of `gleaner-service`, the binary Task Scheduler starts on Windows.
//!
//! It is built with the Windows GUI subsystem (see `src/bin/gleaner-service.rs`), so it has no
//! console: there is no window to close and no stderr to read. Everything that would have gone
//! to the console, including errors and panics, is written to `gleaner.log` in the data
//! directory instead, and a failure is reported through the exit code so Task Scheduler's
//! restart-on-failure applies.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Mutex;

use gleaner_core::AppPaths;
use tracing_subscriber::EnvFilter;

use crate::cli::serve::{self, ServeArgs};

/// File name of the service log inside the data directory.
pub const LOG_FILE: &str = "gleaner.log";

/// The log is moved aside to `<name>.old` once it grows past this size.
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// Exit code for failures before logging is available (nothing can be written anywhere).
const EXIT_NO_LOG: u8 = 2;

/// Runs `gleaner serve` with file logging; returns the process exit code.
pub fn run() -> ExitCode {
    let Ok(paths) = AppPaths::discover() else {
        return ExitCode::from(EXIT_NO_LOG);
    };
    if paths.ensure_dirs().is_err() {
        return ExitCode::from(EXIT_NO_LOG);
    }
    let log_path = paths.data_dir().join(LOG_FILE);
    // A failed rotation only means the log keeps growing; it must not stop the service.
    let _ = rotate_if_large(&log_path, MAX_LOG_BYTES);
    let Ok(log_file) = OpenOptions::new().create(true).append(true).open(&log_path) else {
        return ExitCode::from(EXIT_NO_LOG);
    };

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(Mutex::new(log_file))
        .try_init();
    std::panic::set_hook(Box::new(|info| tracing::error!("panic: {info}")));

    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|runtime| runtime.block_on(serve::run(&paths, ServeArgs {})));

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("gleaner-service stopped: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Renames `path` to `<path>.old` (replacing an older one) when it exceeds `max_bytes`.
/// A missing file is not an error.
pub fn rotate_if_large(path: &Path, max_bytes: u64) -> io::Result<()> {
    let size = match fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if size <= max_bytes {
        return Ok(());
    }
    let mut old = path.as_os_str().to_owned();
    old.push(".old");
    fs::rename(path, old)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_log_rotation_moves_only_a_file_over_the_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join(LOG_FILE);
        let old = dir.path().join("gleaner.log.old");

        // Missing file: nothing to do.
        rotate_if_large(&log, 10).expect("missing log is fine");

        fs::write(&log, b"0123456789").expect("write");
        rotate_if_large(&log, 10).expect("at the limit stays");
        assert!(log.exists() && !old.exists());

        fs::write(&log, b"0123456789x").expect("write");
        rotate_if_large(&log, 10).expect("rotate");
        assert!(!log.exists());
        assert_eq!(fs::read(&old).expect("old"), b"0123456789x");

        // An existing `.old` is replaced.
        fs::write(&log, b"new new new").expect("write");
        rotate_if_large(&log, 10).expect("rotate again");
        assert_eq!(fs::read(&old).expect("old"), b"new new new");
    }
}

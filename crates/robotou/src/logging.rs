//! File logging to `<data dir>/logs/robotou.log`. Nothing is ever written to stdout.

use tracing_appender::non_blocking::WorkerGuard;

/// Starts logging. The returned guard must live as long as the program so buffered lines
/// are flushed. Returns `None` when there is no data directory or logging cannot start.
pub fn init() -> Option<WorkerGuard> {
    let dirs = directories::ProjectDirs::from("", "", "robotou")?;
    let dir = dirs.data_dir().join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let appender = tracing_appender::rolling::never(&dir, "robotou.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .try_init()
        .ok()?;
    Some(guard)
}

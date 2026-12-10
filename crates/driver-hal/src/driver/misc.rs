use crate::shared_memory::SharedAudioBuffer;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::Duration;

pub(super) fn spawn_engine_heartbeat(
    path: PathBuf,
    interval: Duration,
) -> std::io::Result<(Arc<AtomicBool>, JoinHandle<()>)> {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let handle = std::thread::Builder::new()
        .name("sotf-hal-heartbeat".to_string())
        .spawn(move || run_engine_heartbeat(&path, interval, thread_stop))?;

    Ok((stop, handle))
}

pub(super) fn run_engine_heartbeat(path: &Path, interval: Duration, stop: Arc<AtomicBool>) {
    let mut buffer = SharedAudioBuffer::open(path).ok();
    // Progress baseline lives only here, never in shared memory: while HAL
    // IO is active a beat stamps only when audio actually advanced since
    // the previous beat, so a wedged pipeline goes stale for the reader
    // instead of looking alive. Reset whenever the mapping is reopened.
    let mut last_progress: Option<(u64, u64)> = None;
    while !stop.load(Ordering::Acquire) {
        if buffer.is_none() {
            buffer = SharedAudioBuffer::open(path).ok();
            last_progress = None;
        }

        if let Some(ref buf) = buffer {
            buf.refresh_daemon_heartbeat_if_progressed(&mut last_progress);
        }

        std::thread::park_timeout(interval);
    }
}

/// Check if the HAL driver bundle is installed
pub(super) fn check_hal_driver_installed() -> bool {
    use std::path::Path;

    let driver_paths = [
        "/Library/Audio/Plug-Ins/HAL/SotFHAL.driver",
        "/Library/Audio/Plug-Ins/HAL/AutoEQ.driver",
        "/Library/Audio/Plug-Ins/HAL/sotf_hal.driver",
    ];

    driver_paths.iter().any(|path| Path::new(path).exists())
}

use super::consts::DAEMON_HEARTBEAT_INTERVAL;
use super::hal_driver::{HalDriver, initial_shared_memory_geometry, reset_new_daemon_mapping};
use crate::shared_memory::SharedAudioBuffer;
use driver_common::{AudioDriver, ConfigResult, DriverConfig};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::{NamedTempFile, tempdir};

fn spawn_config_ack(path: std::path::PathBuf, status: u32) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buffer = SharedAudioBuffer::open(&path).expect("Failed to open shared memory");
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if buffer.config_changed() && buffer.config_source() == 2 {
                let requested_rate = buffer.requested_sample_rate();
                let requested_frames = buffer.requested_buffer_frames();
                let error_code = if status == 3 { 1 } else { 0 };
                buffer.acknowledge_config_change(
                    requested_rate,
                    requested_frames,
                    status,
                    error_code,
                );
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("Timed out waiting for daemon config request");
    })
}

#[test]
fn test_hal_driver_creation() {
    let driver = HalDriver::new();
    assert!(driver.reader.is_none());
    assert!(driver.config_buffer.is_none());
}

#[test]
fn test_hal_driver_status_before_init() {
    let driver = HalDriver::new();
    let status = driver.status();
    assert!(status.platform_supported);
    assert!(!status.driver_installed);
    assert!(!status.capture_active);
}

#[test]
fn test_new_daemon_mapping_reset_clears_daemon_state_before_adoption() {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let mut buffer = SharedAudioBuffer::create_or_open(temp_file.path(), 48_000, 512, 2)
        .expect("Failed to create shared memory");
    buffer.set_engine_ready(true);
    buffer.header().driver_ready.store(1, Ordering::Release);
    buffer.header().write_position.store(64, Ordering::Release);
    buffer.header().read_position.store(32, Ordering::Release);

    reset_new_daemon_mapping(&mut buffer).expect("fresh daemon mapping reset");

    assert_eq!(buffer.header().engine_ready.load(Ordering::Acquire), 0);
    assert!(buffer.driver_ready());
    assert_eq!(buffer.header().write_position.load(Ordering::Acquire), 0);
    assert_eq!(buffer.header().read_position.load(Ordering::Acquire), 0);
}

#[test]
fn test_hal_driver_status_rejects_orphaned_mapping() {
    let dir = tempdir().expect("Failed to create temp dir");
    let path = dir.path().join("audio.shm");
    let buffer = SharedAudioBuffer::create_or_open(&path, 48_000, 512, 2)
        .expect("Failed to create shared memory");
    buffer.header().active.store(1, Ordering::Release);
    buffer.header().driver_ready.store(1, Ordering::Release);

    let mut driver = HalDriver::new();
    driver.driver_installed = true;
    driver.config_buffer = Some(buffer);
    let live = driver.status();
    assert!(live.capture_active);
    assert!(live.driver_ready);

    std::fs::remove_file(&path).expect("unlink shared memory");
    let orphaned = driver.status();
    assert!(!orphaned.capture_active);
    assert!(!orphaned.driver_ready);
    assert_eq!(orphaned.sample_rate, 48_000);
    assert_eq!(orphaned.channel_count, 2);
}

#[test]
fn test_hal_driver_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<HalDriver>();
}

/// Redirect the default shared-memory path for one scope, restoring it on drop.
struct ScopedShmPathOverride {
    previous: Option<std::ffi::OsString>,
}

impl ScopedShmPathOverride {
    fn install(path: &std::path::Path) -> Self {
        let previous = std::env::var_os("SOTF_HAL_SHARED_MEMORY_PATH");
        // SAFETY: the only test that mutates this variable runs under
        // #[serial], and the only other reader of the default-path
        // environment (test_default_shared_memory_path_is_user_isolated)
        // is serialized on the same lock, so no concurrent getenv/setenv
        // pair on this key can occur within this test binary.
        unsafe {
            std::env::set_var("SOTF_HAL_SHARED_MEMORY_PATH", path);
        }
        Self { previous }
    }
}

impl Drop for ScopedShmPathOverride {
    fn drop(&mut self) {
        // SAFETY: same serialization guarantee as install.
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var("SOTF_HAL_SHARED_MEMORY_PATH", value),
                None => std::env::remove_var("SOTF_HAL_SHARED_MEMORY_PATH"),
            }
        }
    }
}

#[test]
#[serial_test::serial]
fn test_initial_geometry_adopts_existing_header() {
    let dir = tempdir().expect("Failed to create temp dir");
    let path = dir.path().join("audio.shm");
    let buffer = SharedAudioBuffer::create_or_open(&path, 96_000, 1_024, 4)
        .expect("Failed to create 96 kHz shared memory");
    drop(buffer);

    let _override = ScopedShmPathOverride::install(&path);
    assert_eq!(initial_shared_memory_geometry(), (96_000, 1_024, 4));
}

#[test]
#[serial_test::serial]
fn test_hal_driver_conforms_to_audio_driver_contract() {
    // Isolate from the live per-user segment: initialize() and poll() would
    // otherwise adopt and consume real HAL negotiation state on machines
    // with a running daemon+driver, and the contract's quiescence assert
    // would observe foreign config changes.
    let dir = tempdir().expect("Failed to create temp dir");
    let _override = ScopedShmPathOverride::install(&dir.path().join("audio.shm"));
    driver_common::test_support::assert_audio_driver_contract(HalDriver::new())
        .expect("HalDriver contract");
}

#[test]
fn test_hal_driver_as_audio_driver() {
    let driver: Box<dyn AudioDriver> = Box::new(HalDriver::new());
    let status = driver.status();
    assert!(status.platform_supported);
    assert_eq!(status.driver_name, "macOS CoreAudio HAL");
}

#[test]
fn test_engine_ready_heartbeat_continues_while_idle() {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let buffer = SharedAudioBuffer::create_or_open(temp_file.path(), 48_000, 512, 2)
        .expect("Failed to create shared memory");

    let mut driver = HalDriver::new();
    driver.config_buffer = Some(buffer);
    driver.set_engine_ready(true);

    let first = driver
        .config_buffer
        .as_ref()
        .expect("Expected config buffer")
        .header()
        .daemon_heartbeat_ms
        .load(Ordering::Acquire);
    thread::sleep(DAEMON_HEARTBEAT_INTERVAL + Duration::from_millis(150));
    let refreshed = driver
        .config_buffer
        .as_ref()
        .expect("Expected config buffer")
        .header()
        .daemon_heartbeat_ms
        .load(Ordering::Acquire);

    assert!(refreshed > first);

    driver.set_engine_ready(false);
    let cleared = driver
        .config_buffer
        .as_ref()
        .expect("Expected config buffer")
        .header()
        .daemon_heartbeat_ms
        .load(Ordering::Acquire);
    assert_eq!(cleared, 0);
}

#[test]
fn test_heartbeat_goes_stale_when_active_and_wedged_then_recovers() {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let buffer = SharedAudioBuffer::create_or_open(temp_file.path(), 48_000, 512, 2)
        .expect("Failed to create shared memory");

    let mut driver = HalDriver::new();
    driver.config_buffer = Some(buffer);
    driver.set_engine_ready(true);
    // HAL IO running: the daemon is expected to keep writing frames.
    driver
        .config_buffer
        .as_ref()
        .expect("Expected config buffer")
        .header()
        .active
        .store(1, Ordering::Release);

    let heartbeat_of = |driver: &HalDriver| {
        driver
            .config_buffer
            .as_ref()
            .expect("Expected config buffer")
            .header()
            .daemon_heartbeat_ms
            .load(Ordering::Acquire)
    };

    // Wedged pipeline: no writes, so frame_counter/write_position freeze
    // and the heartbeat timestamp must stop advancing (it then goes stale
    // for the reader within its existing timeout).
    thread::sleep(DAEMON_HEARTBEAT_INTERVAL * 2 + Duration::from_millis(200));
    let wedged_first = heartbeat_of(&driver);
    thread::sleep(DAEMON_HEARTBEAT_INTERVAL + Duration::from_millis(200));
    let wedged_second = heartbeat_of(&driver);
    assert_eq!(
        wedged_first, wedged_second,
        "wedged active pipeline must not refresh heartbeat"
    );

    // Recovery: frames flowing again must refresh the heartbeat promptly.
    for _ in 0..4 {
        let written = driver
            .config_buffer
            .as_mut()
            .expect("Expected config buffer")
            .write_audio(&vec![0.0f32; 128 * 2]);
        assert!(written > 0, "test write must advance the ring");
        thread::sleep(DAEMON_HEARTBEAT_INTERVAL + Duration::from_millis(100));
    }
    assert!(
        heartbeat_of(&driver) > wedged_second,
        "advancing progress must refresh heartbeat again"
    );

    driver.set_engine_ready(false);
}

#[test]
fn test_request_config_writes_daemon_request_fields() {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let buffer = SharedAudioBuffer::create_or_open(temp_file.path(), 48_000, 512, 2)
        .expect("Failed to create shared memory");
    let ack = spawn_config_ack(temp_file.path().to_path_buf(), 1);

    let mut driver = HalDriver::new();
    driver.config_buffer = Some(buffer);

    let result = driver.request_config(DriverConfig::new(96_000, 256, 0));

    assert!(matches!(result, ConfigResult::Accepted));
    ack.join().expect("Config ack thread failed");

    let buffer = driver
        .config_buffer
        .as_ref()
        .expect("Expected config buffer");
    assert!(!buffer.config_changed());
    assert_eq!(buffer.config_source(), 2);
    assert_eq!(buffer.requested_sample_rate(), 96_000);
    assert_eq!(buffer.requested_buffer_frames(), 256);
    assert_eq!(buffer.actual_sample_rate(), 96_000);
    assert_eq!(buffer.actual_buffer_frames(), 256);
    assert_eq!(buffer.config_status(), 1);
}

#[test]
fn test_request_config_zero_values_keep_current_geometry() {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let buffer = SharedAudioBuffer::create_or_open(temp_file.path(), 44_100, 1_024, 2)
        .expect("Failed to create shared memory");
    let ack = spawn_config_ack(temp_file.path().to_path_buf(), 1);

    let mut driver = HalDriver::new();
    driver.config_buffer = Some(buffer);

    let result = driver.request_config(DriverConfig::keep_current());

    assert!(matches!(result, ConfigResult::Accepted));
    ack.join().expect("Config ack thread failed");

    let header = driver
        .config_buffer
        .as_ref()
        .expect("Expected config buffer")
        .header();
    assert_eq!(header.requested_sample_rate.load(Ordering::Acquire), 44_100);
    assert_eq!(
        header.requested_buffer_frames.load(Ordering::Acquire),
        1_024
    );
    assert_eq!(header.config_source.load(Ordering::Acquire), 2);
    assert_eq!(header.config_changed.load(Ordering::Acquire), 0);
    assert_eq!(header.config_status.load(Ordering::Acquire), 1);
}

#[test]
fn test_request_config_writes_channel_count_when_capacity_allows() {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let buffer =
        SharedAudioBuffer::create_or_open_with_capacity(temp_file.path(), 48_000, 512, 2, 32)
            .expect("Failed to create shared memory");
    let ack = spawn_config_ack(temp_file.path().to_path_buf(), 1);

    let mut driver = HalDriver::new();
    driver.config_buffer = Some(buffer);

    let result = driver.request_config(DriverConfig::new(48_000, 512, 10));

    assert!(matches!(result, ConfigResult::Accepted));
    ack.join().expect("Config ack thread failed");

    let buffer = driver
        .config_buffer
        .as_ref()
        .expect("Expected config buffer");
    assert_eq!(buffer.channel_count(), 2);
    assert_eq!(buffer.requested_channel_count(), 10);
    assert_eq!(buffer.config_source(), 2);
    assert_eq!(buffer.config_status(), 1);
}

#[test]
fn test_request_config_times_out_without_hal_ack() {
    let temp_file = NamedTempFile::new().expect("Failed to create temp file");
    let buffer = SharedAudioBuffer::create_or_open(temp_file.path(), 48_000, 512, 2)
        .expect("Failed to create shared memory");

    let mut driver = HalDriver::new();
    driver.config_buffer = Some(buffer);

    let result = driver.request_config(DriverConfig::new(96_000, 256, 0));

    assert!(matches!(result, ConfigResult::Error(_)));
}

#[test]
fn config_ack_contention_is_retried_without_claiming_readiness_or_losing_identity() {
    let file = NamedTempFile::new().unwrap();
    let buffer = SharedAudioBuffer::create_or_open(file.path(), 48_000, 64, 2).unwrap();
    let id = buffer
        .publish_config_request(DriverConfig::new(96_000, 128, 8), 1)
        .unwrap();
    let mut driver = HalDriver::new();
    driver.config_buffer = Some(buffer);
    assert_eq!(driver.poll_config_request().unwrap().request_id, id);
    driver
        .config_buffer
        .as_ref()
        .unwrap()
        .header()
        .control_lock
        .store(1, Ordering::Release);
    assert!(driver.config_request_is_current(id));
    let actual = DriverConfig::new(44_100, 256, 4);
    assert!(!driver.acknowledge_config_request(
        id,
        actual,
        ConfigResult::negotiated(44_100, 256, 4)
    ));
    assert!(driver.set_engine_ready_checked(true).is_err());
    assert!(!driver.config_buffer.as_ref().unwrap().engine_ready());
    driver
        .config_buffer
        .as_ref()
        .unwrap()
        .header()
        .control_lock
        .store(0, Ordering::Release);
    assert!(driver.poll_config_request().is_none());
    let snapshot = driver
        .config_buffer
        .as_ref()
        .unwrap()
        .configuration_snapshot()
        .unwrap();
    assert_eq!(snapshot.request.request_id, id);
    assert_eq!(snapshot.actual, actual);
    assert_eq!(snapshot.status, 2);
    assert!(!snapshot.pending);
}

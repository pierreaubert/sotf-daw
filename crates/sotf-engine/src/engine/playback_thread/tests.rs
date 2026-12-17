use super::super::AudioEngineState;
use super::super::PlaybackStopAck;
use super::super::plan_output_access;
use super::apply::apply_volume;
use super::apply::apply_volume_clamp;
use super::misc::fallback_output_format;
use super::misc::initial_buffer_size;
use super::misc::is_virtual_output_device_name;
use super::pick::pick_preferred_output_format;
use super::playback::playback_buffer_capacity;
use super::playback::playback_recovery_reason;
use super::playback_state::PlaybackState;
use super::playback_state::copy_playback_controls;
use super::playback_state::flush_completed;
use super::playback_state::read_ring_buffer;
use super::playback_state::request_flush;
use super::runtime::COREAUDIO_IDENTITY_PROBE_IDLE_THRESHOLD;
use super::runtime::required_frame_ring_space;
use super::runtime::should_emit_underrun_milestone;
use super::runtime::should_probe_coreaudio_identity;
use crate::{OutputAccessMode, OutputAccessStatus};
use arc_swap::ArcSwap;
use cpal::SampleFormat;
use rtrb::RingBuffer;
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[cfg(test)]
fn output_access_status_for_device(
    mode: OutputAccessMode,
    output_device: Option<&str>,
) -> OutputAccessStatus {
    plan_output_access(mode, output_device).status
}

#[test]
fn output_meter_tracks_post_volume_peak_before_clamp() {
    let state = PlaybackState::new(16);
    state.volume.store(2.0f32.to_bits(), Ordering::Relaxed);
    state.volume_ramp.snap_to(2.0);
    let mut samples = [0.25, -0.6, 0.1];

    apply_volume_clamp(&mut samples, &state, 1, 48_000);

    assert_eq!(samples, [0.5, -1.0, 0.2]);
    let peak = f32::from_bits(state.output_peak_bits.load(Ordering::Relaxed));
    assert!((peak - 1.2).abs() < 1e-6);
    assert_eq!(state.clipped_sample_count.load(Ordering::Relaxed), 1);
}

#[test]
fn output_meter_treats_non_finite_samples_as_clipping() {
    let state = PlaybackState::new(16);
    let mut samples = [0.5, f32::NAN];

    apply_volume(&mut samples, &state, 1, 48_000);

    let peak = f32::from_bits(state.output_peak_bits.load(Ordering::Relaxed));
    assert!((peak - 0.5).abs() < 1e-6);
    assert_eq!(state.clipped_sample_count.load(Ordering::Relaxed), 1);
}

#[test]
fn output_meter_reset_drops_partial_previous_window() {
    let state = PlaybackState::new(16);
    state
        .output_peak_bits
        .store(1.25f32.to_bits(), Ordering::Relaxed);
    state.clipped_sample_count.store(3, Ordering::Relaxed);

    state.reset_output_meter();

    assert_eq!(
        f32::from_bits(state.output_peak_bits.load(Ordering::Relaxed)),
        0.0
    );
    assert_eq!(state.clipped_sample_count.load(Ordering::Relaxed), 0);
}

#[test]
fn flush_completion_waits_for_callback_before_meter_reset() {
    let (producer, _consumer) = RingBuffer::<f32>::new(16);
    let state = PlaybackState::new(16);
    request_flush(&state);
    state
        .output_peak_bits
        .store(1.25f32.to_bits(), Ordering::Relaxed);
    state.clipped_sample_count.store(3, Ordering::Relaxed);
    state.output_callback_active.store(true, Ordering::Release);

    assert!(!flush_completed(&state, &producer, 16));
    state.output_callback_active.store(false, Ordering::Release);
    assert!(flush_completed(&state, &producer, 16));

    state.reset_output_meter();
    assert_eq!(
        f32::from_bits(state.output_peak_bits.load(Ordering::Relaxed)),
        0.0
    );
    assert_eq!(state.clipped_sample_count.load(Ordering::Relaxed), 0);
}
use std::time::{Duration, Instant};

#[test]
fn playback_stream_error_callbacks_only_record_error_code() {
    let source = include_str!("build.rs");

    assert!(
        !source.contains("rate_limited_log!")
            && !source.contains("format!(\"Stream error")
            && !source.contains("send_playback_event"),
        "playback stream-error callbacks run on the driver thread and must not \
         format, log, or send events; they only record a Copy error code"
    );
    assert!(
        source.contains("StreamErrorCode::from_cpal_error(&err)")
            && source.contains("record_stream_error(&error_state"),
        "playback stream-error callbacks must map the cpal error to a code and record it"
    );
}

#[test]
fn stream_error_code_covers_every_cpal_error_kind() {
    use super::build::StreamErrorCode;

    let kinds = [
        cpal::ErrorKind::DeviceBusy,
        cpal::ErrorKind::DeviceChanged,
        cpal::ErrorKind::DeviceNotAvailable,
        cpal::ErrorKind::HostUnavailable,
        cpal::ErrorKind::InvalidInput,
        cpal::ErrorKind::PermissionDenied,
        cpal::ErrorKind::RealtimeDenied,
        cpal::ErrorKind::ResourceExhausted,
        cpal::ErrorKind::StreamInvalidated,
        cpal::ErrorKind::UnsupportedConfig,
        cpal::ErrorKind::UnsupportedOperation,
        cpal::ErrorKind::Xrun,
        cpal::ErrorKind::BackendError,
        cpal::ErrorKind::Other,
    ];
    let mut seen = std::collections::HashSet::new();
    for kind in kinds {
        let code = StreamErrorCode::from_cpal_error(&cpal::Error::new(kind));
        assert!(seen.insert(code), "duplicate code mapping for {kind:?}");
        assert!(!code.to_string().is_empty(), "empty display for {code:?}");
        assert_eq!(StreamErrorCode::from_slot(code.slot()), Some(code));
    }
    assert_eq!(seen.len(), kinds.len());
    assert_eq!(StreamErrorCode::from_slot(0), None);
}

#[test]
fn stream_error_record_collapses_to_latest_and_counts_drops() {
    use super::build::{StreamErrorCode, record_stream_error, take_stream_error};

    let state = PlaybackState::new(16);
    record_stream_error(&state, StreamErrorCode::DeviceBusy);
    record_stream_error(&state, StreamErrorCode::StreamInvalidated);
    record_stream_error(&state, StreamErrorCode::DeviceNotAvailable);

    let snapshot = take_stream_error(&state).expect("recorded error must drain");
    assert_eq!(snapshot.code, StreamErrorCode::DeviceNotAvailable);
    assert_eq!(snapshot.total, 3);
    assert_eq!(snapshot.dropped, 2);
    assert!(take_stream_error(&state).is_none());

    record_stream_error(&state, StreamErrorCode::BackendError);
    let snapshot = take_stream_error(&state).expect("new error must drain");
    assert_eq!(snapshot.code, StreamErrorCode::BackendError);
    assert_eq!(snapshot.total, 4);
    assert_eq!(snapshot.dropped, 2);
}

#[test]
fn non_fatal_xrun_and_realtime_denied_do_not_trigger_stream_recovery() {
    use super::build::{StreamErrorCode, record_stream_error, take_stream_error};

    let state = PlaybackState::new(16);
    record_stream_error(&state, StreamErrorCode::Xrun);
    record_stream_error(&state, StreamErrorCode::Xrun);
    record_stream_error(&state, StreamErrorCode::RealtimeDenied);

    assert_eq!(state.underrun_count.load(Ordering::Relaxed), 2);
    assert!(state.realtime_denied.load(Ordering::Acquire));
    assert_eq!(state.stream_error_count.load(Ordering::Acquire), 0);
    assert!(take_stream_error(&state).is_none());

    // Non-fatal notifications must also not clobber a pending fatal error.
    record_stream_error(&state, StreamErrorCode::DeviceNotAvailable);
    record_stream_error(&state, StreamErrorCode::Xrun);
    record_stream_error(&state, StreamErrorCode::RealtimeDenied);

    let snapshot = take_stream_error(&state).expect("fatal error must remain pending");
    assert_eq!(snapshot.code, StreamErrorCode::DeviceNotAvailable);
    assert_eq!(snapshot.total, 1);
    assert_eq!(snapshot.dropped, 0);
    assert_eq!(state.underrun_count.load(Ordering::Relaxed), 3);
}

#[test]
fn coreaudio_identity_probe_skips_healthy_callbacks_and_runs_when_stalled() {
    let below_threshold = COREAUDIO_IDENTITY_PROBE_IDLE_THRESHOLD
        .checked_sub(Duration::from_millis(1))
        .unwrap();

    // Advancing callbacks: never probe.
    assert!(!should_probe_coreaudio_identity(
        false,
        42,
        41,
        Duration::from_secs(10),
    ));
    // Paused: never probe.
    assert!(!should_probe_coreaudio_identity(
        true,
        42,
        42,
        Duration::from_secs(10),
    ));
    // Brief gap between consecutive hardware callbacks: do not probe.
    assert!(!should_probe_coreaudio_identity(
        false,
        42,
        42,
        below_threshold,
    ));
    // Callbacks stalled past the idle threshold: probe device identity.
    assert!(should_probe_coreaudio_identity(
        false,
        42,
        42,
        COREAUDIO_IDENTITY_PROBE_IDLE_THRESHOLD,
    ));
}

#[test]
fn primary_f32_output_clamps_after_volume() {
    let source = include_str!("build.rs");

    assert!(
        source.contains("apply_volume_clamp(data, &state_clone, channels, sample_rate);"),
        "primary f32 playback callback must clamp after volume before handing samples to CPAL"
    );
}

#[test]
fn playback_frame_writer_hot_path_has_no_logging_or_formatting() {
    let source = include_str!("frame_writer.rs");

    assert!(
        !source.contains("log::")
            && !source.contains("rate_limited_log!")
            && !source.contains("format!")
            && !source.contains("ThreadEvent::"),
        "playback frame writer hot path must not log or format events"
    );
}

#[test]
fn playback_rebuild_start_failure_resumes_previous_stream() {
    let source = include_str!("runtime.rs");

    assert!(
        source.contains("resume_previous_stream_after_start_failure")
            && source.contains("resumed previous playback stream"),
        "sample-rate/channel rebuild start failures must resume the previous stream instead of leaving playback paused"
    );
}

#[test]
fn playback_does_not_retry_with_device_native_channel_count() {
    let source = include_str!("runtime.rs");
    let forbidden = ["retrying", "with", "device", "native"].join(" ");

    assert!(
        !source.contains(&forbidden),
        "playback must not silently inflate requested stream width to device-native channels"
    );
}

#[test]
fn macos_playback_recovers_when_coreaudio_device_id_changes() {
    let source = include_str!("runtime.rs");

    assert!(
        source.contains("coreaudio_output_device_id(&device_name)")
            && source.contains("CoreAudio device id changed")
            && source.contains("rebuild_playback_stream("),
        "playback should rebuild the output stream when macOS resurrects a named device under a new CoreAudio device id"
    );
}

#[test]
fn macos_exclusive_output_uses_coreaudio_hog_mode_guard() {
    let source = [
        include_str!("core_audio_exclusive_mode_guard.rs"),
        include_str!("runtime.rs"),
        include_str!("misc.rs"),
    ]
    .join("\n");

    assert!(
        source.contains("struct CoreAudioExclusiveModeGuard")
            && source.contains("get_hogging_pid(device_id)")
            && source.contains("toggle_hog_mode(device_id)")
            && source.contains("impl Drop for CoreAudioExclusiveModeGuard")
            && source.contains("activate_for_device(&device_name, output_access)")
            && source.contains("self.output_access_status = status;")
            && source.contains("self.publish_output_configuration();"),
        "macOS exclusive output should acquire CoreAudio hog mode before stream build, publish access changes, and release ownership on drop"
    );
}

#[test]
fn playback_recovery_ignores_coreaudio_identity_change_while_callbacks_advance() {
    let mut last_stream_error_count = 0;
    let mut last_callback_count = 41;
    let mut last_callback_check = Instant::now().checked_sub(Duration::from_secs(10)).unwrap();

    let recovery = playback_recovery_reason(
        false,
        0,
        &mut last_stream_error_count,
        42,
        &mut last_callback_count,
        &mut last_callback_check,
        Duration::from_secs(3),
        100,
        99,
        Some("CoreAudio device id changed".to_string()),
    );

    assert_eq!(recovery, None);
    assert_eq!(last_callback_count, 42);
}

#[test]
fn paused_output_defers_recovery_until_resume() {
    let mut errors = 0;
    let mut callbacks = 3;
    let mut last_check = Instant::now().checked_sub(Duration::from_secs(10)).unwrap();
    let timeout = Duration::from_secs(3);
    assert_eq!(
        playback_recovery_reason(
            true,
            1,
            &mut errors,
            3,
            &mut callbacks,
            &mut last_check,
            timeout,
            100,
            99,
            None
        ),
        None
    );
    assert_eq!(errors, 0, "a paused error must remain pending");
    let recovery = playback_recovery_reason(
        false,
        1,
        &mut errors,
        3,
        &mut callbacks,
        &mut last_check,
        timeout,
        100,
        99,
        None,
    );
    assert!(matches!(
        recovery,
        Some((crate::PlaybackIncidentKind::StreamError, _))
    ));
}

#[test]
fn stalled_callbacks_trigger_recovery_even_when_capture_is_idle() {
    let mut errors = 0;
    let mut callbacks = 0;
    let mut last_check = Instant::now().checked_sub(Duration::from_secs(10)).unwrap();
    let recovery = playback_recovery_reason(
        false,
        0,
        &mut errors,
        0,
        &mut callbacks,
        &mut last_check,
        Duration::from_secs(3),
        0,
        0,
        None,
    );
    assert!(matches!(
        recovery,
        Some((crate::PlaybackIncidentKind::CallbacksStalled, _))
    ));
}

#[test]
fn explicit_output_device_lookup_does_not_silently_fallback() {
    let source = include_str!("misc.rs");
    let explicit_lookup = source
        .split("match crate::devices::find_device(host, device_identifier, false)")
        .nth(1)
        .expect("explicit lookup branch should exist")
        .split("} else {")
        .next()
        .expect("explicit lookup branch should end before default-device branch");

    assert!(
        explicit_lookup.contains("Selected output device")
            && !explicit_lookup.contains("find_fallback()"),
        "an explicit user-selected output must fail loudly instead of falling back to another physical device"
    );
}

#[test]
fn explicit_virtual_output_device_is_honored_when_selected() {
    let source = include_str!("misc.rs");

    assert!(
        source
            .contains("is_virtual_output_device_name(device_identifier) && !allow_virtual_output")
            && source.contains("Explicit virtual output device")
            && source.contains("honoring selection"),
        "explicit virtual output selection should be honored; only implicit defaults are guarded"
    );
}

#[test]
fn default_selection_avoids_opening_virtual_output_when_not_allowed() {
    let source = include_str!("misc.rs");
    let default_branch = source
        .split("} else if !allow_virtual_output && !cfg!(target_os = \"android\") {")
        .nth(1)
        .expect("safe default branch should exist")
        .split("} else {")
        .next()
        .expect("safe default branch should end before virtual-allowed branch");

    assert!(
        default_branch.contains("find_physical_output()")
            && !default_branch.contains("default_output_device()"),
        "systemwide default selection must scan physical outputs without opening the virtual default device"
    );
}

#[test]
fn playback_stats_publish_even_before_frames_arrive() {
    let source = include_str!("runtime.rs");
    let diagnostics_block = source
        .split("fn emit_periodic_diagnostics(&mut self)")
        .nth(1)
        .expect("periodic diagnostics handler should exist")
        .split("fn handle_next_message(&mut self)")
        .next()
        .expect("periodic diagnostics handler should end before queue handling");

    assert!(
        diagnostics_block.contains("ThreadEvent::PlaybackStats")
            && !diagnostics_block.contains("frames_received > 0"),
        "playback stats must report callbacks/underruns during upstream starvation"
    );
}

#[test]
fn playback_underruns_are_not_reported_during_end_of_stream_drain() {
    assert!(should_emit_underrun_milestone(false, 1, 0));
    assert!(should_emit_underrun_milestone(false, 100, 1));
    assert!(!should_emit_underrun_milestone(false, 2, 1));
    assert!(!should_emit_underrun_milestone(false, 100, 100));
    assert!(!should_emit_underrun_milestone(true, 1, 0));
    assert!(!should_emit_underrun_milestone(true, 200, 100));
}

#[test]
fn ios_stub_writes_frame_data_to_ring_buffer_in_bulk() {
    let source = include_str!("../playback_thread_stub.rs");

    assert!(
        !source.contains(concat!("fill_from_iter(frame.data.", "iter().copied())")),
        "iOS playback feeder should bulk-copy frame data into ring-buffer chunks"
    );
}

#[test]
fn read_ring_buffer_discards_samples_while_flush_requested() {
    let (mut producer, mut consumer) = RingBuffer::<f32>::new(8);
    let chunk = producer.write_chunk_uninit(4).unwrap();
    chunk.fill_from_iter([0.25, 0.5, 0.75, 1.0]);

    let state = PlaybackState::new(8);
    request_flush(&state);
    let mut scratch = [1.0; 4];

    let underrun = read_ring_buffer(&mut consumer, &mut scratch, 4, &state, 8);

    assert!(!underrun);
    assert_eq!(scratch, [0.0; 4]);
    assert_eq!(consumer.slots(), 0);
    assert!(!state.flush_requested.load(Ordering::Relaxed));
    assert_eq!(state.total_callback_samples.load(Ordering::Relaxed), 0);
}

#[test]
fn read_ring_buffer_keeps_flush_requested_until_buffer_is_empty() {
    let (mut producer, mut consumer) = RingBuffer::<f32>::new(8);
    let chunk = producer.write_chunk_uninit(8).unwrap();
    chunk.fill_from_iter([0.0; 8]);

    let state = PlaybackState::new(8);
    request_flush(&state);
    let mut scratch = [1.0; 4];

    // 1-callback flush discards all buffered ring samples immediately,
    // clearing flush_requested in a single hardware period.
    read_ring_buffer(&mut consumer, &mut scratch, 4, &state, 8);
    assert_eq!(scratch, [0.0; 4]);
    assert_eq!(consumer.slots(), 0);
    assert!(!state.flush_requested.load(Ordering::Relaxed));
}

#[test]
fn read_ring_buffer_counts_only_consumed_samples_on_underrun() {
    let (mut producer, mut consumer) = RingBuffer::<f32>::new(8);
    let chunk = producer.write_chunk_uninit(3).unwrap();
    chunk.fill_from_iter([0.25, 0.5, 0.75]);

    let state = PlaybackState::new(8);
    let mut scratch = [1.0; 6];

    let underrun = read_ring_buffer(&mut consumer, &mut scratch, 6, &state, 8);

    assert!(underrun);
    assert_eq!(scratch, [0.25, 0.5, 0.75, 0.0, 0.0, 0.0]);
    assert_eq!(state.total_callback_samples.load(Ordering::Relaxed), 3);
}

#[test]
fn f32_output_volume_at_unity_does_not_clip_samples() {
    let state = PlaybackState::new(8);
    let mut scratch = [-1.25, -0.5, 0.5, 1.25];

    apply_volume(&mut scratch, &state, 1, 48_000);

    assert_eq!(scratch, [-1.25, -0.5, 0.5, 1.25]);
}

#[test]
fn playback_buffer_capacity_uses_configured_buffer_ms() {
    assert_eq!(playback_buffer_capacity(48_000, 2, 200), 19_200);
}

#[test]
fn playback_buffer_capacity_scales_with_latency_budget() {
    assert_eq!(playback_buffer_capacity(48_000, 2, 100), 9_600);
    assert_eq!(playback_buffer_capacity(48_000, 2, 250), 24_000);
}

#[test]
fn playback_buffer_capacity_rounds_up_to_whole_frames() {
    // 44.1 kHz * 1 ms = 44.1 frames -> rounds up to 45 whole frames * 6 ch = 270 samples.
    assert_eq!(playback_buffer_capacity(44_100, 6, 1), 270);
    assert_eq!(playback_buffer_capacity(44_100, 6, 1) % 6, 0);
    assert_eq!(playback_buffer_capacity(48_000, 0, 200), 0);
}

#[test]
fn playback_ring_space_gate_uses_actual_frame_length_and_clamps_to_capacity() {
    assert_eq!(required_frame_ring_space(512, 2, 1_280, 2, 4096), 1_280);
    assert_eq!(required_frame_ring_space(512, 2, 1_024, 6, 4096), 3_072);
    assert_eq!(required_frame_ring_space(4096, 2, 8_192, 2, 96), 96);
}

#[test]
fn exclusive_preferred_reports_platform_initial_status_for_cpal_devices() {
    #[cfg(target_os = "macos")]
    let expected = OutputAccessStatus::ExclusivePending;
    #[cfg(not(target_os = "macos"))]
    let expected = OutputAccessStatus::FallbackShared;

    assert_eq!(
        output_access_status_for_device(OutputAccessMode::ExclusivePreferred, None),
        expected
    );
}

#[test]
fn exclusive_required_reports_platform_initial_status_without_exclusive_backend() {
    #[cfg(target_os = "macos")]
    let expected = OutputAccessStatus::ExclusivePending;
    #[cfg(not(target_os = "macos"))]
    let expected = OutputAccessStatus::Unsupported;

    assert_eq!(
        output_access_status_for_device(OutputAccessMode::ExclusiveRequired, None),
        expected
    );
}

#[test]
fn asio_output_reports_exclusive_active() {
    assert_eq!(
        output_access_status_for_device(
            OutputAccessMode::ExclusivePreferred,
            Some("ASIO:Focusrite USB ASIO"),
        ),
        OutputAccessStatus::ExclusiveActive
    );
}

#[test]
fn exclusive_active_uses_fixed_initial_buffer_size() {
    assert_eq!(
        initial_buffer_size(OutputAccessStatus::ExclusiveActive, 256),
        cpal::BufferSize::Fixed(256)
    );
    assert_eq!(
        initial_buffer_size(OutputAccessStatus::FallbackShared, 256),
        cpal::BufferSize::Default
    );
    assert_eq!(
        initial_buffer_size(OutputAccessStatus::ExclusivePending, 256),
        cpal::BufferSize::Default
    );
}

#[test]
fn pick_preferred_output_format_falls_back_to_unsigned_formats() {
    let candidates = vec![
        (SampleFormat::U16, 2, 44_100, 48_000),
        (SampleFormat::U32, 2, 44_100, 48_000),
    ];

    assert_eq!(
        pick_preferred_output_format(&candidates, 2, 48_000),
        Some(SampleFormat::U32)
    );
}

#[test]
fn pick_preferred_output_format_prefers_signed_formats_before_unsigned() {
    let candidates = vec![
        (SampleFormat::U32, 2, 44_100, 48_000),
        (SampleFormat::I16, 2, 44_100, 48_000),
    ];

    assert_eq!(
        pick_preferred_output_format(&candidates, 2, 48_000),
        Some(SampleFormat::I16)
    );
}

#[test]
fn fallback_output_format_prefers_device_default_when_available() {
    assert_eq!(
        fallback_output_format(Some((SampleFormat::U16, 6)), 2),
        (SampleFormat::U16, 6)
    );
}

#[test]
fn fallback_output_format_defaults_to_f32_requested_channels_when_missing() {
    assert_eq!(fallback_output_format(None, 2), (SampleFormat::F32, 2));
}

#[test]
fn is_virtual_output_device_name_matches_known_virtual_outputs() {
    assert!(is_virtual_output_device_name("SotF Virtual Output"));
    assert!(is_virtual_output_device_name("BlackHole 2ch"));
    assert!(is_virtual_output_device_name("ZoomAudioDevice"));
    assert!(is_virtual_output_device_name("Loopback Audio"));
    assert!(is_virtual_output_device_name("Soundflower (2ch)"));
    assert!(is_virtual_output_device_name("Background Music"));
    assert!(is_virtual_output_device_name("Audio Bridge"));
    assert!(is_virtual_output_device_name("Generic Virtual Device"));
    assert!(is_virtual_output_device_name("blackhole 2ch"));
    assert!(is_virtual_output_device_name("zoomaudiodevice"));
    assert!(is_virtual_output_device_name("loopback audio"));
}

#[test]
fn is_virtual_output_device_name_allows_regular_physical_outputs() {
    assert!(!is_virtual_output_device_name("Built-in Output"));
}

#[test]
fn acknowledged_reconfigure_returns_actual_playback_configuration() {
    let (mut playback, command_rx) = super::PlaybackThread::command_probe();
    let responder = std::thread::spawn(move || {
        let super::super::PlaybackCommand::Reconfigure(request) = command_rx.recv().unwrap() else {
            panic!("expected atomic playback reconfiguration command");
        };
        assert!(request.ticket.try_commit());
        request
            .reply_tx
            .send(Ok(super::super::PlaybackConfiguration {
                output_generation: 0,
                sample_rate: 48_000,
                channels: 2,
            }))
            .unwrap();
    });

    let actual = playback.reconfigure(96_000, 6).unwrap();
    assert_eq!(actual.sample_rate, 48_000);
    assert_eq!(actual.channels, 2);
    responder.join().unwrap();
    playback.thread_handle = None;
}

#[test]
fn stop_latch_discards_hot_ring_and_late_frames_without_metering() {
    let (mut producer, mut consumer) = RingBuffer::<f32>::new(8);
    producer
        .write_chunk_uninit(4)
        .unwrap()
        .fill_from_iter([0.9, 0.8, 0.7, 0.6]);
    let state = PlaybackState::new(8);
    state.stop_latched.store(true, Ordering::Relaxed);
    let mut scratch = [1.0; 4];

    // Callback order (build.rs): read, then meter the emitted scratch.
    let underrun = read_ring_buffer(&mut consumer, &mut scratch, 4, &state, 8);
    apply_volume_clamp(&mut scratch, &state, 1, 48_000);

    assert!(!underrun);
    assert_eq!(scratch, [0.0; 4]);
    assert_eq!(consumer.slots(), 0);
    assert_eq!(
        state.output_peak_bits.load(Ordering::Relaxed),
        0.0f32.to_bits()
    );
    assert_eq!(state.clipped_sample_count.load(Ordering::Relaxed), 0);
    // The latch persists past empty: only Resume clears it.
    assert!(state.stop_latched.load(Ordering::Relaxed));

    // Late hot frames post-arm (in-flight stand-ins): unheard (zeros)
    // and uncounted (meter and callback-sample totals untouched).
    producer
        .write_chunk_uninit(4)
        .unwrap()
        .fill_from_iter([0.9, 0.9, 0.9, 0.9]);
    let mut late = [1.0; 4];
    read_ring_buffer(&mut consumer, &mut late, 4, &state, 8);
    apply_volume_clamp(&mut late, &state, 1, 48_000);
    assert_eq!(late, [0.0; 4]);
    assert_eq!(consumer.slots(), 0);
    assert_eq!(
        state.output_peak_bits.load(Ordering::Relaxed),
        0.0f32.to_bits()
    );
    assert_eq!(state.total_callback_samples.load(Ordering::Relaxed), 0);
}

#[test]
fn stashed_stop_acks_fold_late_into_shared_state() {
    let (mut playback, _command_rx) = super::PlaybackThread::command_probe();
    let state = Arc::new(ArcSwap::from_pointee(AudioEngineState {
        playback_epoch: 5,
        playback_peak_max_linear: 0.30,
        ..AudioEngineState::default()
    }));

    let (late_tx, late_rx) = crossbeam::channel::bounded(1);
    let (dead_tx, dead_rx) = crossbeam::channel::bounded(1);
    playback.stash_pending_stop_ack(late_rx);
    playback.stash_pending_stop_ack(dead_rx);
    // Nothing arrived: the latch is untouched.
    playback.collect_ready_stop_acks(&state);
    assert_eq!(state.load().playback_peak_max_linear, 0.30);

    late_tx
        .send(PlaybackStopAck {
            epoch: 5,
            epoch_peak_max: 0.90,
        })
        .unwrap();
    drop(dead_tx);
    playback.collect_ready_stop_acks(&state);
    assert_eq!(state.load().playback_peak_max_linear, 0.90);

    // Stale epochs never contaminate a newer latch.
    let (stale_tx, stale_rx) = crossbeam::channel::bounded(1);
    playback.stash_pending_stop_ack(stale_rx);
    stale_tx
        .send(PlaybackStopAck {
            epoch: 4,
            epoch_peak_max: 1.00,
        })
        .unwrap();
    playback.collect_ready_stop_acks(&state);
    assert_eq!(state.load().playback_peak_max_linear, 0.90);
    playback.thread_handle = None;
}

#[test]
fn rebuild_shares_meter_arcs_with_continuous_accumulation() {
    // A1: controls are configuration (copied), meter is telemetry
    // (shared). The rebuild constructor threads the SAME meter
    // atomics into the new state, so accumulation continues
    // uninterrupted on every path and rebuild order is irrelevant.
    // Control flags must NOT transfer: an inherited latch with no
    // upcoming boundary would wedge the new stream silent.
    let from = PlaybackState::new(16);
    from.volume.store(0.5f32.to_bits(), Ordering::Relaxed);
    from.output_peak_bits
        .fetch_max(0.62f32.to_bits(), Ordering::Relaxed);
    from.clipped_sample_count.store(4, Ordering::Relaxed);
    from.flush_requested.store(true, Ordering::Relaxed);
    from.stop_latched.store(true, Ordering::Relaxed);
    from.output_callback_active.store(true, Ordering::Relaxed);

    let to = PlaybackState::new_sharing_meters(
        16,
        Arc::clone(&from.output_peak_bits),
        Arc::clone(&from.clipped_sample_count),
    );
    copy_playback_controls(&from, &to);

    // Structural sharing: identical atomics, not copies.
    assert!(Arc::ptr_eq(&from.output_peak_bits, &to.output_peak_bits));
    assert!(Arc::ptr_eq(
        &from.clipped_sample_count,
        &to.clipped_sample_count
    ));
    // Continuity both directions: pre-rebuild accumulation is
    // visible post-rebuild, and post-rebuild writes land in the
    // same record (no transfer race, no window lost).
    assert_eq!(
        to.output_peak_bits.load(Ordering::Relaxed),
        0.62f32.to_bits()
    );
    assert_eq!(to.clipped_sample_count.load(Ordering::Relaxed), 4);
    to.output_peak_bits
        .fetch_max(0.71f32.to_bits(), Ordering::Relaxed);
    assert_eq!(
        from.output_peak_bits.load(Ordering::Relaxed),
        0.71f32.to_bits()
    );
    // Controls copy; control flags stay fresh.
    assert_eq!(to.volume.load(Ordering::Relaxed), 0.5f32.to_bits());
    assert!(!to.flush_requested.load(Ordering::Relaxed));
    assert!(!to.stop_latched.load(Ordering::Relaxed));
    assert!(!to.output_callback_active.load(Ordering::Relaxed));
}

#[test]
fn paused_callback_preserves_numbered_audio_until_resume() {
    let (mut producer, mut consumer) = RingBuffer::<f32>::new(8);
    producer
        .write_chunk_uninit(4)
        .unwrap()
        .fill_from_iter([0.1, 0.2, 0.3, 0.4]);
    let state = PlaybackState::new(8);
    state.paused.store(true, Ordering::Release);
    let mut scratch = [1.0; 4];
    assert!(!read_ring_buffer(&mut consumer, &mut scratch, 4, &state, 8));
    assert_eq!(scratch, [0.0; 4]);
    assert_eq!(consumer.slots(), 4);
    state.paused.store(false, Ordering::Release);
    assert!(!read_ring_buffer(&mut consumer, &mut scratch, 4, &state, 8));
    assert_eq!(scratch, [0.1, 0.2, 0.3, 0.4]);
}

#[test]
fn playback_command_queue_is_bounded_and_recovers_after_drain() {
    let (playback, rx) = super::PlaybackThread::command_probe();
    let mut accepted = 0usize;
    let mut full_error = None;
    for _ in 0..(super::PLAYBACK_COMMAND_CAPACITY + 8) {
        match playback.send_command(super::super::PlaybackCommand::SetVolume(0.5)) {
            Ok(()) => accepted += 1,
            Err(e) => {
                full_error = Some(e);
                break;
            }
        }
    }
    assert_eq!(
        accepted,
        super::PLAYBACK_COMMAND_CAPACITY,
        "playback command queue must cap outstanding commands"
    );
    let err = full_error.expect("overflow must surface an error to the caller");
    assert!(
        err.contains("full"),
        "overflow error must name the full queue: {err}"
    );
    assert!(
        matches!(
            rx.recv_timeout(std::time::Duration::from_secs(2)),
            Ok(super::super::PlaybackCommand::SetVolume(v)) if (v - 0.5).abs() < f32::EPSILON
        ),
        "queued command must remain deliverable after overflow"
    );
    playback
        .send_command(super::super::PlaybackCommand::SetVolume(0.5))
        .expect("queue must accept again after draining one slot");
}

#[test]
fn playback_shutdown_is_delivered_when_command_queue_is_full() {
    let (mut playback, rx) = super::PlaybackThread::command_probe();
    for _ in 0..super::PLAYBACK_COMMAND_CAPACITY {
        playback
            .send_command(super::super::PlaybackCommand::SetVolume(0.5))
            .unwrap();
    }
    let drainer = std::thread::spawn(move || {
        let mut seen = Vec::new();
        while let Ok(cmd) = rx.recv_timeout(std::time::Duration::from_secs(5)) {
            let is_shutdown = matches!(cmd, super::super::PlaybackCommand::Shutdown);
            seen.push(cmd);
            if is_shutdown {
                break;
            }
        }
        seen
    });
    playback.shutdown();
    let seen = drainer.join().expect("drainer thread must finish");
    assert_eq!(seen.len(), super::PLAYBACK_COMMAND_CAPACITY + 1);
    assert!(
        matches!(seen.last(), Some(super::super::PlaybackCommand::Shutdown)),
        "shutdown must be delivered after the queued commands, got {seen:?}"
    );
}

#[test]
fn detect_external_hardware_rate_change_matches_dac_rate_switch_only() {
    use super::build::StreamErrorCode;
    use super::runtime::detect_external_hardware_rate_change;

    assert_eq!(
        detect_external_hardware_rate_change(
            44_100,
            Some(96_000),
            Some(StreamErrorCode::StreamInvalidated)
        ),
        Some(96_000)
    );
    assert_eq!(
        detect_external_hardware_rate_change(
            44_100,
            Some(96_000),
            Some(StreamErrorCode::DeviceChanged)
        ),
        Some(96_000)
    );
    assert_eq!(
        detect_external_hardware_rate_change(44_100, Some(96_000), None),
        Some(96_000)
    );
    assert_eq!(
        detect_external_hardware_rate_change(
            44_100,
            Some(44_100),
            Some(StreamErrorCode::StreamInvalidated)
        ),
        None
    );
    assert_eq!(
        detect_external_hardware_rate_change(
            44_100,
            None,
            Some(StreamErrorCode::StreamInvalidated)
        ),
        None
    );
    assert_eq!(
        detect_external_hardware_rate_change(
            44_100,
            Some(0),
            Some(StreamErrorCode::StreamInvalidated)
        ),
        None
    );
    assert_eq!(
        detect_external_hardware_rate_change(
            44_100,
            Some(96_000),
            Some(StreamErrorCode::DeviceBusy)
        ),
        None
    );
}

#[test]
fn playback_kernel_suppresses_stream_recovery_while_hardware_rate_change_pending() {
    use crate::engine::kernel::EngineTime;
    use crate::engine::playback_kernel::{
        PlaybackAction, PlaybackInput, PlaybackKernel, RingObservation,
    };

    let t0 = EngineTime::from_nanos(0);
    let mut kernel = PlaybackKernel::desktop(t0);
    kernel.pending_hardware_rate_change = Some(96_000);

    let obs = RingObservation {
        free_slots: 1024,
        buffer_capacity: 1024,
        callback_flush_completed: true,
        callback_active: false,
        callback_count: 1,
        total_callback_samples: 512,
        stream_error_count: 1,
        underrun_count: 0,
        output_generation: 1,
    };

    let effects = kernel.step(
        PlaybackInput::PollStreamRecovery {
            enabled: true,
            can_probe_coreaudio_identity: true,
        },
        obs,
        EngineTime::from_nanos(1_000_000_000),
    );
    assert!(
        !effects
            .iter()
            .any(|action| matches!(action, PlaybackAction::TriggerStreamRecovery { .. })),
        "stream recovery must stay parked while waiting for hardware rate reconfiguration: {effects:?}"
    );

    let _ = kernel.step(
        PlaybackInput::StreamRebuilt {
            output_generation: 2,
        },
        obs,
        EngineTime::from_nanos(2_000_000_000),
    );
    assert_eq!(kernel.pending_hardware_rate_change, None);
}

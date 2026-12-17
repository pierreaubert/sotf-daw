// Rust guideline compliant 2026-02-21

use super::super::{
    PlaybackCommand, PlaybackConfiguration, PlaybackReconfigureRequest, PlaybackStopAck,
    ProcessingMessage, ThreadEvent, plan_output_access,
};
use super::apply::apply_volume_clamp;
use super::build::{StreamErrorCode, StreamErrorSnapshot, build_output_stream, take_stream_error};
#[cfg(target_os = "macos")]
use super::core_audio_exclusive_mode_guard::CoreAudioExclusiveModeGuard;
use super::coreaudio_mod::coreaudio_output_device_id;
use super::frame_writer::{FrameWriteOutcome, write_frame_to_ring};
use super::misc::SPIN_MS_RINGBUFFER;
use super::misc::initial_buffer_size;
use super::misc::is_virtual_output_device_name;
use super::misc::prefill_silence;
use super::misc::recycle_frame_data;
use super::misc::select_playback_device;
use super::misc::send_playback_event;
use super::misc::snapshot_output_meter;
use super::pick::choose_output_format;
use super::playback::playback_buffer_capacity;
use super::playback_state::PlaybackState;
use super::playback_state::flush_completed;
use super::playback_state::rebuild_playback_stream;
use super::playback_state::request_flush;
use super::playback_state::{copy_playback_controls, read_ring_buffer};
use super::types::FlushMode;
use super::types::{RebuildPlaybackParams, RebuiltPlaybackStream};
use crate::engine::kernel::EngineClock;
#[cfg(test)]
use crate::engine::kernel::EngineTime;
#[cfg(test)]
pub(super) use crate::engine::playback_kernel::{
    COREAUDIO_IDENTITY_PROBE_IDLE_THRESHOLD, should_emit_underrun_milestone,
    should_probe_coreaudio_identity,
};
use crate::engine::playback_kernel::{
    DrainTimeoutDisposition, PlaybackAction, PlaybackInput, PlaybackKernel, RecoveryTrigger,
    RingObservation,
};
use crate::{
    OutputAccessMode, OutputAccessStatus, PlaybackIncident, PlaybackIncidentKind,
    PlaybackIncidentResolution, SinkType,
};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

/// Main playback thread function.
#[allow(
    clippy::too_many_arguments,
    reason = "thread entry point: one argument per playback runtime resource"
)]
pub(super) fn run_playback_thread(
    message_rx: crossbeam::channel::Receiver<ProcessingMessage>,
    command_rx: crossbeam::channel::Receiver<PlaybackCommand>,
    event_tx: super::super::EventSender,
    sample_rate: u32,
    buffer_ms: u32,
    initial_channels: usize,
    frame_size: usize,
    output_device: Option<String>,
    recycle_tx: SyncSender<Vec<f32>>,
    allow_virtual_output: bool,
    output_access: OutputAccessMode,
    sink_type: SinkType,
    shared_output_peak_bits: Arc<AtomicU32>,
    shared_clipped_sample_count: Arc<AtomicU64>,
    #[cfg(feature = "test-util")] lab_pcm_probe: Option<Arc<crate::lab_pcm::LabPcmProbe>>,
    startup_tx: SyncSender<Result<(), String>>,
) -> Result<(), String> {
    let mut runtime = match PlaybackRuntime::new(PlaybackRuntimeParams {
        message_rx,
        command_rx,
        event_tx,
        sample_rate,
        buffer_ms,
        initial_channels,
        frame_size,
        output_device,
        recycle_tx,
        allow_virtual_output,
        output_access,
        sink_type,
        shared_output_peak_bits,
        shared_clipped_sample_count,
        #[cfg(feature = "test-util")]
        lab_pcm_probe,
    }) {
        Ok(runtime) => runtime,
        Err(err) => {
            startup_tx.send(Err(err.clone())).ok();
            return Err(err);
        }
    };
    if startup_tx.send(Ok(())).is_err() {
        return Ok(());
    }
    runtime.run();
    Ok(())
}

struct PlaybackRuntimeParams {
    message_rx: crossbeam::channel::Receiver<ProcessingMessage>,
    command_rx: crossbeam::channel::Receiver<PlaybackCommand>,
    event_tx: super::super::EventSender,
    sample_rate: u32,
    buffer_ms: u32,
    initial_channels: usize,
    frame_size: usize,
    output_device: Option<String>,
    recycle_tx: SyncSender<Vec<f32>>,
    allow_virtual_output: bool,
    output_access: OutputAccessMode,
    sink_type: SinkType,
    shared_output_peak_bits: Arc<AtomicU32>,
    shared_clipped_sample_count: Arc<AtomicU64>,
    #[cfg(feature = "test-util")]
    lab_pcm_probe: Option<Arc<crate::lab_pcm::LabPcmProbe>>,
}

struct PlaybackRuntime {
    #[cfg(feature = "test-util")]
    lab_pcm_probe: Option<Arc<crate::lab_pcm::LabPcmProbe>>,
    incident: Option<PlaybackIncident>,
    pending_output_event: Option<ThreadEvent>,
    message_rx: crossbeam::channel::Receiver<ProcessingMessage>,
    command_rx: crossbeam::channel::Receiver<PlaybackCommand>,
    event_tx: super::super::EventSender,
    recycle_tx: SyncSender<Vec<f32>>,
    host: Option<cpal::Host>,
    output_device: Option<String>,
    allow_virtual_output: bool,
    // Read only by the macOS exclusive-mode recovery path.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    output_access: OutputAccessMode,
    output_access_status: OutputAccessStatus,
    #[cfg(target_os = "macos")]
    backend_exclusive_active: bool,
    #[cfg(target_os = "macos")]
    coreaudio_exclusive_mode: CoreAudioExclusiveModeGuard,
    device: Option<Device>,
    device_name: String,
    coreaudio_device_id: Option<u32>,
    /// Output-device workgroup membership for this feeder thread (macOS).
    /// Held for the runtime's lifetime; dropped on the playback thread.
    workgroup_membership: Option<super::super::rt_priority::WorkgroupMembership>,
    stream: Option<Stream>,
    config: StreamConfig,
    output_format: Option<SampleFormat>,
    lab_output: Option<LabOutput>,
    channels: usize,
    logical_channels: usize,
    frame_size: usize,
    buffer_ms: u32,
    producer: Producer<f32>,
    state: Arc<PlaybackState>,
    buffer_capacity: usize,
    conversion_buffer: Vec<f32>,
    clock: EngineClock,
    kernel: PlaybackKernel,
    pending_stop_ack: Option<super::super::ReplySender<PlaybackStopAck>>,
}

pub(super) fn adopt_playback_epoch_on_state(
    kernel: &mut PlaybackKernel,
    meter: &PlaybackState,
    epoch: u64,
    finalized: bool,
) {
    if epoch == kernel.meter_epoch {
        return;
    }
    if !finalized {
        meter.reset_output_meter();
    }
    kernel.commit_epoch_adoption(epoch);
}

#[cfg(test)]
pub(super) fn take_stop_terminal_on_state(
    kernel: &mut PlaybackKernel,
    meter: &PlaybackState,
) -> PlaybackStopAck {
    let event = snapshot_output_meter(meter, kernel.meter_epoch);
    let peak = match &event {
        ThreadEvent::PlaybackOutputMeter { peak_linear, .. } => *peak_linear,
        _ => 0.0,
    };
    kernel.take_stop_ack_with_peak(peak)
}

#[cfg(test)]
#[path = "runtime_protocol_tests.rs"]
mod protocol_tests;

/// Callback clock and ring consumer for the explicitly selected lab backend.
/// This shares the CPAL callback's ring, volume and meter kernels.
struct LabOutput {
    consumer: Consumer<f32>,
    scratch: Vec<f32>,
    next_tick: Instant,
}

// Bound catch-up work between control/feeder turns. This is a simulator
// budget, not a native callback period or permission to skip elapsed ticks.
const LAB_MAX_CATCHUP_FRAMES: usize = 4096;
const LAB_MAX_CHANNELS: usize = 16;
const LAB_SAMPLE_RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];

#[cfg(test)]
mod lab_tests {
    use super::*;
    use std::sync::mpsc::sync_channel;

    fn runtime() -> PlaybackRuntime {
        let (_message_tx, message_rx) = crossbeam::channel::unbounded();
        let (_command_tx, command_rx) = crossbeam::channel::unbounded();
        let (event_tx, _event_rx) = crossbeam::channel::bounded(64);
        PlaybackRuntime::new(PlaybackRuntimeParams {
            message_rx,
            command_rx,
            event_tx: event_tx.into(),
            sample_rate: 48_000,
            buffer_ms: 200,
            initial_channels: 2,
            frame_size: 64,
            output_device: None,
            recycle_tx: sync_channel(64).0,
            allow_virtual_output: false,
            output_access: OutputAccessMode::Shared,
            sink_type: SinkType::LabNull,
            shared_output_peak_bits: Arc::new(AtomicU32::new(0)),
            shared_clipped_sample_count: Arc::new(AtomicU64::new(0)),
            #[cfg(feature = "test-util")]
            lab_pcm_probe: Some(Arc::new(crate::lab_pcm::LabPcmProbe::default())),
        })
        .expect("lab runtime")
    }

    #[test]
    fn first_callback_stats_are_prompt_retryable_and_generation_scoped() {
        let mut runtime = runtime();
        let (tx, rx) = crossbeam::channel::bounded(1);
        runtime.event_tx = tx.into();
        // Keep periodic diagnostics out of this deterministic readiness test.
        runtime.kernel.cfg.diagnostic_interval = Duration::from_secs(3600);
        runtime.emit_periodic_diagnostics();
        assert!(rx.try_recv().is_err());

        runtime.state.callback_count.store(1, Ordering::Relaxed);
        runtime
            .event_tx
            .try_send(ThreadEvent::DecoderEndOfStream)
            .unwrap();
        runtime.emit_periodic_diagnostics();
        assert_eq!(runtime.kernel.reported_callback_generation, None);
        assert!(matches!(
            rx.try_recv().unwrap(),
            ThreadEvent::DecoderEndOfStream
        ));
        runtime.emit_periodic_diagnostics();
        assert!(
            matches!(rx.try_recv().unwrap(), ThreadEvent::PlaybackStats {
            callback_count: 1, output_generation, ..
        } if output_generation == runtime.state.output_generation)
        );
        runtime.emit_periodic_diagnostics();
        assert!(
            rx.try_recv().is_err(),
            "initial observation must not flood stats"
        );

        let old_generation = runtime.state.output_generation;
        runtime.rebuild_lab_output(96_000, 2, None).unwrap();
        assert_ne!(runtime.state.output_generation, old_generation);
        while rx.try_recv().is_ok() {}
        runtime.emit_periodic_diagnostics();
        assert!(rx.try_recv().is_err(), "replacement needs its own callback");
        runtime.state.callback_count.store(1, Ordering::Relaxed);
        runtime.emit_periodic_diagnostics();
        assert!(
            matches!(rx.try_recv().unwrap(), ThreadEvent::PlaybackStats {
            callback_count: 1, output_generation, ..
        } if output_generation == runtime.state.output_generation)
        );
    }

    #[test]
    fn output_incident_requires_callback_advance_and_retains_identity_across_rebuild() {
        let mut runtime = runtime();
        runtime.state.callback_count.store(42, Ordering::Relaxed);
        runtime.raise_output_incident(
            PlaybackIncidentKind::CallbacksStalled,
            "arbitrary diagnostic text".into(),
        );
        let original = runtime.incident.clone().unwrap();
        runtime.resolve_output_incident_if_healthy();
        assert!(runtime.incident.as_ref().unwrap().is_active());
        let actual = runtime.rebuild_lab_output(96_000, 8, None).unwrap();
        runtime.resolve_output_incident_if_healthy();
        assert!(runtime.incident.as_ref().unwrap().is_active());
        runtime.lab_output.as_mut().unwrap().next_tick = Instant::now();
        runtime.tick_lab_output();
        runtime.resolve_output_incident_if_healthy();
        let resolved = runtime.incident.as_ref().unwrap();
        assert_eq!(resolved.id, original.id);
        assert_eq!(resolved.stream_generation, original.stream_generation);
        assert!(!resolved.is_active());
        let receipt = resolved.resolution.unwrap();
        assert_eq!(receipt.output_generation, actual.output_generation);
        assert!(receipt.callback_count > 0);
    }

    #[test]
    fn prefill_silence_preserves_interleaved_channel_alignment() {
        let (_message_tx, message_rx) = crossbeam::channel::unbounded();
        let (_command_tx, command_rx) = crossbeam::channel::unbounded();
        let (event_tx, _event_rx) = crossbeam::channel::bounded(64);
        // 44.1 kHz * 10 ms = 441 frames (odd!), 2 ch -> 882 samples; half is 441 (unaligned!)
        let mut runtime = PlaybackRuntime::new(PlaybackRuntimeParams {
            message_rx,
            command_rx,
            event_tx: event_tx.into(),
            sample_rate: 44_100,
            buffer_ms: 10,
            initial_channels: 2,
            frame_size: 64,
            output_device: None,
            recycle_tx: sync_channel(64).0,
            allow_virtual_output: false,
            output_access: OutputAccessMode::Shared,
            sink_type: SinkType::LabNull,
            shared_output_peak_bits: Arc::new(AtomicU32::new(0)),
            shared_clipped_sample_count: Arc::new(AtomicU64::new(0)),
            #[cfg(feature = "test-util")]
            lab_pcm_probe: None,
        })
        .expect("lab runtime");

        assert_eq!(
            runtime.buffer_capacity % 2,
            0,
            "buffer capacity {} must be frame-aligned for 2ch",
            runtime.buffer_capacity
        );
        let prefilled = runtime.lab_output.as_ref().unwrap().consumer.slots();
        assert_eq!(
            prefilled % 2,
            0,
            "prefilled silence ({prefilled} samples) must be frame-aligned for 2ch"
        );

        // Push stereo audio [L=1.0, R=-1.0] and confirm channels are never swapped.
        let chunk = runtime.producer.write_chunk_uninit(4).unwrap();
        super::super::misc::write_chunk_bulk(chunk, &[1.0, -1.0, 1.0, -1.0]);
        let consumer = &mut runtime.lab_output.as_mut().unwrap().consumer;
        let total = consumer.slots();
        let mut drained = vec![0.0f32; total];
        read_ring_buffer(
            consumer,
            &mut drained,
            total,
            &runtime.state,
            runtime.buffer_capacity,
        );
        let first_nonzero_frame = drained
            .as_chunks::<2>()
            .0
            .iter()
            .find(|frame| frame[0] != 0.0 || frame[1] != 0.0)
            .expect("expected non-zero stereo frame after prefill");
        assert_eq!(
            first_nonzero_frame,
            &[1.0, -1.0],
            "interleaved L/R channels must not be rotated by silence prefill"
        );

        // Also check 6ch with 1 ms buffer (44.1 frames -> must round up to whole frames = 45 * 6 = 270)
        // and rebuild_lab_output prefill alignment.
        runtime.buffer_ms = 1;
        runtime.rebuild_lab_output(44_100, 6, None).unwrap();
        assert_eq!(
            runtime.buffer_capacity % 6,
            0,
            "rebuilt buffer capacity {} must be frame-aligned for 6ch",
            runtime.buffer_capacity
        );
        assert_eq!(runtime.buffer_capacity, 270);
        let prefilled_6ch = runtime.lab_output.as_ref().unwrap().consumer.slots();
        assert_eq!(
            prefilled_6ch % 6,
            0,
            "rebuilt prefilled silence ({prefilled_6ch} samples) must be frame-aligned for 6ch"
        );
    }

    #[test]
    fn resumed_stream_resolution_requires_new_callbacks_without_additional_errors() {
        let mut runtime = runtime();
        runtime.state.callback_count.store(42, Ordering::Relaxed);
        runtime.state.stream_error_count.store(1, Ordering::Relaxed);
        runtime.raise_output_incident(PlaybackIncidentKind::StreamError, "symptom".into());
        runtime.resolve_output_incident_if_healthy();
        assert!(runtime.incident.as_ref().unwrap().is_active());
        runtime.state.callback_count.store(43, Ordering::Relaxed);
        runtime.state.stream_error_count.store(2, Ordering::Relaxed);
        runtime.resolve_output_incident_if_healthy();
        assert!(runtime.incident.as_ref().unwrap().is_active());
        runtime.raise_output_incident(PlaybackIncidentKind::RebuildFailed, "retry failure".into());
        runtime.state.callback_count.store(44, Ordering::Relaxed);
        runtime.resolve_output_incident_if_healthy();
        assert!(!runtime.incident.as_ref().unwrap().is_active());
    }

    #[test]
    fn full_event_queue_retains_only_the_latest_complete_output_snapshot() {
        let mut runtime = runtime();
        let (tx, rx) = crossbeam::channel::bounded(1);
        tx.try_send(ThreadEvent::ProcessingWarning("occupied".into()))
            .unwrap();
        runtime.event_tx = tx.into();
        let old_generation = runtime.state.output_generation;
        runtime.publish_output_configuration();
        assert!(runtime.pending_output_event.is_some());
        let actual = runtime.rebuild_lab_output(96_000, 8, None).unwrap();
        assert!(actual.output_generation > old_generation);
        assert_eq!(actual.output_generation, runtime.state.output_generation);
        assert!(runtime.pending_output_event.is_some());
        rx.try_recv().unwrap();
        runtime.flush_output_configuration();
        assert!(runtime.pending_output_event.is_none());
        match rx.try_recv().unwrap() {
            ThreadEvent::PlaybackOutputChanged {
                incident: _,
                generation,
                channels,
                device,
                access,
            } => {
                assert_eq!(generation, actual.output_generation);
                assert_eq!(channels, 8);
                assert_eq!(device.as_deref(), Some("Systemwide Lab Output"));
                assert_eq!(access, OutputAccessStatus::Shared);
            }
            event => panic!("unexpected output notification: {event:?}"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn lab_clock_consumes_elapsed_blocks_without_drifting_or_running_early() {
        let mut runtime = runtime();
        while runtime.lab_output.as_mut().unwrap().consumer.pop().is_ok() {}
        let now = Instant::now();
        let period = Duration::from_secs_f64(64.0 / 48_000.0);
        runtime.lab_output.as_mut().unwrap().next_tick = now + period;
        for _ in 0..4 * 64 * 2 {
            runtime.producer.push(0.25).unwrap();
        }
        runtime.tick_lab_output_at(now);
        assert_eq!(runtime.state.callback_count.load(Ordering::Relaxed), 0);
        assert_eq!(
            runtime.producer.slots(),
            runtime.buffer_capacity - 4 * 64 * 2
        );
        runtime.tick_lab_output_at(now + period * 4);
        assert_eq!(runtime.state.callback_count.load(Ordering::Relaxed), 4);
        assert_eq!(runtime.producer.slots(), runtime.buffer_capacity);
        assert_eq!(
            runtime.lab_output.as_ref().unwrap().next_tick,
            now + period * 5
        );
    }

    #[test]
    fn lab_clock_bounds_catchup_work_and_retains_remaining_debt() {
        let mut runtime = runtime();
        while runtime.lab_output.as_mut().unwrap().consumer.pop().is_ok() {}
        let now = Instant::now();
        runtime.lab_output.as_mut().unwrap().next_tick =
            now.checked_sub(Duration::from_secs(1)).unwrap();
        for _ in 0..(LAB_MAX_CATCHUP_FRAMES + 64) * 2 {
            runtime.producer.push(0.25).unwrap();
        }
        runtime.tick_lab_output_at(now);
        assert_eq!(
            runtime.state.callback_count.load(Ordering::Relaxed),
            (LAB_MAX_CATCHUP_FRAMES / 64) as u64
        );
        assert_eq!(runtime.producer.slots(), runtime.buffer_capacity - 64 * 2);
        assert!(runtime.lab_output.as_ref().unwrap().next_tick <= now);
        runtime.tick_lab_output_at(now);
        assert_eq!(runtime.producer.slots(), runtime.buffer_capacity);
        assert_eq!(
            runtime.state.callback_count.load(Ordering::Relaxed),
            (2 * LAB_MAX_CATCHUP_FRAMES / 64) as u64
        );
    }

    #[test]
    fn lab_uses_no_cpal_resources_and_consumes_processed_samples() {
        let mut runtime = runtime();
        assert!(runtime.host.is_none());
        assert!(runtime.device.is_none());
        assert!(runtime.stream.is_none());
        let frame = super::super::super::AudioFrame::new(vec![0.5; 128], 64, 2, 48_000);
        runtime.handle_frame(frame);
        for _ in 0..100 {
            runtime.lab_output.as_mut().unwrap().next_tick = Instant::now();
            runtime.tick_lab_output();
        }
        assert!(runtime.state.callback_count.load(Ordering::Relaxed) >= 100);
        assert!(runtime.state.total_callback_samples.load(Ordering::Relaxed) >= 128);
        assert!(f32::from_bits(runtime.state.output_peak_bits.load(Ordering::Relaxed)) > 0.0);
    }

    #[test]
    fn cancelled_lab_reconfigure_preserves_running_format() {
        let mut runtime = runtime();
        let ticket = super::super::super::HostUpdateTicket::new();
        assert!(ticket.try_begin_execution());
        assert!(ticket.cancel());
        assert!(
            runtime
                .rebuild_lab_output(96_000, 6, Some(&ticket))
                .is_err()
        );
        assert_eq!(runtime.config.sample_rate, 48_000);
        assert_eq!(runtime.logical_channels, 2);
        assert!(runtime.lab_output.is_some());
    }

    #[test]
    fn lab_rejects_unsupported_capabilities() {
        let mut runtime = runtime();
        assert!(runtime.rebuild_lab_output(12_345, 2, None).is_err());
        assert!(runtime.rebuild_lab_output(48_000, 17, None).is_err());
    }

    #[test]
    fn paused_eos_waits_for_resume_before_drain() {
        let mut runtime = runtime();
        let (_cmd_tx, cmd_rx) = crossbeam::channel::unbounded();
        let (_msg_tx, msg_rx) = crossbeam::channel::unbounded();
        runtime.command_rx = cmd_rx;
        runtime.message_rx = msg_rx;
        runtime.kernel.end_of_stream = true;
        runtime.kernel.drain_start = Some(EngineTime::ZERO);
        runtime.handle_command(PlaybackCommand::Pause);
        runtime.handle_empty_queue();
        assert!(runtime.kernel.end_of_stream);
        runtime.handle_command(PlaybackCommand::Resume { epoch: 0 });
        assert!(runtime.kernel.end_of_stream);
        let now = runtime.clock.now();
        assert!(
            now.saturating_duration_since(runtime.kernel.drain_start.unwrap())
                < Duration::from_secs(1)
        );
    }

    #[test]
    fn lab_flush_and_stop_wait_for_consumption() {
        let mut runtime = runtime();
        let (request, receiver) = super::super::super::PlaybackStopRequest::new();
        runtime.handle_command(PlaybackCommand::Stop(request));
        for _ in 0..100 {
            runtime.lab_output.as_mut().unwrap().next_tick = Instant::now();
            runtime.tick_lab_output();
            if flush_completed(&runtime.state, &runtime.producer, runtime.buffer_capacity) {
                break;
            }
        }
        assert!(flush_completed(
            &runtime.state,
            &runtime.producer,
            runtime.buffer_capacity
        ));
        assert!(runtime.finalize_pending_stop_ack(true));
        assert!(
            receiver.try_recv().is_ok(),
            "stop acknowledgment follows drain"
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RuntimeDecision {
    Proceed,
    Continue,
    Break,
}

impl PlaybackRuntime {
    fn new(params: PlaybackRuntimeParams) -> Result<Self, String> {
        if params.sink_type.uses_lab_output() {
            return Self::new_lab(params);
        }
        let PlaybackRuntimeParams {
            message_rx,
            command_rx,
            event_tx,
            sample_rate,
            buffer_ms,
            initial_channels,
            frame_size,
            output_device,
            recycle_tx,
            allow_virtual_output,
            output_access,
            sink_type: _,
            shared_output_peak_bits,
            shared_clipped_sample_count,
            #[cfg(feature = "test-util")]
            lab_pcm_probe,
        } = params;
        set_realtime_priority(sample_rate, frame_size);

        let host = crate::devices::get_host_for_device(output_device.as_deref());
        #[cfg(target_os = "macos")]
        let backend_exclusive_active = output_device
            .as_deref()
            .is_some_and(crate::devices::is_asio_device);

        let output_access_plan = plan_output_access(output_access, output_device.as_deref());
        // Mutated only by the macOS exclusive-mode activation below.
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut output_access_status = output_access_plan.status;
        if output_access.requires_exclusive()
            && output_access_status == OutputAccessStatus::Unsupported
        {
            return Err(output_access_plan.reason.unwrap_or_else(|| {
                "Exclusive output is required, but the selected backend cannot open an exclusive stream"
                    .to_string()
            }));
        }

        let output_device = sanitize_output_device(output_device);
        let device = select_playback_device(&host, output_device.as_deref(), allow_virtual_output)?;
        let device_name = device
            .description()
            .map_or_else(|_| "Unknown".to_string(), |d| d.name().to_string());

        #[cfg(target_os = "macos")]
        let mut coreaudio_exclusive_mode = CoreAudioExclusiveModeGuard::inactive();

        #[cfg(target_os = "macos")]
        if output_access_status == OutputAccessStatus::ExclusivePending {
            let activated =
                coreaudio_exclusive_mode.activate_for_device(&device_name, output_access)?;
            output_access_status = activated;
        }

        let mut channels = initial_channels;
        let mut config = StreamConfig {
            channels: channels as u16,
            sample_rate,
            buffer_size: initial_buffer_size(output_access_status, frame_size),
        };

        let (output_format, hw_channels) = choose_output_format(&device, &config);
        if hw_channels != channels as u16 {
            log::info!(
                "[Playback Thread] Adjusting output channels from {channels} to {hw_channels} (device limitation)"
            );
            channels = hw_channels as usize;
            config.channels = hw_channels;
        }

        let buffer_capacity = playback_buffer_capacity(sample_rate, channels, buffer_ms);
        let (mut producer, consumer) = RingBuffer::<f32>::new(buffer_capacity);
        let state = Arc::new(PlaybackState::new_sharing_meters(
            buffer_capacity,
            shared_output_peak_bits,
            shared_clipped_sample_count,
        ));
        prefill_silence(&mut producer, buffer_capacity / 2, channels);
        let conversion_buffer = conversion_buffer_for_ring(buffer_capacity);

        let stream = build_output_stream(
            &device,
            &config,
            Arc::clone(&state),
            event_tx.clone(),
            consumer,
            output_format,
        )?;
        stream
            .play()
            .map_err(|e| format!("Failed to start stream: {e}"))?;

        let pending_output_event = try_publish_output_event(
            &event_tx,
            output_configuration_event(
                &state,
                initial_channels,
                &device_name,
                output_access_status,
                None,
            ),
        );
        let coreaudio_device_id = coreaudio_output_device_id(&device_name);

        log::info!(
            "[Playback Thread] Started - {sample_rate}Hz, {channels} channels, format: {output_format:?}, access: {output_access_status:?}, device: '{device_name}'"
        );

        if let Ok(actual_config) = device.default_output_config() {
            log::debug!(
                "[Playback Thread] Device default config: {}Hz {}ch {:?} (using {}Hz {}ch)",
                actual_config.sample_rate(),
                actual_config.channels(),
                actual_config.sample_format(),
                sample_rate,
                channels,
            );
        }

        if is_virtual_output_device_name(&device_name) && !allow_virtual_output {
            log::debug!(
                "[Playback Thread] Output device '{device_name}' appears to be virtual/loopback."
            );
        }

        // Joinable only now that the concrete output device is resolved:
        // cooperate with its coreaudiod IO thread for the feeder deadline.
        let workgroup_membership = super::super::rt_priority::join_device_workgroup(
            Some(device_name.as_str()),
            false,
            "playback feeder",
        );

        let clock = EngineClock::new();
        let kernel = PlaybackKernel::desktop(clock.now());
        Ok(Self {
            #[cfg(feature = "test-util")]
            lab_pcm_probe,
            incident: None,
            pending_output_event,
            message_rx,
            command_rx,
            event_tx,
            recycle_tx,
            host: Some(host),
            output_device,
            allow_virtual_output,
            output_access,
            output_access_status,
            #[cfg(target_os = "macos")]
            backend_exclusive_active,
            #[cfg(target_os = "macos")]
            coreaudio_exclusive_mode,
            device: Some(device),
            device_name,
            coreaudio_device_id,
            workgroup_membership,
            stream: Some(stream),
            config,
            output_format: Some(output_format),
            lab_output: None,
            channels,
            logical_channels: initial_channels,
            frame_size,
            buffer_ms,
            producer,
            state,
            buffer_capacity,
            conversion_buffer,
            clock,
            kernel,
            pending_stop_ack: None,
        })
    }

    fn new_lab(params: PlaybackRuntimeParams) -> Result<Self, String> {
        let PlaybackRuntimeParams {
            message_rx,
            command_rx,
            event_tx,
            sample_rate,
            buffer_ms,
            initial_channels,
            frame_size,
            output_device,
            recycle_tx,
            allow_virtual_output,
            output_access,
            sink_type,
            shared_output_peak_bits,
            shared_clipped_sample_count,
            #[cfg(feature = "test-util")]
            lab_pcm_probe,
        } = params;
        let output_name = sink_type.lab_output_name().expect("lab backend selected");
        if !LAB_SAMPLE_RATES.contains(&sample_rate)
            || initial_channels == 0
            || initial_channels > LAB_MAX_CHANNELS
        {
            return Err("Invalid lab playback format".to_string());
        }
        let invalid_output_device = if sink_type.is_test_file_output() {
            output_device.is_some()
        } else {
            output_device
                .as_deref()
                .is_some_and(|device| device != output_name)
        };
        if invalid_output_device {
            return Err("Lab backend cannot open a physical output device".to_string());
        }
        if output_access.requires_exclusive() {
            return Err("Lab output does not support exclusive device access".to_string());
        }
        let buffer_capacity = playback_buffer_capacity(sample_rate, initial_channels, buffer_ms);
        let (mut producer, consumer) = RingBuffer::<f32>::new(buffer_capacity);
        prefill_silence(&mut producer, buffer_capacity / 2, initial_channels);
        let state = Arc::new(PlaybackState::new_sharing_meters(
            buffer_capacity,
            shared_output_peak_bits,
            shared_clipped_sample_count,
        ));
        let pending_output_event = try_publish_output_event(
            &event_tx,
            output_configuration_event(
                &state,
                initial_channels,
                output_name,
                OutputAccessStatus::Shared,
                None,
            ),
        );
        let now = Instant::now();
        let clock = EngineClock::new();
        let kernel = PlaybackKernel::desktop(clock.now());
        Ok(Self {
            #[cfg(feature = "test-util")]
            lab_pcm_probe,
            incident: None,
            pending_output_event,
            message_rx,
            command_rx,
            event_tx,
            recycle_tx,
            host: None,
            output_device,
            allow_virtual_output,
            output_access,
            output_access_status: OutputAccessStatus::Shared,
            #[cfg(target_os = "macos")]
            backend_exclusive_active: false,
            #[cfg(target_os = "macos")]
            coreaudio_exclusive_mode: CoreAudioExclusiveModeGuard::inactive(),
            device: None,
            device_name: output_name.to_string(),
            coreaudio_device_id: None,
            workgroup_membership: None,
            stream: None,
            config: StreamConfig {
                channels: initial_channels as u16,
                sample_rate,
                buffer_size: initial_buffer_size(OutputAccessStatus::Shared, frame_size),
            },
            output_format: None,
            lab_output: Some(LabOutput {
                consumer,
                scratch: vec![0.0; initial_channels * frame_size.max(1)],
                next_tick: now,
            }),
            channels: initial_channels,
            logical_channels: initial_channels,
            frame_size,
            buffer_ms,
            producer,
            state,
            buffer_capacity,
            conversion_buffer: conversion_buffer_for_ring(buffer_capacity),
            clock,
            kernel,
            pending_stop_ack: None,
        })
    }

    #[inline]
    fn observe_ring(&self) -> RingObservation {
        let stream_inactive = self.stream.is_none() && self.lab_output.is_none();
        RingObservation {
            free_slots: self.producer.slots(),
            buffer_capacity: self.buffer_capacity,
            callback_flush_completed: stream_inactive
                || flush_completed(&self.state, &self.producer, self.buffer_capacity),
            callback_active: !stream_inactive
                && self.state.output_callback_active.load(Ordering::Acquire),
            callback_count: self.state.callback_count.load(Ordering::Relaxed),
            total_callback_samples: self.state.total_callback_samples.load(Ordering::Relaxed),
            stream_error_count: self.state.stream_error_count.load(Ordering::Relaxed),
            underrun_count: self.state.underrun_count.load(Ordering::Relaxed),
            output_generation: self.state.output_generation,
        }
    }

    fn execute_action(
        &mut self,
        action: PlaybackAction,
        timeout_prefix: &str,
        timeout_context: &str,
    ) -> RuntimeDecision {
        match action {
            PlaybackAction::StoreVolumeBits(bits) => {
                self.state.volume.store(bits, Ordering::Relaxed);
                RuntimeDecision::Proceed
            }
            PlaybackAction::StoreMuted(muted) => {
                self.state.muted.store(muted, Ordering::Relaxed);
                RuntimeDecision::Proceed
            }
            PlaybackAction::SetCallbackPaused(paused) => {
                self.state.paused.store(paused, Ordering::Release);
                RuntimeDecision::Proceed
            }
            PlaybackAction::SetStopLatched(latched) => {
                self.state.stop_latched.store(latched, Ordering::Relaxed);
                RuntimeDecision::Proceed
            }
            PlaybackAction::RequestCallbackFlush => {
                request_flush(&self.state);
                let _ = flush_completed(&self.state, &self.producer, self.buffer_capacity);
                RuntimeDecision::Proceed
            }
            PlaybackAction::ResetUnderrunCounter => {
                self.state.underrun_count.store(0, Ordering::Relaxed);
                RuntimeDecision::Proceed
            }
            PlaybackAction::RecyclePendingFrame => RuntimeDecision::Proceed,
            PlaybackAction::SwapAndFoldOutputMeter { epoch, send_event } => {
                let event = snapshot_output_meter(&self.state, epoch);
                if let ThreadEvent::PlaybackOutputMeter { peak_linear, .. } = &event {
                    self.kernel.note_meter_snapshot(*peak_linear);
                }
                if send_event {
                    send_playback_event(&self.event_tx, event, "playback output meter");
                }
                RuntimeDecision::Proceed
            }
            PlaybackAction::EmitStatsSnapshot {
                terminal,
                is_first_callback,
                epoch,
            } => {
                let kind = if terminal { "TERMINAL" } else { "PERIODIC" };
                if self.send_playback_stats_snapshot(kind, epoch) && is_first_callback {
                    let obs = self.observe_ring();
                    let now = self.clock.now();
                    let _ = self.kernel.step(
                        PlaybackInput::StatsSnapshotDelivered {
                            output_generation: obs.output_generation,
                        },
                        obs,
                        now,
                    );
                }
                RuntimeDecision::Proceed
            }
            PlaybackAction::FinalizePendingStopAck { emit_snapshot } => {
                self.finalize_pending_stop_ack(emit_snapshot);
                RuntimeDecision::Proceed
            }
            PlaybackAction::AdoptEpoch { epoch, finalized } => {
                adopt_playback_epoch_on_state(&mut self.kernel, &self.state, epoch, finalized);
                RuntimeDecision::Proceed
            }
            PlaybackAction::EmitDrained => {
                log::info!("[Playback Thread] Ring buffer drained, signaling completion");
                send_playback_event(
                    &self.event_tx,
                    self.kernel.drained_event(),
                    "ring buffer drained",
                );
                RuntimeDecision::Continue
            }
            PlaybackAction::HandleDrainTimeout(disposition) => {
                match disposition {
                    DrainTimeoutDisposition::ReportStalled {
                        fill_percent,
                        timeout_secs,
                    } => {
                        let msg = format!(
                            "{}: ring buffer {}% full after {}s drain timeout \
                             (cpal callbacks not consuming audio). Device: '{}'",
                            timeout_prefix, fill_percent, timeout_secs, self.device_name,
                        );
                        log::error!("[Playback Thread] {msg}");
                        send_playback_event(
                            &self.event_tx,
                            ThreadEvent::ProcessingError(msg),
                            timeout_context,
                        );
                    }
                    DrainTimeoutDisposition::CompleteDrained { drain_percent } => {
                        log::warn!(
                            "[Playback Thread] Drain timeout, buffer mostly empty ({drain_percent}% drained), signaling completion"
                        );
                        send_playback_event(
                            &self.event_tx,
                            self.kernel.drained_event(),
                            "drain timeout completion",
                        );
                    }
                }
                RuntimeDecision::Continue
            }
            PlaybackAction::EmitUnderrun(count) => {
                send_playback_event(
                    &self.event_tx,
                    ThreadEvent::PlaybackUnderrun(count),
                    "playback underrun",
                );
                RuntimeDecision::Proceed
            }
            PlaybackAction::ResolveIncident {
                output_generation,
                callback_count,
            } => {
                if let Some(incident) = self.incident.as_mut().filter(|i| i.is_active()) {
                    incident.resolution = Some(PlaybackIncidentResolution {
                        output_generation,
                        callback_count,
                    });
                    self.publish_output_configuration();
                }
                RuntimeDecision::Proceed
            }
            PlaybackAction::ProbeCoreAudioDeviceIdentity
            | PlaybackAction::TriggerStreamRecovery { .. } => RuntimeDecision::Proceed,
            PlaybackAction::WaitForDrain { millis } => {
                std::thread::sleep(Duration::from_millis(millis));
                RuntimeDecision::Continue
            }
            PlaybackAction::ExitLoop => RuntimeDecision::Break,
        }
    }

    fn drive_kernel(
        &mut self,
        input: PlaybackInput,
        timeout_prefix: &str,
        timeout_context: &str,
    ) -> RuntimeDecision {
        let obs = self.observe_ring();
        let now = self.clock.now();
        let effects = self.kernel.step(input, obs, now);
        let mut decision = RuntimeDecision::Proceed;
        for action in effects {
            match self.execute_action(action, timeout_prefix, timeout_context) {
                RuntimeDecision::Break => return RuntimeDecision::Break,
                RuntimeDecision::Continue => decision = RuntimeDecision::Continue,
                RuntimeDecision::Proceed => {}
            }
        }
        decision
    }

    fn tick_lab_output(&mut self) {
        self.tick_lab_output_at(Instant::now());
    }

    fn tick_lab_output_at(&mut self, now: Instant) {
        let Some(lab) = self.lab_output.as_mut() else {
            return;
        };
        let frames = self.frame_size.max(1);
        let period = Duration::from_secs_f64(frames as f64 / f64::from(self.config.sample_rate));
        let budget = (LAB_MAX_CATCHUP_FRAMES / frames).max(1);
        for _ in 0..budget {
            if now < lab.next_tick {
                break;
            }
            // Preserve phase instead of slowing the simulated sample clock
            // whenever the feeder sleeps longer than one output block.
            lab.next_tick += period;
            self.state
                .output_callback_active
                .store(true, Ordering::Release);
            self.state.callback_count.fetch_add(1, Ordering::Relaxed);
            let count = lab.scratch.len();
            read_ring_buffer(
                &mut lab.consumer,
                &mut lab.scratch,
                count,
                &self.state,
                self.buffer_capacity,
            );
            apply_volume_clamp(
                &mut lab.scratch,
                &self.state,
                self.channels,
                self.config.sample_rate,
            );
            #[cfg(feature = "test-util")]
            if let Some(probe) = &self.lab_pcm_probe {
                probe.observe(&lab.scratch, self.channels, self.state.output_generation);
            }
            self.state
                .output_callback_active
                .store(false, Ordering::Release);
        }
    }

    fn rebuild_lab_output(
        &mut self,
        sample_rate: u32,
        channels: usize,
        ticket: Option<&super::super::HostUpdateTicket>,
    ) -> Result<PlaybackConfiguration, String> {
        if !LAB_SAMPLE_RATES.contains(&sample_rate) || channels == 0 || channels > LAB_MAX_CHANNELS
        {
            return Err("Invalid lab playback format".to_string());
        }
        let buffer_capacity = playback_buffer_capacity(sample_rate, channels, self.buffer_ms);
        let (mut producer, consumer) = RingBuffer::<f32>::new(buffer_capacity);
        prefill_silence(&mut producer, buffer_capacity / 2, channels);
        let state = Arc::new(PlaybackState::new_sharing_meters(
            buffer_capacity,
            Arc::clone(&self.state.output_peak_bits),
            Arc::clone(&self.state.clipped_sample_count),
        ));
        copy_playback_controls(&self.state, &state);
        let scratch = vec![0.0; channels * self.frame_size.max(1)];
        if ticket.is_some_and(|ticket| !ticket.try_complete_execution()) {
            return Err("Playback reconfiguration was cancelled before installation".to_string());
        }
        self.drain_pending_messages();
        self.producer = producer;
        self.state = state;
        self.lab_output = Some(LabOutput {
            consumer,
            scratch,
            next_tick: Instant::now(),
        });
        self.config.channels = channels as u16;
        self.config.sample_rate = sample_rate;
        self.channels = channels;
        self.logical_channels = channels;
        self.buffer_capacity = buffer_capacity;
        self.conversion_buffer = conversion_buffer_for_ring(buffer_capacity);
        let obs = self.observe_ring();
        let now = self.clock.now();
        let _ = self.kernel.step(
            PlaybackInput::StreamRebuilt {
                output_generation: self.state.output_generation,
            },
            obs,
            now,
        );
        self.publish_output_configuration();
        Ok(PlaybackConfiguration {
            output_generation: self.state.output_generation,
            sample_rate,
            channels,
        })
    }

    fn raise_output_incident(&mut self, kind: PlaybackIncidentKind, message: String) {
        let obs = self.observe_ring();
        let now = self.clock.now();
        let _ = self.kernel.step(
            PlaybackInput::IncidentRaised {
                stream_generation: obs.output_generation,
                baseline_callbacks: obs.callback_count,
                baseline_errors: obs.stream_error_count,
            },
            obs,
            now,
        );
        self.incident = Some(PlaybackIncident {
            id: super::super::types::next_playback_identity(),
            stream_generation: self.state.output_generation,
            kind,
            message,
            resolution: None,
        });
        self.publish_output_configuration();
    }

    fn resolve_output_incident_if_healthy(&mut self) {
        let _ = self.drive_kernel(
            PlaybackInput::PollQuiesceAndIncident,
            "Playback stalled",
            "drain timeout error",
        );
    }

    fn publish_output_configuration(&mut self) {
        self.pending_output_event = try_publish_output_event(
            &self.event_tx,
            output_configuration_event(
                &self.state,
                self.logical_channels,
                &self.device_name,
                self.output_access_status,
                self.incident.clone(),
            ),
        );
    }

    fn flush_output_configuration(&mut self) {
        if let Some(event) = self.pending_output_event.take() {
            self.pending_output_event = try_publish_output_event(&self.event_tx, event);
        }
    }

    fn run(&mut self) {
        loop {
            self.flush_output_configuration();
            self.tick_lab_output();
            self.resolve_output_incident_if_healthy();
            if let Ok(command) = self.command_rx.try_recv()
                && self.handle_command(command) == RuntimeDecision::Break
            {
                break;
            }

            // Stop completion never stalls the loop: PollQuiesceAndIncident
            // answers pending_stop_ack once quiesce (ring empty + callback inactive) holds.
            self.resolve_output_incident_if_healthy();

            match self.handle_stream_recovery() {
                RuntimeDecision::Proceed => {}
                RuntimeDecision::Continue => continue,
                RuntimeDecision::Break => break,
            }

            if self.wait_for_flush_drain() == RuntimeDecision::Continue {
                continue;
            }

            self.emit_underrun_milestone();
            self.emit_output_meter();

            self.emit_periodic_diagnostics();

            if self.handle_next_message() == RuntimeDecision::Break {
                break;
            }
        }

        self.log_final_accounting();
        log::debug!("[Playback Thread] Stopped");
    }

    fn handle_command(&mut self, command: PlaybackCommand) -> RuntimeDecision {
        match command {
            PlaybackCommand::SetVolume(vol) => self.drive_kernel(
                PlaybackInput::SetVolume(vol),
                "Playback stalled",
                "drain timeout error",
            ),
            PlaybackCommand::Mute(muted) => self.drive_kernel(
                PlaybackInput::Mute(muted),
                "Playback stalled",
                "drain timeout error",
            ),
            PlaybackCommand::Pause => self.drive_kernel(
                PlaybackInput::Pause,
                "Playback stalled",
                "drain timeout error",
            ),
            PlaybackCommand::PrepareStreamFlush => self.drive_kernel(
                PlaybackInput::PrepareStreamFlush,
                "Playback stalled",
                "drain timeout error",
            ),
            PlaybackCommand::Resume { epoch } => self.drive_kernel(
                PlaybackInput::Resume { epoch },
                "Playback stalled",
                "drain timeout error",
            ),
            PlaybackCommand::UpdateSampleRate(new_sample_rate) => {
                self.handle_sample_rate_update(new_sample_rate)
            }
            PlaybackCommand::UpdateChannels(new_channels) => {
                self.handle_channel_update(new_channels)
            }
            PlaybackCommand::Reconfigure(request) => self.handle_reconfigure_request(request),
            PlaybackCommand::Stop(request) => {
                let _ = self.drive_kernel(
                    PlaybackInput::StopRequested,
                    "Playback stalled",
                    "drain timeout error",
                );
                self.pending_stop_ack = Some(request.reply_tx);
                RuntimeDecision::Proceed
            }
            PlaybackCommand::Shutdown => {
                log::debug!("[Playback Thread] Shutting down");
                self.drive_kernel(
                    PlaybackInput::ShutdownRequested,
                    "Playback stalled",
                    "drain timeout error",
                )
            }
        }
    }

    /// Answer a pending Stop with its terminal record, if any.
    fn finalize_pending_stop_ack(&mut self, emit_snapshot: bool) -> bool {
        self.kernel.has_pending_stop_ack = false;
        let Some(reply_tx) = self.pending_stop_ack.take() else {
            return false;
        };
        if emit_snapshot {
            self.emit_terminal_drain_snapshot();
        }
        let event = snapshot_output_meter(&self.state, self.kernel.meter_epoch);
        let peak = match &event {
            ThreadEvent::PlaybackOutputMeter { peak_linear, .. } => *peak_linear,
            _ => 0.0,
        };
        let ack = self.kernel.take_stop_ack_with_peak(peak);
        reply_tx.send(ack).ok();
        true
    }

    fn handle_reconfigure_request(
        &mut self,
        request: PlaybackReconfigureRequest,
    ) -> RuntimeDecision {
        if !request.ticket.try_begin_execution() {
            request
                .reply_tx
                .send(Err(
                    "Playback reconfiguration was cancelled before execution".to_string(),
                ))
                .ok();
            return RuntimeDecision::Proceed;
        }

        let (decision, result) = self.reconfigure_output(request.requested, &request.ticket);
        request.reply_tx.send(result).ok();
        decision
    }

    fn reconfigure_output(
        &mut self,
        requested: PlaybackConfiguration,
        ticket: &super::super::HostUpdateTicket,
    ) -> (RuntimeDecision, Result<PlaybackConfiguration, String>) {
        if requested.sample_rate == 0 {
            return (
                RuntimeDecision::Proceed,
                Err("Playback sample rate must be non-zero".to_string()),
            );
        }
        if requested.channels == 0 || requested.channels > u16::MAX as usize {
            return (
                RuntimeDecision::Proceed,
                Err(format!(
                    "Playback channel count {} is outside 1..={}",
                    requested.channels,
                    u16::MAX
                )),
            );
        }
        if requested.sample_rate == self.config.sample_rate
            && requested.channels == self.logical_channels
        {
            if !ticket.try_complete_execution() {
                return (
                    RuntimeDecision::Proceed,
                    Err("Playback reconfiguration was cancelled before installation".to_string()),
                );
            }
            return (
                RuntimeDecision::Proceed,
                Ok(PlaybackConfiguration {
                    output_generation: self.state.output_generation,
                    sample_rate: self.config.sample_rate,
                    channels: self.logical_channels,
                }),
            );
        }

        let drained = self.drain_pending_messages();
        log::info!(
            "[Playback Thread] Reconfiguring output: {}Hz/{}ch -> {}Hz/{}ch (drained {} frames)",
            self.config.sample_rate,
            self.logical_channels,
            requested.sample_rate,
            requested.channels,
            drained,
        );
        if self.lab_output.is_some() {
            let actual =
                self.rebuild_lab_output(requested.sample_rate, requested.channels, Some(ticket));
            return (RuntimeDecision::Continue, actual);
        }
        if let Some(stream) = self.stream.as_ref()
            && let Err(error) = stream.pause()
        {
            log::warn!("[Playback Thread] Failed to pause old stream: {error}");
        }
        std::thread::sleep(Duration::from_millis(10));
        self.drain_pending_messages();

        match rebuild_playback_stream(
            self.host.as_ref().expect("CPAL host"),
            RebuildPlaybackParams {
                output_device: self.output_device.as_deref(),
                allow_virtual_output: self.allow_virtual_output,
                sample_rate: requested.sample_rate,
                requested_channels: requested.channels,
                buffer_ms: self.buffer_ms,
                buffer_size: initial_buffer_size(self.output_access_status, self.frame_size),
                event_tx: self.event_tx.clone(),
                old_state: &self.state,
            },
        ) {
            Ok(rebuilt) => {
                let actual = PlaybackConfiguration {
                    output_generation: rebuilt.state.output_generation,
                    sample_rate: rebuilt.config.sample_rate,
                    channels: rebuilt.logical_channels,
                };
                if !ticket.try_complete_execution() {
                    drop(rebuilt);
                    return (
                        RuntimeDecision::Proceed,
                        Err("Playback reconfiguration was cancelled before installation"
                            .to_string()),
                    );
                }
                self.install_recovered_stream(rebuilt);
                (RuntimeDecision::Continue, Ok(actual))
            }
            Err(rebuild_error) => {
                // The processing host has already committed its topology. Do
                // not resume an output stream whose rate/channel contract may
                // now be incompatible; fail loudly and let the manager publish
                // a committed-but-output-failed state.
                let error = format!(
                    "Playback output reconfiguration to {}Hz/{}ch failed after host commit: {rebuild_error}",
                    requested.sample_rate, requested.channels
                );
                send_playback_event(
                    &self.event_tx,
                    ThreadEvent::ProcessingError(error.clone()),
                    "unrecoverable atomic output reconfiguration failure",
                );
                (RuntimeDecision::Break, Err(error))
            }
        }
    }

    fn handle_sample_rate_update(&mut self, new_sample_rate: u32) -> RuntimeDecision {
        if self.lab_output.is_some() {
            if let Err(error) =
                self.rebuild_lab_output(new_sample_rate, self.logical_channels, None)
            {
                send_playback_event(
                    &self.event_tx,
                    ThreadEvent::ProcessingError(error),
                    "lab sample-rate update",
                );
                return RuntimeDecision::Break;
            }
            return RuntimeDecision::Continue;
        }
        log::debug!(
            "[Playback Thread] RECEIVED UpdateSampleRate({}) command, current sample_rate={}",
            new_sample_rate,
            self.config.sample_rate
        );
        if new_sample_rate == self.config.sample_rate {
            log::debug!("[Playback Thread] UpdateSampleRate({new_sample_rate}) - no change needed");
            return RuntimeDecision::Proceed;
        }

        log::info!(
            "[Playback Thread] Updating sample rate: {} -> {}",
            self.config.sample_rate,
            new_sample_rate
        );

        let mut drained_count = self.drain_pending_messages();
        if drained_count > 0 {
            log::debug!(
                "[Playback Thread] Drained {drained_count} stale frames during sample rate update"
            );
        }

        let mut new_config = StreamConfig {
            channels: self.config.channels,
            sample_rate: new_sample_rate,
            buffer_size: self.config.buffer_size,
        };

        drained_count += self.drain_pending_messages();

        if let Some(stream) = self.stream.as_ref()
            && let Err(e) = stream.pause()
        {
            log::warn!("[Playback Thread] Failed to pause old stream: {e}");
        }
        std::thread::sleep(Duration::from_millis(10));
        drained_count += self.drain_pending_messages();

        let (new_format, new_hw_ch) =
            choose_output_format(self.device.as_ref().expect("CPAL device"), &new_config);
        let mut new_channels = self.channels;
        if new_hw_ch != new_config.channels {
            log::warn!(
                "[Playback Thread] Adjusting rebuild channels from {} to {}",
                new_config.channels,
                new_hw_ch
            );
            new_config.channels = new_hw_ch;
            new_channels = new_hw_ch as usize;
        }

        let new_buffer_capacity =
            playback_buffer_capacity(new_sample_rate, new_channels, self.buffer_ms);
        let (new_producer, new_consumer) = RingBuffer::<f32>::new(new_buffer_capacity);
        let new_state = Arc::new(PlaybackState::new_sharing_meters(
            new_buffer_capacity,
            Arc::clone(&self.state.output_peak_bits),
            Arc::clone(&self.state.clipped_sample_count),
        ));
        copy_playback_controls(&self.state, &new_state);

        log::info!(
            "[Playback Thread] Building new stream with sample rate: {new_sample_rate}Hz, {new_channels}ch, format: {new_format:?} (drained {drained_count} frames)"
        );

        match build_output_stream(
            self.device.as_ref().expect("CPAL device"),
            &new_config,
            Arc::clone(&new_state),
            self.event_tx.clone(),
            new_consumer,
            new_format,
        ) {
            Ok(new_stream) => {
                if let Err(e) = new_stream.play() {
                    log::error!("[Playback Thread] Failed to start new stream: {e}");
                    return self.resume_previous_stream_after_start_failure(
                        format!(
                            "Playback stream start failed for {new_sample_rate} sample rate: {e}"
                        ),
                        "sample-rate stream start failure",
                        "sample-rate stream start fallback",
                    );
                }
                self.install_rebuilt_parts(
                    new_stream,
                    new_config,
                    new_state,
                    new_channels,
                    new_producer,
                    new_buffer_capacity,
                    new_format,
                );
                self.publish_output_configuration();
                self.drain_pending_messages();
                log::info!(
                    "[Playback Thread] STREAM REBUILT successfully with {}Hz {}ch",
                    new_sample_rate,
                    self.channels
                );
            }
            Err(e) => {
                log::error!(
                    "[Playback Thread] Failed to build stream for sample rate {new_sample_rate}: {e}"
                );
                if let Some(stream) = self.stream.as_ref()
                    && let Err(resume_err) = stream.play()
                {
                    log::error!("[Playback Thread] Failed to resume old stream: {resume_err}");
                }
                send_playback_event(
                    &self.event_tx,
                    ThreadEvent::ProcessingError(format!(
                        "Playback stream rebuild failed for sample rate {new_sample_rate}: {e}"
                    )),
                    "sample-rate rebuild failure",
                );
            }
        }
        RuntimeDecision::Proceed
    }

    fn handle_channel_update(&mut self, mut new_channels: usize) -> RuntimeDecision {
        if self.lab_output.is_some() {
            if let Err(error) = self.rebuild_lab_output(self.config.sample_rate, new_channels, None)
            {
                send_playback_event(
                    &self.event_tx,
                    ThreadEvent::ProcessingError(error),
                    "lab channel update",
                );
                return RuntimeDecision::Break;
            }
            return RuntimeDecision::Continue;
        }
        let logical_channels = new_channels;
        log::debug!(
            "[Playback Thread] RECEIVED UpdateChannels({}) command, current channels={}",
            new_channels,
            self.logical_channels
        );
        if new_channels == self.logical_channels {
            log::debug!(
                "[Playback Thread] UpdateChannels({}) - no change needed (already at {} channels)",
                new_channels,
                self.logical_channels
            );
            return RuntimeDecision::Proceed;
        }

        log::info!(
            "[Playback Thread] Updating channel count: {} -> {}",
            self.logical_channels,
            new_channels
        );

        let probe_config = StreamConfig {
            channels: new_channels as u16,
            sample_rate: self.config.sample_rate,
            buffer_size: self.config.buffer_size,
        };
        let (new_format, new_hw_ch) =
            choose_output_format(self.device.as_ref().expect("CPAL device"), &probe_config);
        if new_hw_ch as usize != new_channels {
            log::info!(
                "[Playback Thread] Device adjusts requested {new_channels}ch to {new_hw_ch}ch"
            );
            new_channels = new_hw_ch as usize;
        }

        if new_channels == self.channels {
            log::info!(
                "[Playback Thread] Device adjusted channels back to {} (same as current), \
                 skipping rebuild. Processing chain output will be converted in the frame receive path.",
                self.channels
            );
            self.logical_channels = logical_channels;
            self.publish_output_configuration();
            return RuntimeDecision::Proceed;
        }

        log::trace!(
            "[Playback Thread] UpdateChannels: Draining pending frames with old channel count"
        );
        let mut drained_count = self.drain_pending_messages();

        let mut new_config = StreamConfig {
            channels: new_channels as u16,
            sample_rate: self.config.sample_rate,
            buffer_size: self.config.buffer_size,
        };
        new_config.channels = new_hw_ch;

        let new_buffer_capacity =
            playback_buffer_capacity(self.config.sample_rate, new_channels, self.buffer_ms);
        let (new_producer, new_consumer) = RingBuffer::<f32>::new(new_buffer_capacity);
        let new_state = Arc::new(PlaybackState::new_sharing_meters(
            new_buffer_capacity,
            Arc::clone(&self.state.output_peak_bits),
            Arc::clone(&self.state.clipped_sample_count),
        ));
        copy_playback_controls(&self.state, &new_state);

        drained_count += self.drain_pending_messages();

        if let Some(stream) = self.stream.as_ref()
            && let Err(e) = stream.pause()
        {
            log::warn!("[Playback Thread] Failed to pause old stream: {e}");
        }
        std::thread::sleep(Duration::from_millis(10));
        drained_count += self.drain_pending_messages();

        log::info!(
            "[Playback Thread] Building new stream with config: {}ch, {}Hz, format: {:?} (drained {} frames)",
            new_config.channels,
            new_config.sample_rate,
            new_format,
            drained_count
        );

        match build_output_stream(
            self.device.as_ref().expect("CPAL device"),
            &new_config,
            Arc::clone(&new_state),
            self.event_tx.clone(),
            new_consumer,
            new_format,
        ) {
            Ok(new_stream) => {
                log::info!("[Playback Thread] Stream built, starting playback...");
                if let Err(e) = new_stream.play() {
                    log::error!("[Playback Thread] Failed to start new stream: {e}");
                    self.resume_previous_stream_after_start_failure(
                        format!("Playback stream start failed for {new_channels} channels: {e}"),
                        "channel stream start failure",
                        "channel stream start fallback",
                    )
                } else {
                    self.install_rebuilt_parts(
                        new_stream,
                        new_config,
                        new_state,
                        new_channels,
                        new_producer,
                        new_buffer_capacity,
                        new_format,
                    );
                    self.publish_output_configuration();
                    self.logical_channels = logical_channels;

                    let final_drained = self.drain_pending_messages();
                    if final_drained > 0 {
                        log::debug!(
                            "[Playback Thread] Drained {final_drained} additional frames after stream rebuild"
                        );
                    }

                    log::warn!(
                        "[Playback Thread] STREAM REBUILT successfully with {} channels",
                        self.channels
                    );
                    RuntimeDecision::Proceed
                }
            }
            Err(e) => {
                log::error!(
                    "[Playback Thread] Failed to build stream for {new_channels} channels: {e}"
                );
                let resume_result = self
                    .stream
                    .as_ref()
                    .ok_or_else(|| "no previous stream to resume".to_string())
                    .and_then(|stream| stream.play().map_err(|err| err.to_string()));
                if let Err(resume_err) = resume_result {
                    log::error!(
                        "[Playback Thread] Failed to resume old stream after rebuild failure: {resume_err}. \
                         Playback is dead, exiting playback loop."
                    );
                    send_playback_event(
                        &self.event_tx,
                        ThreadEvent::ProcessingError(format!(
                            "Playback stream unrecoverable: rebuild failed ({e}) \
                             and old stream failed to resume ({resume_err})"
                        )),
                        "unrecoverable channel rebuild failure",
                    );
                    return RuntimeDecision::Break;
                }

                log::warn!(
                    "[Playback Thread] Falling back to old stream ({} channels) after rebuild failure",
                    self.channels
                );
                self.raise_output_incident(PlaybackIncidentKind::ConfigurationFallback, format!(
                    "Playback stream rebuild failed for {new_channels} channels, falling back to previous configuration"
                ));
                RuntimeDecision::Proceed
            }
        }
    }

    fn wait_for_flush_drain(&mut self) -> RuntimeDecision {
        self.drive_kernel(
            PlaybackInput::CheckWaitingForFlushDrain,
            "Playback stalled",
            "drain timeout error",
        )
    }

    /// Probe the current hardware nominal sample rate of the configured output
    /// device, returning `None` if unavailable.
    fn probe_device_nominal_sample_rate(&self) -> Option<u32> {
        let host = self.host.as_ref()?;
        let device = select_playback_device(
            host,
            self.output_device.as_deref(),
            self.allow_virtual_output,
        )
        .ok();
        let device_ref = device.as_ref().or(self.device.as_ref())?;
        let rate = device_ref.default_output_config().ok()?.sample_rate();
        (rate > 0).then_some(rate)
    }

    /// Park local stream recovery and notify the manager that the output DAC
    /// changed sample rate externally so the pipeline can reconfigure cleanly
    /// with resampling instead of forcing the DAC back to the old sample rate.
    fn park_for_external_hardware_rate_change(&mut self, new_sample_rate: u32) -> RuntimeDecision {
        let drained_count = self.drain_pending_messages();
        if let Some(stream) = self.stream.take() {
            if let Err(e) = stream.pause() {
                log::debug!(
                    "[Playback Thread] Failed to pause invalidated stream during rate change: {e}"
                );
            }
            drop(stream);
        }
        self.kernel.last_stream_error_count = self.state.stream_error_count.load(Ordering::Acquire);
        if self.kernel.pending_hardware_rate_change != Some(new_sample_rate) {
            self.kernel.pending_hardware_rate_change = Some(new_sample_rate);
            log::info!(
                "[Playback Thread] Output device '{}' sample rate changed externally ({}Hz -> {}Hz); requesting pipeline reconfiguration (drained {} queued frames)",
                self.device_name,
                self.config.sample_rate,
                new_sample_rate,
                drained_count
            );
            send_playback_event(
                &self.event_tx,
                ThreadEvent::HardwareSampleRateChanged(new_sample_rate),
                "hardware sample rate changed",
            );
        }
        RuntimeDecision::Continue
    }

    /// Emit warning telemetry for a non-rate-change stream error recorded by the
    /// cpal error callback. Runs on the runtime thread, never on the driver thread.
    fn emit_stream_error_warning(&self, snapshot: StreamErrorSnapshot) {
        static EVENT_GATE: AtomicU64 = AtomicU64::new(0);
        crate::rate_limited_log!(
            warn,
            5,
            "[Playback Thread] Stream error: {} ({} total, {} dropped)",
            snapshot.code,
            snapshot.total,
            snapshot.dropped
        );
        if crate::rate_limit::allow(&EVENT_GATE, 5_000_000_000) {
            send_playback_event(
                &self.event_tx,
                ThreadEvent::ProcessingWarning(format!(
                    "Stream error: {} ({} total, {} dropped)",
                    snapshot.code, snapshot.total, snapshot.dropped
                )),
                "stream error",
            );
        }
    }

    fn handle_stream_recovery(&mut self) -> RuntimeDecision {
        if self.state.realtime_denied.swap(false, Ordering::AcqRel) {
            log::warn!(
                "[Playback Thread] Audio backend refused real-time scheduling; playback continues with default priority"
            );
        }
        let stream_error = take_stream_error(&self.state);
        if self.lab_output.is_some() {
            if let Some(snapshot) = stream_error {
                self.emit_stream_error_warning(snapshot);
            }
            return RuntimeDecision::Proceed;
        }
        if let Some(snapshot) = stream_error {
            if matches!(
                snapshot.code,
                StreamErrorCode::StreamInvalidated | StreamErrorCode::DeviceChanged
            ) && let Some(new_rate) = detect_external_hardware_rate_change(
                self.config.sample_rate,
                self.probe_device_nominal_sample_rate(),
                Some(snapshot.code),
            ) {
                return self.park_for_external_hardware_rate_change(new_rate);
            }
            self.emit_stream_error_warning(snapshot);
        }
        let obs = self.observe_ring();
        let now = self.clock.now();
        let mut effects = self.kernel.step(
            PlaybackInput::PollStreamRecovery {
                enabled: true,
                can_probe_coreaudio_identity: true,
            },
            obs,
            now,
        );

        let mut device_change_reason: Option<String> = None;
        if effects.contains(&PlaybackAction::ProbeCoreAudioDeviceIdentity) {
            device_change_reason = self.coreaudio_identity_recovery_reason();
            let follow_up = if device_change_reason.is_some() {
                PlaybackInput::CoreAudioDeviceChanged
            } else {
                PlaybackInput::CoreAudioDeviceUnchanged
            };
            effects = self.kernel.step(follow_up, obs, now);
        }

        let Some((trigger, throttled)) = effects.iter().find_map(|action| match action {
            PlaybackAction::TriggerStreamRecovery { trigger, throttled } => {
                Some((*trigger, *throttled))
            }
            _ => None,
        }) else {
            return RuntimeDecision::Proceed;
        };

        if throttled {
            std::thread::sleep(Duration::from_millis(10));
            return RuntimeDecision::Continue;
        }

        // Before rebuilding at `self.config.sample_rate`, re-check whether the
        // output device's nominal sample rate changed externally so we never
        // fight the DAC back to the stale sample rate.
        if let Some(new_rate) = detect_external_hardware_rate_change(
            self.config.sample_rate,
            self.probe_device_nominal_sample_rate(),
            None,
        ) {
            return self.park_for_external_hardware_rate_change(new_rate);
        }

        let kind = trigger.incident_kind();
        let reason = match trigger {
            RecoveryTrigger::StreamError { total_errors } => {
                format!("stream error reported by CoreAudio ({total_errors} total)")
            }
            RecoveryTrigger::CallbacksStalled { frames_written } => {
                format!("callbacks stalled after {frames_written} frames played")
            }
            RecoveryTrigger::DeviceIdentityChanged => device_change_reason.unwrap_or_else(|| {
                format!("CoreAudio device id changed for '{}'", self.device_name)
            }),
        };

        let drained_count = self.drain_pending_messages();
        let warning = format!(
            "Audio device '{}' needs playback stream recovery: {}",
            self.device_name, reason
        );
        log::warn!("[Playback Thread] {warning} (drained {drained_count} queued frames)");
        self.raise_output_incident(kind, warning);

        if let Some(stream) = self.stream.as_ref()
            && let Err(e) = stream.pause()
        {
            log::warn!("[Playback Thread] Failed to pause stream before recovery: {e}");
        }

        #[cfg(target_os = "macos")]
        if self.output_access.prefers_exclusive() && !self.backend_exclusive_active {
            match self
                .coreaudio_exclusive_mode
                .activate_for_device(&self.device_name, self.output_access)
            {
                Ok(status) => {
                    self.output_access_status = status;
                    self.publish_output_configuration();
                }
                Err(e) => {
                    log::error!("[Playback Thread] {e}");
                    send_playback_event(
                        &self.event_tx,
                        ThreadEvent::ProcessingError(e),
                        "exclusive recovery failure",
                    );
                    return RuntimeDecision::Break;
                }
            }
        }

        match rebuild_playback_stream(
            self.host.as_ref().expect("CPAL host"),
            RebuildPlaybackParams {
                output_device: self.output_device.as_deref(),
                allow_virtual_output: self.allow_virtual_output,
                sample_rate: self.config.sample_rate,
                requested_channels: self.logical_channels,
                buffer_ms: self.buffer_ms,
                buffer_size: initial_buffer_size(self.output_access_status, self.frame_size),
                event_tx: self.event_tx.clone(),
                old_state: &self.state,
            },
        ) {
            Ok(rebuilt) => {
                self.install_recovered_stream(rebuilt);
                RuntimeDecision::Continue
            }
            Err(e) => {
                let msg = format!(
                    "Playback stream recovery failed for '{}': {}",
                    self.device_name, e
                );
                log::error!("[Playback Thread] {msg}");
                self.raise_output_incident(PlaybackIncidentKind::RebuildFailed, msg);
                if let Some(stream) = self.stream.as_ref()
                    && let Err(resume_err) = stream.play()
                {
                    log::warn!(
                        "[Playback Thread] Failed to resume previous stream after recovery failure: {resume_err}"
                    );
                }
                self.kernel.note_recovery_failed(self.clock.now());
                std::thread::sleep(Duration::from_millis(250));
                RuntimeDecision::Continue
            }
        }
    }

    fn coreaudio_identity_recovery_reason(&mut self) -> Option<String> {
        let current_device_id = coreaudio_output_device_id(&self.device_name);
        if current_device_id.is_some() && current_device_id != self.coreaudio_device_id {
            let previous_device_id = self.coreaudio_device_id;
            self.coreaudio_device_id = current_device_id;
            Some(format!(
                "CoreAudio device id changed for '{}' ({:?} -> {:?})",
                self.device_name, previous_device_id, current_device_id
            ))
        } else {
            None
        }
    }

    fn install_recovered_stream(&mut self, rebuilt: RebuiltPlaybackStream) {
        log::info!(
            "[Playback Thread] Recovered playback stream: device='{}', {}Hz, {}ch, format={:?}",
            rebuilt.device_name,
            rebuilt.config.sample_rate,
            rebuilt.channels,
            rebuilt.output_format
        );

        self.device = Some(rebuilt.device);
        self.device_name = rebuilt.device_name;
        // Re-join against the recovered device: leave the old workgroup
        // first, since joining a second non-nesting workgroup fails.
        self.workgroup_membership = None;
        self.workgroup_membership = super::super::rt_priority::join_device_workgroup(
            Some(self.device_name.as_str()),
            false,
            "playback feeder (recovered)",
        );
        self.stream = Some(rebuilt.stream);
        self.producer = rebuilt.producer;
        self.state = rebuilt.state;
        self.config = rebuilt.config;
        self.output_format = Some(rebuilt.output_format);
        self.channels = rebuilt.channels;
        self.logical_channels = rebuilt.logical_channels;
        self.buffer_capacity = rebuilt.buffer_capacity;
        self.conversion_buffer = conversion_buffer_for_ring(self.buffer_capacity);
        self.coreaudio_device_id = coreaudio_output_device_id(&self.device_name);
        let obs = self.observe_ring();
        let now = self.clock.now();
        let _ = self.kernel.step(
            PlaybackInput::StreamRebuilt {
                output_generation: self.state.output_generation,
            },
            obs,
            now,
        );

        self.publish_output_configuration();
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "installs all pieces of a rebuilt output stream"
    )]
    fn install_rebuilt_parts(
        &mut self,
        stream: Stream,
        config: StreamConfig,
        state: Arc<PlaybackState>,
        channels: usize,
        producer: Producer<f32>,
        buffer_capacity: usize,
        output_format: SampleFormat,
    ) {
        self.stream = Some(stream);
        self.config = config;
        self.state = state;
        self.channels = channels;
        self.producer = producer;
        self.buffer_capacity = buffer_capacity;
        self.output_format = Some(output_format);
        self.conversion_buffer = conversion_buffer_for_ring(buffer_capacity);
    }

    fn resume_previous_stream_after_start_failure(
        &mut self,
        start_failure: String,
        unrecoverable_context: &str,
        fallback_context: &str,
    ) -> RuntimeDecision {
        let resume_result = self
            .stream
            .as_ref()
            .ok_or_else(|| "no previous stream to resume".to_string())
            .and_then(|stream| stream.play().map_err(|err| err.to_string()));
        match resume_result {
            Ok(()) => {
                log::warn!(
                    "[Playback Thread] {start_failure}, resumed previous stream configuration"
                );
                self.raise_output_incident(
                    PlaybackIncidentKind::ConfigurationFallback,
                    format!(
                        "{fallback_context}: {start_failure}; resumed previous playback stream"
                    ),
                );
                RuntimeDecision::Proceed
            }
            Err(resume_err) => {
                log::error!(
                    "[Playback Thread] Failed to resume old stream after start failure: {resume_err}"
                );
                send_playback_event(
                    &self.event_tx,
                    ThreadEvent::ProcessingError(format!(
                        "{start_failure}; previous playback stream also failed to resume: {resume_err}"
                    )),
                    unrecoverable_context,
                );
                RuntimeDecision::Break
            }
        }
    }

    fn emit_underrun_milestone(&mut self) {
        let _ = self.drive_kernel(
            PlaybackInput::PollUnderruns,
            "Playback stalled",
            "drain timeout error",
        );
    }

    fn emit_output_meter(&mut self) {
        let _ = self.drive_kernel(
            PlaybackInput::PollOutputMeter,
            "Playback stalled",
            "drain timeout error",
        );
    }

    fn send_output_meter_snapshot(&mut self) {
        let event = snapshot_output_meter(&self.state, self.kernel.meter_epoch);
        if let ThreadEvent::PlaybackOutputMeter { peak_linear, .. } = &event {
            self.kernel.note_meter_snapshot(*peak_linear);
        }
        send_playback_event(&self.event_tx, event, "playback output meter");
    }

    fn emit_terminal_drain_snapshot(&mut self) {
        self.send_playback_stats_snapshot("TERMINAL", self.kernel.meter_epoch);
        self.send_output_meter_snapshot();
        let now = self.clock.now();
        self.kernel.last_diagnostic_log = now;
        self.kernel.last_meter_report = now;
    }

    fn emit_periodic_diagnostics(&mut self) {
        let _ = self.drive_kernel(
            PlaybackInput::PollDiagnostics,
            "Playback stalled",
            "drain timeout error",
        );
    }

    /// Send one playback statistics snapshot with current counters.
    fn send_playback_stats_snapshot(&self, report_kind: &str, epoch: u64) -> bool {
        let now = self.clock.now();
        let elapsed = now
            .saturating_duration_since(self.kernel.stream_start_time)
            .as_secs_f64();
        let total_cb = self.state.callback_count.load(Ordering::Relaxed);
        let total_cb_samples = self.state.total_callback_samples.load(Ordering::Relaxed);
        let effective_hz = if elapsed > 0.0 && self.channels > 0 {
            (total_cb_samples as f64 / self.channels as f64 / elapsed) as u64
        } else {
            0
        };
        let fill = {
            let slots = self.producer.slots();
            ((self.buffer_capacity - slots) * 100)
                .checked_div(self.buffer_capacity)
                .unwrap_or(0)
        };
        log::debug!(
            "[Playback Thread] {}: callbacks={}, effective={}Hz (expected {}Hz), \
             buffer_fill={}%, blocked={}, dropped={}, received={}, format={:?}",
            report_kind,
            total_cb,
            effective_hz,
            self.config.sample_rate,
            fill,
            self.kernel.accounting.frames_blocked,
            self.kernel.accounting.frames_dropped,
            self.kernel.accounting.frames_received,
            self.output_format,
        );
        self.event_tx
            .try_send(ThreadEvent::PlaybackStats {
                output_generation: self.state.output_generation,
                callback_count: total_cb,
                buffer_fill_percent: fill as u64,
                stream_error_count: self.state.stream_error_count.load(Ordering::Relaxed),
                frames_received: self.kernel.accounting.frames_received,
                frames_written: self.kernel.accounting.frames_written,
                frames_dropped: self.kernel.accounting.frames_dropped,
                effective_sample_rate: effective_hz,
                epoch,
            })
            .is_ok()
    }

    fn handle_next_message(&mut self) -> RuntimeDecision {
        match self.message_rx.try_recv() {
            Ok(ProcessingMessage::Frame(frame)) => self.handle_frame(frame),
            Ok(ProcessingMessage::EndOfStream) => self.handle_end_of_stream(),
            Ok(ProcessingMessage::Flush) => self.handle_flush(),
            Err(crossbeam::channel::TryRecvError::Empty) => self.handle_empty_queue(),
            Err(crossbeam::channel::TryRecvError::Disconnected) => self.handle_disconnected_queue(),
        }
    }

    fn handle_frame(&mut self, frame: super::super::AudioFrame) -> RuntimeDecision {
        let required = required_frame_ring_space(
            frame.num_frames,
            frame.num_channels,
            frame.data.len(),
            self.channels,
            self.buffer_capacity,
        );
        let mut counted_block = false;
        loop {
            if self.kernel.drops_frames() {
                let _ = self.drive_kernel(
                    PlaybackInput::FrameDroppedOnFlush,
                    "Playback stalled",
                    "drain timeout error",
                );
                recycle_frame_data(&self.recycle_tx, frame.data, "flush drop");
                return RuntimeDecision::Continue;
            }
            if self.kernel.flush_mode == FlushMode::WaitingForDrain
                && flush_completed(&self.state, &self.producer, self.buffer_capacity)
            {
                self.kernel.callback_flushed();
            }
            let ring_blocked = required <= self.buffer_capacity && self.producer.slots() < required;
            if !self.kernel.paused
                && self.kernel.pending_hardware_rate_change.is_none()
                && self.kernel.flush_mode != FlushMode::WaitingForDrain
                && !ring_blocked
            {
                break;
            }
            self.tick_lab_output();
            if ring_blocked && !counted_block {
                let _ = self.drive_kernel(
                    PlaybackInput::FrameBlockedOnce,
                    "Playback stalled",
                    "drain timeout error",
                );
                counted_block = true;
            }
            if let Ok(command) = self.command_rx.try_recv()
                && self.handle_command(command) == RuntimeDecision::Break
            {
                recycle_frame_data(&self.recycle_tx, frame.data, "shutdown frame drop");
                return RuntimeDecision::Break;
            }
            if (ring_blocked || self.kernel.paused)
                && self.handle_stream_recovery() == RuntimeDecision::Break
            {
                recycle_frame_data(&self.recycle_tx, frame.data, "recovery break frame drop");
                return RuntimeDecision::Break;
            }
            std::thread::sleep(Duration::from_millis(SPIN_MS_RINGBUFFER));
        }

        match write_frame_to_ring(
            &mut self.producer,
            &self.recycle_tx,
            &mut self.conversion_buffer,
            self.channels,
            frame,
        ) {
            FrameWriteOutcome::Written { samples } => {
                let _ = self.drive_kernel(
                    PlaybackInput::FrameWritten { samples },
                    "Playback stalled",
                    "drain timeout error",
                );
            }
            FrameWriteOutcome::Dropped => {
                let _ = self.drive_kernel(
                    PlaybackInput::FrameDroppedOnWrite,
                    "Playback stalled",
                    "drain timeout error",
                );
            }
            FrameWriteOutcome::ConversionBufferTooSmall => {
                let _ = self.drive_kernel(
                    PlaybackInput::FrameDroppedOnWrite,
                    "Playback stalled",
                    "drain timeout error",
                );
                static EVENT_GATE: AtomicU64 = AtomicU64::new(0);
                if crate::rate_limit::allow(&EVENT_GATE, 5_000_000_000) {
                    send_playback_event(
                        &self.event_tx,
                        ThreadEvent::ProcessingError(
                            "Playback conversion buffer invariant failed".to_string(),
                        ),
                        "conversion buffer invariant",
                    );
                }
            }
        }

        RuntimeDecision::Continue
    }

    fn handle_end_of_stream(&mut self) -> RuntimeDecision {
        log::debug!("[Playback Thread] End of stream - starting drain");
        let _ = self.drive_kernel(
            PlaybackInput::MessageEndOfStream,
            "Playback stalled",
            "drain timeout error",
        );
        RuntimeDecision::Continue
    }

    fn handle_flush(&mut self) -> RuntimeDecision {
        let _ = self.drive_kernel(
            PlaybackInput::MessageFlush,
            "Playback stalled",
            "drain timeout error",
        );
        RuntimeDecision::Continue
    }

    fn handle_empty_queue(&mut self) -> RuntimeDecision {
        if self.kernel.paused || !self.kernel.end_of_stream {
            crossbeam::channel::select! {
                recv(self.command_rx) -> res => {
                    return match res {
                        Ok(command) => self.handle_command(command),
                        Err(_) => RuntimeDecision::Break,
                    };
                }
                recv(self.message_rx) -> res => {
                    return match res {
                        Ok(ProcessingMessage::Frame(frame)) => self.handle_frame(frame),
                        Ok(ProcessingMessage::EndOfStream) => self.handle_end_of_stream(),
                        Ok(ProcessingMessage::Flush) => self.handle_flush(),
                        Err(_) => self.handle_disconnected_queue(),
                    };
                }
                default(Duration::from_millis(50)) => {
                    return RuntimeDecision::Continue;
                }
            }
        }

        self.drive_kernel(
            PlaybackInput::CheckEmptyQueueDrain,
            "Playback stalled",
            "drain timeout error",
        )
    }

    fn handle_disconnected_queue(&mut self) -> RuntimeDecision {
        if self.kernel.end_of_stream {
            log::debug!(
                "[Playback Thread] Queue disconnected during drain, waiting for ring buffer"
            );
            loop {
                self.tick_lab_output();
                if self.drive_kernel(
                    PlaybackInput::CheckDisconnectedQueueDrain,
                    "Playback stalled after disconnect",
                    "post-disconnect drain timeout error",
                ) == RuntimeDecision::Break
                {
                    break;
                }
            }
        } else {
            log::debug!("[Playback Thread] Queue disconnected");
        }
        RuntimeDecision::Break
    }

    fn drain_pending_messages(&mut self) -> usize {
        let mut drained = 0;
        let mut swallowed_flushes = 0u64;
        while let Ok(message) = self.message_rx.try_recv() {
            match message {
                ProcessingMessage::Frame(frame) => {
                    recycle_frame_data(&self.recycle_tx, frame.data, "rebuild stale frame");
                }
                ProcessingMessage::Flush => {
                    swallowed_flushes += 1;
                    self.kernel.note_swallowed_flush();
                }
                ProcessingMessage::EndOfStream => {
                    self.kernel.note_swallowed_eos(self.clock.now());
                }
            }
            drained += 1;
        }
        if swallowed_flushes > 0 {
            log::debug!(
                "[Playback Thread] Rebuild swallowed {swallowed_flushes} stream Flush(es); counted, armed drains invalidated"
            );
        }
        drained
    }

    fn log_final_accounting(&self) {
        let elapsed = self
            .clock
            .now()
            .saturating_duration_since(self.kernel.stream_start_time);
        let elapsed_secs = elapsed.as_secs_f64();
        let total_samples = self.state.total_callback_samples.load(Ordering::Relaxed);
        let total_callbacks = self.state.callback_count.load(Ordering::Relaxed);
        let total_frames = if self.channels > 0 {
            total_samples / self.channels as u64
        } else {
            0
        };
        let effective_rate = if elapsed_secs > 0.0 {
            (total_frames as f64 / elapsed_secs) as u64
        } else {
            0
        };
        let sample_rate = self.config.sample_rate;
        let audio_duration = if sample_rate > 0 {
            total_frames as f64 / f64::from(sample_rate)
        } else {
            0.0
        };
        let avg_samples_per_callback = total_samples.checked_div(total_callbacks).unwrap_or(0);
        log::info!(
            "[Playback Thread] CALLBACK RATE: {} callbacks, {} total samples ({} frames) in {:.3}s = {} effective Hz (expected {}Hz), audio_duration={:.3}s, avg_samples/callback={}, channels={}",
            total_callbacks,
            total_samples,
            total_frames,
            elapsed_secs,
            effective_rate,
            sample_rate,
            audio_duration,
            avg_samples_per_callback,
            self.channels,
        );

        let written_audio = if self.channels > 0 && sample_rate > 0 {
            self.kernel.accounting.total_samples_written as f64
                / (self.channels as f64 * f64::from(sample_rate))
        } else {
            0.0
        };
        log::info!(
            "[Playback Thread] FRAME ACCOUNTING: received={}, written={}, dropped={}, blocked={}, written_samples={}, written_audio={:.3}s",
            self.kernel.accounting.frames_received,
            self.kernel.accounting.frames_written,
            self.kernel.accounting.frames_dropped,
            self.kernel.accounting.frames_blocked,
            self.kernel.accounting.total_samples_written,
            written_audio,
        );
    }
}

fn set_realtime_priority(sample_rate: u32, frame_size: usize) {
    let _ = (sample_rate, frame_size);
    // CPAL owns the hardware callback and its hard realtime scheduling. The
    // producer still has an audio deadline, so give it the same soft realtime
    // QoS as processing without claiming THREAD_TIME_CONSTRAINT_POLICY.
    #[cfg(target_os = "macos")]
    {
        match super::super::rt_priority::set_realtime_priority(
            super::super::rt_priority::RtPriority::Processing,
            None,
        ) {
            Ok(true) => log::info!("[Playback Thread] Audio-work priority set successfully"),
            Ok(false) => {
                log::debug!("[Playback Thread] Audio-work priority unavailable on platform");
            }
            Err(error) => {
                log::warn!("[Playback Thread] Failed to set audio-work priority: {error}");
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    log::debug!("[Playback Thread] Backend callback owns scheduling; feeder priority unchanged");
}

fn sanitize_output_device(output_device: Option<String>) -> Option<String> {
    output_device.map(|device| {
        if crate::devices::is_asio_device(&device) {
            crate::devices::strip_asio_prefix(&device).to_string()
        } else {
            device
        }
    })
}

fn conversion_buffer_for_ring(buffer_capacity: usize) -> Vec<f32> {
    Vec::with_capacity(buffer_capacity)
}

pub(super) fn required_frame_ring_space(
    num_frames: usize,
    input_channels: usize,
    data_len: usize,
    output_channels: usize,
    buffer_capacity: usize,
) -> usize {
    if input_channels == output_channels {
        data_len
    } else {
        num_frames.saturating_mul(output_channels)
    }
    .min(buffer_capacity)
}

fn output_configuration_event(
    state: &PlaybackState,
    channels: usize,
    device: &str,
    access: OutputAccessStatus,
    incident: Option<PlaybackIncident>,
) -> ThreadEvent {
    ThreadEvent::PlaybackOutputChanged {
        incident,
        generation: state.output_generation,
        channels,
        device: Some(device.to_owned()),
        access,
    }
}

/// Classify whether an output stream invalidation or recovery event reflects an
/// external hardware sample-rate change (e.g. a DAC switched from 44.1 kHz to
/// 96 kHz in Audio MIDI Setup or hardware).
///
/// Returns `Some(new_rate)` only when the observed hardware nominal sample rate
/// is non-zero and differs from `configured_sample_rate`.
pub(super) fn detect_external_hardware_rate_change(
    configured_sample_rate: u32,
    observed_hardware_rate: Option<u32>,
    error_code: Option<StreamErrorCode>,
) -> Option<u32> {
    let hw_rate = observed_hardware_rate?;
    if hw_rate == 0 || hw_rate == configured_sample_rate {
        return None;
    }
    match error_code {
        Some(StreamErrorCode::StreamInvalidated | StreamErrorCode::DeviceChanged) | None => {
            Some(hw_rate)
        }
        _ => None,
    }
}

fn try_publish_output_event(
    tx: &super::super::EventSender,
    event: ThreadEvent,
) -> Option<ThreadEvent> {
    tx.try_send(event)
        .err()
        .map(crossbeam::channel::TrySendError::into_inner)
}
